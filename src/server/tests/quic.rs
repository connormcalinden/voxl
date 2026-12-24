//! The WebTransport endpoint, from a viewer's side: the real web server and UDP port on
//! loopback, a WebSocket, and a WebTransport client that shares no code with the server's.

use super::*;
use crate::quic::Joiner;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{connect_async, tungstenite::Message as Wire};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use wtransport::endpoint::ConnectOptions;
use wtransport::tls::Sha256Digest;
use wtransport::{ClientConfig, Connection, Endpoint};

const SOON: Duration = Duration::from_secs(10);

struct Host {
    addr: std::net::SocketAddr,
    hub: Arc<Hub>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn host(read_only: bool, quic: bool) -> Host {
    let Fixture { state, .. } = fixture(read_only);
    let hub = state.hub.clone();
    // A TCP port whose UDP twin is free, too, almost always at the first try.
    let tcp = loop {
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        if !quic || state.quic.listen(tcp.local_addr().unwrap()).is_ok() {
            break tcp;
        }
    };
    let addr = tcp.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(tcp, router(state)).await.unwrap() });
    Host { addr, hub, server }
}

struct Viewer {
    ws: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    client: Arc<Client>,
}

#[derive(Debug)]
struct Offer {
    port: u16,
    hash: [u8; 32],
    key: String,
}

