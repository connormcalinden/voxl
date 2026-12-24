//! A second connection for viewers on links that lose packets: WebTransport (HTTP/3 over
//! QUIC) beside the WebSocket, for video and desktop audio only. The WebSocket carries
//! everything else, and those two as well whenever this one isn't there.
//!
//! Which frames go where. The host is on the WebSocket or on QUIC, never on both, and only
//! moves to QUIC at a keyframe. In the WebSocket's own order of messages:
//!
//! - `{t:"quicEpoch",seq}` ends the video on the WebSocket: from here on it comes over QUIC,
//!   starting with the message `seq`, which is a keyframe. Its datagrams may well be here
//!   before this text; the viewer keeps those of a later epoch until the text arrives.
//! - A `Bin.Video` after that ends the video on QUIC: whatever is still missing of it no
//!   longer matters. It starts with a keyframe too.
//! - The WebSocket's pings have the last message sent over QUIC in `quic`, so that the viewer
//!   can tell a link that broke from a desktop where nothing happens.
//! - A display change is a `hello`, and then a new `quicEpoch` with the next keyframe.
//!
//! `Sender::reset` therefore starts a new epoch at least `EPOCH_GAP` message numbers after the
//! last one, so that a viewer can tell a new epoch's first message from a missing one: a
//! `seq` that far ahead isn't waited for or asked for again.

pub mod addresses;
mod cert;
mod congestion;
mod fec;
pub(crate) mod keys;
mod link;
mod sender;
mod wire;

pub use link::Link;
#[cfg(all(test, target_os = "linux"))]
pub use wire::Joiner;

use crate::access::Access;
use crate::hub::{Client, Hub, Out};
use base64::Engine;
use bytes::Bytes;
use cert::Certificate;
use h3_webtransport::server::{AcceptedBi, WebTransportSession};
use parking_lot::Mutex;
use quinn::VarInt;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::AsyncWriteExt;

const PATH: &str = "/qt";
/// How long a refused client has to read why.
const LINGER: Duration = Duration::from_millis(500);
/// Datagrams waiting for the socket; the sender keeps what doesn't fit.
const SEND_BUFFER: usize = 512 << 10;
/// What starts a unidirectional stream of a WebTransport session, before the session's id.
const UNI_STREAM: u64 = 0x54;

/// The endpoint, and what ties its sessions to viewers.
pub struct Quic {
    hub: Arc<Hub>,
    access: Arc<Access>,
    keys: keys::Keys,
    gate: Arc<keys::Gate>,
    /// Unset with --quic=false, or if the port wasn't to be had.
    listener: OnceLock<Listener>,
    viewers: Mutex<HashMap<u64, Viewer>>,
}

struct Listener {
    endpoint: quinn::Endpoint,
    local: SocketAddr,
    cert: Mutex<Certificate>,
}

struct Viewer {
    client: Arc<Client>,
    link: Arc<Link>,
    /// The `Origin` of its WebSocket.
    origin: Option<String>,
    offered: Option<Instant>,
    /// Its last `qt` was a yes. A session that got its key before a no isn't used.
    wanted: bool,
}

impl Quic {
    /// Without an endpoint: until `listen` there are no offers.
    pub fn new(hub: Arc<Hub>, access: Arc<Access>) -> Arc<Self> {
        Arc::new(Quic {
            hub,
            access,
            keys: keys::Keys::new(),
            gate: keys::Gate::new(),
            listener: OnceLock::new(),
            viewers: Default::default(),
        })
    }

    /// Opens the UDP port with the number and address of the web server's.
    pub fn listen(self: &Arc<Self>, tcp: SocketAddr) -> Result<(), String> {
        let cert = Certificate::new(SystemTime::now())?;
        let config = server_config(&cert)?;
        let socket = std::net::UdpSocket::bind(tcp).map_err(|e| format!("UDP {tcp}: {e}"))?;
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(config),
            socket,
            Arc::new(quinn::TokioRuntime),
        )
        .map_err(|e| format!("UDP {tcp}: {e}"))?;
        let local = endpoint
            .local_addr()
            .map_err(|e| format!("UDP {tcp}: {e}"))?;
        let accept = endpoint.clone();
        let listener = Listener {
            endpoint,
            local,
            cert: Mutex::new(cert),
        };
        self.listener
            .set(listener)
            .map_err(|_| "already listening".to_string())?;
        let quic = self.clone();
        tokio::spawn(async move {
            while let Some(incoming) = accept.accept().await {
                quic.incoming(incoming);
            }
        });
        Ok(())
    }

    /// A viewer's WebSocket has opened. `leave` when it closes.
    pub fn join(&self, client: &Arc<Client>, link: &Arc<Link>, origin: Option<String>) {
        let viewer = Viewer {
            client: client.clone(),
            link: link.clone(),
            origin,
            offered: None,
            wanted: false,
        };
        self.viewers.lock().insert(client.id, viewer);
    }

    pub fn leave(&self, client: u64) {
        let viewer = self.viewers.lock().remove(&client);
        self.keys.forget(client);
        if let Some(v) = viewer {
            v.link.detach(None);
        }
    }

    /// The viewer's `qt`: it can take video over QUIC (1), or it's back on the WebSocket (0).
    pub fn ask(&self, client: u64, on: bool) {
        let Some(l) = self.listener.get() else { return };
        let mut viewers = self.viewers.lock();
        let Some(v) = viewers.get_mut(&client) else {
            return;
        };
        v.wanted = on;
        if !on {
            let link = v.link.clone();
            drop(viewers);
            self.keys.forget(client);
            return link.detach(None);
        }
        let now = Instant::now();
        if v.offered.is_some_and(|t| now - t < Duration::from_secs(1)) {
            return;
        }
        let hash = match l.pin() {
            Ok(hash) => hash,
            Err(e) => return log::warn!("QUIC: {e}"),
        };
        v.offered = Some(now);
        let key = self.keys.issue(client, v.origin.as_deref());
        let offer = serde_json::json!({
            "t": "quic",
            "port": l.local.port(),
            "hashes": [base64::engine::general_purpose::STANDARD.encode(hash)],
            "addrs": addresses::candidates(l.local.ip()),
            "key": key,
        });
        v.client.send(Out::Text(offer.to_string()));
    }

    /// For /stats: how a viewer gets its video, and the share of datagrams lost on the way.
    pub fn transport(&self, client: u64) -> (&'static str, Option<f32>) {
        let link = self.viewers.lock().get(&client).map(|v| v.link.clone());
        match link.and_then(|l| l.loss()) {
            Some(loss) => ("quic", Some(loss)),
            None => ("websocket", None),
        }
    }

    fn incoming(self: &Arc<Self>, incoming: quinn::Incoming) {
        let Some((connecting, pending)) = self.gate.accept(incoming) else {
            return;
        };
        let quic = self.clone();
        tokio::spawn(async move {
            let admitted = pending.in_time(async {
                let conn = connecting.await;
                let conn = conn.map_err(|e| log::debug!("QUIC handshake: {e}")).ok()?;
                pending.limit(&conn);
                let admitted = quic.admit(&conn).await;
                let (session, client) = admitted
                    .map_err(|e| log::debug!("QUIC connection from {}: {e}", conn.remote_address()))
                    .ok()?;
                Some((conn, session, client))
            });
            // Giving up drops the connection, which closes it.
            let Some((conn, session, client)) = admitted.await else {
                return;
            };
            if let Some(place) = pending.accepted(&conn) {
                quic.serve(conn, session, client).await;
                drop(place);
            }
        });
    }

    /// Everything up to the key: until it's right, the other end may be anybody.
    async fn admit(&self, conn: &quinn::Connection) -> Result<(Session, u64), String> {
        fn text(e: impl std::fmt::Display) -> String {
            e.to_string()
        }
        let mut http = h3::server::builder()
            .enable_webtransport(true)
            .enable_extended_connect(true)
            .enable_datagram(true)
            .max_webtransport_sessions(1)
            .max_field_section_size(8 << 10)
            .send_grease(false)
            .build::<_, Bytes>(h3_quinn::Connection::new(conn.clone()))
            .await
            .map_err(text)?;
        let request = http.accept().await.map_err(text)?.ok_or("closed")?;
        let (request, mut stream) = request.resolve_request().await.map_err(text)?;
        if let Err((status, why)) = self.check(&request) {
            let mut response = http::Response::new(());
            *response.status_mut() = status;
            let _ = stream.send_response(response).await;
            let _ = stream.finish().await;
            let _ = tokio::time::timeout(LINGER, conn.closed()).await;
            return Err(why);
        }
        let id = stream.id().into_inner();
        let accepted = WebTransportSession::accept(request, stream, http).await;
        let inner = accepted.map_err(text)?;
        let bidi = loop {
            let stream = inner.accept_bi().await.map_err(text)?.ok_or("closed")?;
            if let AcceptedBi::BidiStream(_, s) = stream.resolve().await.map_err(text)? {
                break s;
            }
        };
        let (mut send, mut recv) = h3::quic::BidiStream::split(bidi);
        let key = keys::read_key(&mut recv).await.ok_or("no key")?;
        let client = self.keys.redeem(&key).ok_or("wrong or expired key")?;
        if !self.viewers.lock().contains_key(&client) {
            return Err("the viewer has gone".into());
        }
        send.write_all(b"ok").await.map_err(text)?;
        send.shutdown().await.map_err(text)?;
        Ok((Session { inner, id }, client))
    }

    fn check(&self, request: &http::Request<()>) -> Result<(), (http::StatusCode, String)> {
        use h3::ext::Protocol;
        use http::StatusCode;
        if request.method() != http::Method::CONNECT
            || request.extensions().get::<Protocol>() != Some(&Protocol::WEB_TRANSPORT)
        {
            return Err((StatusCode::BAD_REQUEST, "not WebTransport".into()));
        }
        if request.uri().path() != PATH {
            return Err((StatusCode::NOT_FOUND, "another path".into()));
        }
        let authority = request.uri().authority().map_or("", |a| a.as_str());
        let origin = crate::access::origin(request.headers());
        match self
            .access
            .refuse_quic(authority, origin, |o| self.keys.offered_to(o))
        {
            Some(why) => Err((StatusCode::FORBIDDEN, why)),
            None => Ok(()),
        }
    }

    /// A viewer's session until it ends.
    async fn serve(&self, conn: quinn::Connection, session: Session, id: u64) {
        let attached = {
            // Held throughout, so that `leave` can't come between.
            let viewers = self.viewers.lock();
            let Some(v) = viewers.get(&id).filter(|v| v.wanted) else {
                conn.close(VarInt::from_u32(0), b"");
                return;
            };
            let sent = Arc::new(AtomicU64::new(link::NONE));
            let to = Arc::new(Outgoing {
                conn: conn.clone(),
                quarter: varint(session.id / 4),
                session: varint(session.id),
                sent: sent.clone(),
                client: Arc::downgrade(&v.client),
                hub: self.hub.clone(),
                runtime: tokio::runtime::Handle::current(),
            });
            let close = conn.clone();
            let close = move || close.close(VarInt::from_u32(0), b"");
            let link = v.link.clone();
            let number = link.attach(to, &v.client, &self.hub, sent, close);
            (link, number)
        };
        log::info!(
            "client {id}: video over QUIC from {}",
            conn.remote_address()
        );
        // Nothing more is expected; this keeps HTTP/3 going.
        let idle = async { while let Ok(Some(_)) = session.inner.accept_bi().await {} };
        tokio::select! {
            why = conn.closed() => log::info!("client {id}: QUIC ended ({why})"),
            _ = idle => log::info!("client {id}: QUIC ended"),
        }
        let (link, number) = attached;
        link.detach(Some(number));
    }
}