impl Host {
    async fn viewer(&self, origin: Option<&str>) -> Viewer {
        let mut request = format!("ws://{}/ws", self.addr)
            .into_client_request()
            .unwrap();
        if let Some(o) = origin {
            request.headers_mut().insert("origin", o.parse().unwrap());
        }
        let mut ws = connect_async(request).await.unwrap().0;
        let hello = ws.next().await.unwrap().unwrap();
        assert!(hello.to_text().unwrap().contains(r#""t":"hello""#));
        let client = self.hub.clients.lock().last().unwrap().clone();
        client.video.store(true, Ordering::Relaxed);
        Viewer { ws, client }
    }

    /// As a page would connect, but for the key.
    async fn dial(&self, o: &Offer, path: &str, origin: Option<&str>) -> Option<Connection> {
        let config = ClientConfig::builder()
            .with_bind_address("127.0.0.1:0".parse().unwrap())
            .with_server_certificate_hashes([Sha256Digest::new(o.hash)])
            .build();
        let mut to = ConnectOptions::builder(format!("https://127.0.0.1:{}{path}", o.port));
        if let Some(origin) = origin {
            to = to.add_header("origin", origin);
        }
        let connect = Endpoint::client(config).unwrap();
        tokio::time::timeout(SOON, connect.connect(to.build()))
            .await
            .expect("an answer")
            .ok()
    }

    async fn open(&self, o: &Offer) -> Connection {
        let conn = self.dial(o, "/qt", None).await.expect("connected");
        assert_eq!(introduce(&conn, &o.key).await.as_deref(), Some("ok"));
        conn
    }

    async fn until(&self, what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + SOON;
        while !f() {
            assert!(Instant::now() < end, "never {what}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

/// Shows a key; the host's answer, if it gave one.
async fn introduce(conn: &Connection, key: &str) -> Option<String> {
    let steps = async {
        let (mut send, mut recv) = conn.open_bi().await.ok()?.await.ok()?;
        send.write_all(key.as_bytes()).await.ok()?;
        send.finish().await.ok()?;
        let mut reply = [0; 8];
        let n = recv.read(&mut reply).await.ok()??;
        Some(String::from_utf8(reply[..n].to_vec()).unwrap())
    };
    tokio::time::timeout(SOON, steps).await.expect("an answer")
}

impl Viewer {
    async fn say(&mut self, t: &str) {
        self.ws.send(Wire::Text(t.into())).await.unwrap();
    }

    /// The next message that isn't a ping.
    async fn next(&mut self) -> Wire {
        loop {
            let m = tokio::time::timeout(SOON, self.ws.next()).await.unwrap();
            let m = m.unwrap().unwrap();
            if !m.to_text().is_ok_and(|t| t.contains(r#""t":"ping""#)) {
                return m;
            }
        }
    }

    async fn json(&mut self) -> serde_json::Value {
        serde_json::from_str(self.next().await.to_text().unwrap()).unwrap()
    }

    async fn offer(&mut self) -> Offer {
        use base64::Engine;
        self.say("qt,1").await;
        let o = self.json().await;
        assert_eq!(o["t"], "quic");
        assert_eq!(o["addrs"], serde_json::json!(["127.0.0.1"]));
        let hash = o["hashes"][0].as_str().unwrap();
        let hash = base64::engine::general_purpose::STANDARD.decode(hash);
        Offer {
            port: o["port"].as_u64().unwrap() as u16,
            hash: hash.unwrap().try_into().unwrap(),
            key: o["key"].as_str().unwrap().into(),
        }
    }

    fn frame(&self, id: u32, key: bool, len: usize) -> Bytes {
        let mut m: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        (m[0], m[1]) = (1, key as u8);
        m[2..6].copy_from_slice(&id.to_be_bytes());
        m[10..14].copy_from_slice(&[0, 1, 1, 0]);
        let m = Bytes::from(m);
        self.client.send(Out::Bin(m.clone()));
        m
    }

    fn asked(&self) -> bool {
        self.client.needs_keyframe.swap(false, Ordering::Relaxed)
    }
}

/// The next `n` messages of that kind that come whole over QUIC, with their seqs.
async fn receive(conn: &Connection, kind: u8, n: usize) -> Vec<(u32, Bytes)> {
    let mut joiner = Joiner::default();
    let mut out = Vec::new();
    while out.len() < n {
        let d = tokio::time::timeout(SOON, conn.receive_datagram()).await;
        if let Some((k, seq, m)) = joiner.push(&d.expect("a datagram").unwrap()) {
            if k == kind {
                out.push((seq, m));
            }
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_and_audio_move_to_quic_and_back() {
    // A read-only viewer: it's about watching.
    let h = host(true, true).await;
    let mut v = h.viewer(None).await;
    v.asked();
    let a = v.frame(1, true, 5000);
    assert_eq!(v.next().await, Wire::Binary(a));
    let offer = v.offer().await;
    let conn = h.open(&offer).await;
    h.until("asked for a keyframe", || v.asked()).await;

    // Until then the WebSocket has it all.
    let b = v.frame(2, false, 3000);
    assert_eq!(v.next().await, Wire::Binary(b));
    let c = v.frame(3, true, 90_000);
    let d = v.frame(4, false, 3000);
    let epoch = v.json().await;
    assert_eq!(epoch["t"], "quicEpoch");
    let seq = epoch["seq"].as_u64().unwrap() as u32;
    assert_eq!(receive(&conn, 1, 2).await, [(seq, c), (seq + 1, d)]);
    let sound = Bytes::from_static(&[2, 9, 9, 9]);
    v.client.send(Out::Bin(sound.clone()));
    assert_eq!(receive(&conn, 2, 1).await[0].1, sound);

    // A message asked for again comes on a stream, whole.
    let e = v.frame(5, false, 900);
    receive(&conn, 1, 1).await;
    v.say(&format!("qf,{},40,1,0", seq + 2)).await;
    v.say(&format!("qn,{}", seq + 2)).await;
    let mut again = tokio::time::timeout(SOON, conn.accept_uni())
        .await
        .unwrap()
        .unwrap();
    let mut bytes = Vec::new();
    let mut part = vec![0; 32 << 10];
    while let Some(n) = again.read(&mut part).await.unwrap() {
        bytes.extend_from_slice(&part[..n]);
    }
    assert!(bytes.ends_with(&e), "{} bytes", bytes.len());

    // The pings say what should have come by now.
    let ping = loop {
        let m = tokio::time::timeout(SOON, v.ws.next()).await.unwrap();
        let m: serde_json::Value =
            serde_json::from_str(m.unwrap().unwrap().to_text().unwrap()).unwrap();
        if m["t"] == "ping" && !m["quic"].is_null() && m["quic"] != seq + 1 {
            break m;
        }
    };
    assert_eq!(ping["quic"], seq + 2);

    // Back: nothing before a keyframe, which is asked for.
    v.say("qt,0").await;
    h.until("asked for a keyframe", || v.asked()).await;
    v.frame(6, false, 3000);
    let f = v.frame(7, true, 3000);
    assert_eq!(v.next().await, Wire::Binary(f));
    tokio::time::timeout(SOON, conn.closed()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_unused_key_opens_a_session() {
    let h = host(false, true).await;
    let mut v = h.viewer(None).await;
    let offer = v.offer().await;
    // A wrong key.
    let conn = h.dial(&offer, "/qt", None).await.unwrap();
    assert_eq!(introduce(&conn, &"0".repeat(32)).await, None);
    // The right one, and again.
    let first = h.open(&offer).await;
    let conn = h.dial(&offer, "/qt", None).await.unwrap();
    assert_eq!(introduce(&conn, &offer.key).await, None);
    // Another certificate than the pinned one.
    let other = Offer {
        hash: [7; 32],
        ..offer
    };
    assert!(h.dial(&other, "/qt", None).await.is_none());
    // The one session is none the worse.
    let k = v.frame(1, true, 5000);
    assert_eq!(receive(&first, 1, 1).await[0].1, k);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_pages_and_paths_are_refused() {
    let h = host(false, true).await;
    let page = "https://desk.example";
    let mut v = h.viewer(Some(page)).await;
    let offer = v.offer().await;
    assert!(h.dial(&offer, "/other", Some(page)).await.is_none());
    let other = Some("https://another.example");
    assert!(h.dial(&offer, "/qt", other).await.is_none());
    // The page through its proxy, which holds a key.
    let conn = h.dial(&offer, "/qt", Some(page)).await.unwrap();
    assert_eq!(introduce(&conn, &offer.key).await.as_deref(), Some("ok"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn either_connection_may_end_first() {
    let h = host(false, true).await;
    let mut v = h.viewer(None).await;
    let offer = v.offer().await;
    let conn = h.open(&offer).await;
    v.asked();
    let k = v.frame(1, true, 5000);
    assert_eq!(receive(&conn, 1, 1).await[0].1, k);
    v.json().await;
    // QUIC: the WebSocket goes on, with a keyframe.
    drop(conn);
    h.until("asked for a keyframe", || v.asked()).await;
    let k = v.frame(2, true, 5000);
    assert_eq!(v.next().await, Wire::Binary(k));

    // The WebSocket: a key it got no longer works, and its session ends.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let conn = h.open(&v.offer().await).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let offer = v.offer().await;
    drop(v);
    tokio::time::timeout(SOON, conn.closed()).await.unwrap();
    h.until("gone", || h.hub.clients.lock().is_empty()).await;
    let conn = h.dial(&offer, "/qt", None).await.unwrap();
    assert_eq!(introduce(&conn, &offer.key).await, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_port_there_is_only_the_websocket() {
    let h = host(false, false).await;
    // Someone else has it.
    let taken = std::net::UdpSocket::bind(h.addr).unwrap();
    let access = Arc::new(crate::access::Access::new(None, None));
    let quic = crate::quic::Quic::new(h.hub.clone(), access);
    assert!(quic.listen(h.addr).is_err());
    drop(taken);
    let mut v = h.viewer(None).await;
    for t in [
        "qt,1",
        "qf,1,2,3,4",
        "qn,5",
        "qt,0",
        "q",
        "qt",
        "qf,x",
        "qn,-1",
    ] {
        v.say(t).await;
    }
    let k = v.frame(1, true, 5000);
    assert_eq!(v.next().await, Wire::Binary(k));
    let d = v.frame(2, false, 5000);
    assert_eq!(v.next().await, Wire::Binary(d));
}

/// Takes half a minute, which is what it's about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn a_key_runs_out() {
    let h = host(false, true).await;
    let mut v = h.viewer(None).await;
    let offer = v.offer().await;
    // Connected before, but it shows the key too late.
    tokio::time::sleep(Duration::from_secs(29)).await;
    let conn = h.dial(&offer, "/qt", None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(introduce(&conn, &offer.key).await, None);
}