impl Listener {
    /// The hash to pin, of a certificate that lasts. A new one is made only here: every
    /// connection starts with an offer.
    fn pin(&self) -> Result<[u8; 32], String> {
        let mut cert = self.cert.lock();
        let now = SystemTime::now();
        if cert.old(now) {
            let new = Certificate::new(now)?;
            self.endpoint.set_server_config(Some(server_config(&new)?));
            *cert = new;
            log::info!("QUIC: renewed the certificate");
        }
        Ok(cert.hash)
    }
}

struct Session {
    inner: WebTransportSession<h3_quinn::Connection, Bytes>,
    /// The number of the stream with its request.
    id: u64,
}

fn server_config(cert: &Certificate) -> Result<quinn::ServerConfig, String> {
    let tls = quinn::crypto::rustls::QuicServerConfig::try_from(cert.tls.clone())
        .map_err(|e| format!("QUIC: {e}"))?;
    let mut transport = quinn::TransportConfig::default();
    transport
        .datagram_send_buffer_size(SEND_BUFFER)
        .congestion_controller_factory(Arc::new(congestion::Factory));
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(tls));
    keys::limit_server(&mut config, transport);
    Ok(config)
}

/// A QUIC variable-length integer.
fn varint(v: u64) -> Bytes {
    match v {
        0..=0x3f => vec![v as u8],
        0x40..=0x3fff => (v as u16 | 0x4000).to_be_bytes().to_vec(),
        0x4000..=0x3fff_ffff => (v as u32 | 0x8000_0000).to_be_bytes().to_vec(),
        _ => (v | 0xc000_0000_0000_0000).to_be_bytes().to_vec(),
    }
    .into()
}

/// Where a session's sender puts its datagrams.
struct Outgoing {
    conn: quinn::Connection,
    /// A quarter of the session's id, which starts each datagram of HTTP/3.
    quarter: Bytes,
    session: Bytes,
    /// The last video message of which something went out.
    sent: Arc<AtomicU64>,
    client: Weak<Client>,
    hub: Arc<Hub>,
    /// The sender isn't on a runtime's thread.
    runtime: tokio::runtime::Handle,
}

impl sender::Datagrams for Outgoing {
    fn max_size(&self) -> usize {
        let most = self.conn.max_datagram_size().unwrap_or(0);
        most.saturating_sub(self.quarter.len())
    }

    fn send(&self, datagram: Bytes) -> Result<(), ()> {
        let mut framed = Vec::with_capacity(self.quarter.len() + datagram.len());
        framed.extend_from_slice(&self.quarter);
        framed.extend_from_slice(&datagram);
        // quinn would drop the oldest ones to make room.
        if self.conn.datagram_send_buffer_space() < framed.len() {
            return Err(());
        }
        self.conn.send_datagram(framed.into()).map_err(|_| ())?;
        if let (Some(&wire::VIDEO), Some(seq)) = (datagram.first(), datagram.get(2..6)) {
            let seq = u32::from_be_bytes(seq.try_into().unwrap());
            self.sent.store(seq.into(), Ordering::Relaxed);
        }
        Ok(())
    }

    fn reliable(&self, message: Bytes) {
        let (conn, session) = (self.conn.clone(), self.session.clone());
        self.runtime.spawn(async move {
            let mut stream = conn.open_uni().await?;
            let mut head = varint(UNI_STREAM).to_vec();
            head.extend_from_slice(&session);
            stream.write_all(&head).await?;
            stream.write_all(&message).await?;
            let _ = stream.finish();
            Ok::<_, quinn::WriteError>(())
        });
    }

    fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    fn need_keyframe(&self) {
        link::need_keyframe(&self.hub, &self.client);
    }
}
