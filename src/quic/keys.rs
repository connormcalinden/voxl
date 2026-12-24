//! Who may use the UDP port. A QUIC connection arrives without voxl's password, so it has
//! to prove that it belongs to a viewer that already gave it: the host sends that viewer a
//! one-use key on its WebSocket ([`Keys`]), and the viewer presents it on the new
//! connection's first stream. Until it has, a connection counts against tight limits
//! ([`Gate`]), so that whoever can reach the port can't tie voxl up with it.

use parking_lot::Mutex;
use std::future::Future;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;

/// How long a key can be used after it was issued.
pub const KEY_TTL: Duration = Duration::from_secs(30);
/// A key's length: 128 random bits as hex digits. The host reads no more than this from a
/// stream before it has checked the key.
pub const KEY_LEN: usize = 32;
/// Keys outstanding at once, one for each viewer.
const MAX_KEYS: usize = 64;

/// The keys that were sent to viewers and not used yet.
#[derive(Default)]
pub struct Keys(Mutex<Vec<Issued>>);

struct Issued {
    key: String,
    client: u64,
    /// The origin of the page that holds the key, as [`crate::access::origin_key`] has it.
    origin: Option<String>,
    at: Instant,
}

impl Issued {
    fn live(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.at) < KEY_TTL
    }
}

impl Keys {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new key for the viewer `client`, whose WebSocket request had this `Origin`
    /// ([`crate::access::origin`]); it replaces the key that viewer had. When too many are
    /// outstanding the oldest is dropped, and its viewer stays on the WebSocket.
    pub fn issue(&self, client: u64, origin: Option<&str>) -> String {
        self.issue_at(client, origin, Instant::now())
    }

    fn issue_at(&self, client: u64, origin: Option<&str>, now: Instant) -> String {
        let key = crate::login::random_password();
        let mut keys = self.0.lock();
        keys.retain(|k| k.live(now) && k.client != client);
        // Issued in order, so the oldest is first.
        while keys.len() >= MAX_KEYS {
            keys.remove(0);
        }
        keys.push(Issued {
            key: key.clone(),
            client,
            origin: origin.map(crate::access::origin_key),
            at: now,
        });
        key
    }

    /// The viewer a key was issued to, once: afterwards the key is spent. The caller still
    /// has to check that this viewer's WebSocket is open.
    pub fn redeem(&self, key: &str) -> Option<u64> {
        self.redeem_at(key, Instant::now())
    }

    fn redeem_at(&self, key: &str, now: Instant) -> Option<u64> {
        let mut keys = self.0.lock();
        // Every key is compared, so the time taken doesn't tell which one came close.
        let mut hit = None;
        for (i, k) in keys.iter().enumerate() {
            if crate::login::same(&k.key, key) {
                hit = Some(i);
            }
        }
        let issued = keys.remove(hit?);
        issued.live(now).then_some(issued.client)
    }

    /// Whether a page of this origin holds a key that still works: only such a page (and
    /// voxl's own) may open `/qt`. For [`crate::access::Access::refuse_quic`].
    pub fn offered_to(&self, origin: &str) -> bool {
        self.offered_to_at(origin, Instant::now())
    }

    fn offered_to_at(&self, origin: &str, now: Instant) -> bool {
        let origin = crate::access::origin_key(origin);
        self.0
            .lock()
            .iter()
            .any(|k| k.live(now) && k.origin.as_deref() == Some(&origin))
    }

    /// Drops a viewer's key: call it when its WebSocket closes.
    pub fn forget(&self, client: u64) {
        self.0.lock().retain(|k| k.client != client);
    }
}

/// How long a connection has from its first packet until its key has been accepted. The
/// page gives up after 3 s.
pub const AUTH_TIME: Duration = Duration::from_secs(5);
/// New connections in any [`AUTH_TIME`] that haven't shown a key, all together and from one
/// address. A page tries up to 7 addresses at once, and all but one of those never will.
const MAX_PENDING: usize = 128;
const MAX_PENDING_PER_ADDRESS: usize = 32;
/// Connections with an accepted key.
const MAX_SESSIONS: usize = 32;
/// What a connection may send in all before its key was accepted, and at once afterwards.
/// HTTP/3's settings, the request and the key take about 1 KB; a viewer sends no more later.
const RECEIVE_WINDOW: u32 = 64 * 1024;

/// Counts the connections on the UDP port. A new one gets a [`Pending`], which its key turns
/// into a [`Session`].
#[derive(Default)]
pub struct Gate(Mutex<Counts>);

#[derive(Default)]
struct Counts {
    /// Places taken, in the order they were: whose, until when, and their numbers.
    pending: Vec<(IpAddr, Instant, u64)>,
    next: u64,
    sessions: usize,
}

/// A connection that hasn't shown a key yet. Its place stays taken for [`AUTH_TIME`] even if
/// the connection ends sooner, which also limits how often an address can make the host do
/// a handshake. The connection has to be closed at `deadline` ([`Pending::in_time`]).
pub struct Pending {
    gate: Arc<Gate>,
    number: u64,
    deadline: Instant,
}

/// A connection whose key was accepted; dropping it gives the place back.
pub struct Session(Arc<Gate>);

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// What to do with a new connection: `Some` to go on with its handshake, `None` when it
    /// has been dealt with. The sender first has to answer a retry packet, so that nobody
    /// takes places, or has packets sent, in another machine's name.
    pub fn accept(
        self: &Arc<Self>,
        incoming: quinn::Incoming,
    ) -> Option<(quinn::Connecting, Pending)> {
        if !incoming.remote_address_validated() {
            if incoming.may_retry() {
                let _ = incoming.retry();
            } else {
                incoming.refuse();
            }
            return None;
        }
        let from = incoming.remote_address().ip();
        let Some(pending) = self.admit(from, Instant::now()) else {
            log::debug!("too many new QUIC connections");
            incoming.refuse();
            return None;
        };
        Some((incoming.accept().ok()?, pending))
    }

    fn admit(self: &Arc<Self>, from: IpAddr, now: Instant) -> Option<Pending> {
        let from = network(from);
        let mut c = self.0.lock();
        c.pending.retain(|(_, until, _)| now < *until);
        let here = c.pending.iter().filter(|(ip, ..)| *ip == from).count();
        if c.pending.len() >= MAX_PENDING || here >= MAX_PENDING_PER_ADDRESS {
            return None;
        }
        let (number, deadline) = (c.next, now + AUTH_TIME);
        c.next += 1;
        c.pending.push((from, deadline, number));
        Some(Pending {
            gate: self.clone(),
            number,
            deadline,
        })
    }
}

impl Pending {
    /// Runs the steps up to the accepted key (handshake, request, [`read_key`],
    /// [`Keys::redeem`]); `None` if they fail or take too long: close the connection.
    pub async fn in_time<T>(&self, steps: impl Future<Output = Option<T>>) -> Option<T> {
        tokio::time::timeout_at(self.deadline.into(), steps)
            .await
            .ok()?
    }

    /// Call this as soon as the handshake is done, before anything is read: until
    /// [`Pending::accepted`], what the peer sends isn't made up for, so it can't make the
    /// HTTP/3 library, which keeps a request's headers until they're complete, use up the
    /// memory.
    pub fn limit(&self, connection: &quinn::Connection) {
        connection.set_receive_window(0u32.into());
    }

    /// Call this once the key was redeemed. `None` when there are too many sessions: close
    /// the connection.
    pub fn accepted(self, connection: &quinn::Connection) -> Option<Session> {
        let session = self.session()?;
        connection.set_receive_window(RECEIVE_WINDOW.into());
        Some(session)
    }

    fn session(self) -> Option<Session> {
        let mut c = self.gate.0.lock();
        if c.sessions >= MAX_SESSIONS {
            return None;
        }
        c.sessions += 1;
        c.pending.retain(|(_, _, number)| *number != self.number);
        drop(c);
        Some(Session(self.gate))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.0 .0.lock().sessions -= 1;
    }
}

/// Reads the key a page sends on its first bidirectional stream: its [`KEY_LEN`]
/// characters, not a byte more, whether or not the page ends the stream.
pub async fn read_key(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<String> {
    let mut key = vec![0; KEY_LEN];
    stream.read_exact(&mut key).await.ok()?;
    String::from_utf8(key).ok()
}

/// Sets the limits of the UDP port. Only the safety settings: the ones for speed (MTU,
/// congestion control, send buffers) are left as they are, and go into `transport` first.
/// The TLS settings aren't reachable from here: keep `max_early_data_size` at 0, since
/// early data could be replayed.
pub fn limit_server(config: &mut quinn::ServerConfig, mut transport: quinn::TransportConfig) {
    transport
        // The viewer goes back to the WebSocket after 1 s of silence, but a still picture
        // sends nothing, so something has to keep the connection up.
        .max_idle_timeout(Some(quinn::VarInt::from_u32(10_000).into()))
        .keep_alive_interval(Some(Duration::from_secs(3)))
        // The request and the key; HTTP/3's control and two QPACK streams, and room for
        // the made-up ones browsers open to keep servers tolerant.
        .max_concurrent_bidi_streams(4u32.into())
        .max_concurrent_uni_streams(8u32.into())
        .receive_window(RECEIVE_WINDOW.into())
        .stream_receive_window((RECEIVE_WINDOW / 4).into())
        // Viewers send no datagrams, but WebTransport needs them allowed both ways.
        .datagram_receive_buffer_size(Some(RECEIVE_WINDOW as usize));
    config
        .transport_config(Arc::new(transport))
        // Connections the accept loop hasn't looked at yet, and what each may send until
        // it does. The defaults allow for 100 MB.
        .max_incoming(256)
        .incoming_buffer_size(16 * 1024)
        .incoming_buffer_size_total(1024 * 1024)
        .retry_token_lifetime(AUTH_TIME);
}

/// What counts as one address: with IPv6 a machine has a whole /64 to pick from.
fn network(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => Ipv6Addr::from(u128::from(ip) & !u128::from(u64::MAX)).into(),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_key_works_once() {
        let keys = Keys::new();
        let key = keys.issue(7, None);
        assert_eq!(key.len(), KEY_LEN);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
        for wrong in ["", "0", &key[1..], &format!("{key}0"), &"g".repeat(KEY_LEN)] {
            assert_eq!(keys.redeem(wrong), None);
        }
        // Wrong tries don't spend it.
        assert_eq!(keys.redeem(&key), Some(7));
        assert_eq!(keys.redeem(&key), None);
    }

    #[test]
    fn a_key_works_for_30_seconds() {
        let keys = Keys::new();
        let t = Instant::now() + KEY_TTL;
        let origin = Some("https://a.example");
        let key = keys.issue_at(1, origin, t);
        assert!(keys.offered_to_at("https://a.example", t + KEY_TTL - MS));
        assert!(!keys.offered_to_at("https://a.example", t + KEY_TTL));
        assert_eq!(keys.redeem_at(&key, t + KEY_TTL - MS), Some(1));
        let key = keys.issue_at(1, origin, t);
        assert_eq!(keys.redeem_at(&key, t + KEY_TTL), None);
        // Too late spends it too, whatever the clock says afterwards.
        assert_eq!(keys.redeem_at(&key, t), None);
        // Another thread's slightly older reading of the clock doesn't count as late.
        let key = keys.issue_at(1, origin, t);
        assert_eq!(keys.redeem_at(&key, t - MS), Some(1));
    }

    #[test]
    fn each_viewer_has_one_key() {
        let keys = Keys::new();
        let old = keys.issue(1, None);
        let other = keys.issue(2, None);
        let new = keys.issue(1, None);
        assert_eq!(keys.redeem(&old), None);
        assert_eq!(keys.redeem(&new), Some(1));
        keys.forget(2);
        assert_eq!(keys.redeem(&other), None);
    }

    #[test]
    fn a_full_table_drops_the_oldest_key() {
        let keys = Keys::new();
        let t = Instant::now();
        let all: Vec<String> = (0..MAX_KEYS as u64 + 2)
            .map(|c| keys.issue_at(c, None, t))
            .collect();
        assert_eq!(keys.0.lock().len(), MAX_KEYS);
        assert_eq!(keys.redeem_at(&all[0], t), None);
        assert_eq!(keys.redeem_at(&all[1], t), None);
        for (c, key) in all.iter().enumerate().skip(2) {
            assert_eq!(keys.redeem_at(key, t), Some(c as u64));
        }
        assert!(keys.0.lock().is_empty());
        // Expired keys go first, so they cost no viewer its key.
        for c in 0..MAX_KEYS as u64 {
            keys.issue_at(c, None, t);
        }
        keys.issue_at(1000, None, t + KEY_TTL);
        assert_eq!(keys.0.lock().len(), 1);
    }

    #[test]
    fn two_connections_cant_share_a_key() {
        let keys = Keys::new();
        let key = keys.issue(3, None);
        let won = std::thread::scope(|s| {
            let tries: Vec<_> = (0..8).map(|_| s.spawn(|| keys.redeem(&key))).collect();
            tries
                .into_iter()
                .filter_map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(won, [3]);
    }

    /// A page behind a proxy gets a key on its WebSocket, and may then use a LAN address.
    #[test]
    fn a_key_opens_the_lan_address_to_its_page_only() {
        let access = crate::access::Access::new(Some("voxl.example.com"), None);
        let keys = Keys::new();
        let refused = |origin: &str| {
            access
                .refuse_quic("192.168.1.5:6901", Some(origin), |o| keys.offered_to(o))
                .is_some()
        };
        let site = "https://voxl.example.com";
        assert!(refused(site));
        let key = keys.issue(1, Some("https://Voxl.example.com:443"));
        assert!(!refused(site));
        assert!(refused("https://another-site.example"));
        assert!(refused("null"));
        keys.redeem(&key);
        assert!(refused(site));
        // A viewer without an origin (a program) opens it to no page.
        keys.issue(2, None);
        assert!(refused("null") && refused(""));
    }

    #[test]
    fn new_connections_are_limited() {
        let gate = Gate::new();
        let t = Instant::now();
        let ip = |n: u8| IpAddr::from([10, 0, 0, n]);
        for _ in 0..MAX_PENDING_PER_ADDRESS {
            assert!(gate.admit(ip(1), t).is_some());
        }
        // They ended at once, and still count.
        assert!(gate.admit(ip(1), t + AUTH_TIME - MS).is_none());
        // The same address as an IPv6 socket reports it.
        let mapped = "::ffff:10.0.0.1".parse().unwrap();
        assert!(gate.admit(mapped, t).is_none());
        // One address can't take everyone's places, but several can.
        let others = (0..MAX_PENDING)
            .filter(|i| gate.admit(ip(2 + (i / 8) as u8), t).is_some())
            .count();
        assert_eq!(others, MAX_PENDING - MAX_PENDING_PER_ADDRESS);
        assert!(gate.admit(ip(200), t + AUTH_TIME - MS).is_none());
        // Everything is free again after a while.
        assert!(gate.admit(ip(1), t + AUTH_TIME).is_some());
        assert_eq!(gate.0.lock().pending.len(), 1);
    }

    #[test]
    fn an_ipv6_network_counts_as_one_address() {
        let gate = Gate::new();
        let t = Instant::now();
        for i in 0..MAX_PENDING_PER_ADDRESS {
            let ip = format!("fd00::{i:x}").parse().unwrap();
            assert!(gate.admit(ip, t).is_some());
        }
        assert!(gate.admit("fd00::ffff:1:2:3".parse().unwrap(), t).is_none());
        assert!(gate.admit("fd00:0:0:1::1".parse().unwrap(), t).is_some());
    }

    #[test]
    fn sessions_are_limited_and_free_their_pending_place() {
        let gate = Gate::new();
        let t = Instant::now();
        let ip = IpAddr::from([10, 0, 0, 1]);
        let mut sessions: Vec<Session> = (0..MAX_SESSIONS)
            .map(|_| gate.admit(ip, t).unwrap().session().unwrap())
            .collect();
        assert!(gate.0.lock().pending.is_empty());
        assert!(gate.admit(ip, t).unwrap().session().is_none());
        sessions.pop();
        sessions.push(gate.admit(ip, t).unwrap().session().unwrap());
        drop(sessions);
        assert_eq!(gate.0.lock().sessions, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_without_a_key_runs_out_of_time() {
        let pending = Gate::new()
            .admit(
                IpAddr::from([10, 0, 0, 1]),
                tokio::time::Instant::now().into_std(),
            )
            .unwrap();
        let start = tokio::time::Instant::now();
        assert_eq!(
            pending.in_time(std::future::pending::<Option<()>>()).await,
            None
        );
        // Tokio's timers count whole milliseconds.
        let waited = start.elapsed();
        assert!(
            waited >= AUTH_TIME && waited < AUTH_TIME + 5 * MS,
            "{waited:?}"
        );
        // Afterwards even a step that is slow to answer comes too late.
        let late = async {
            tokio::time::sleep(MS).await;
            Some(())
        };
        assert_eq!(pending.in_time(late).await, None);
    }

    #[tokio::test]
    async fn exactly_a_key_is_read() {
        let key = "0123456789abcdef".repeat(2);
        assert_eq!(read_key(&mut key.as_bytes()).await, Some(key.clone()));
        let long = format!("{key}rest");
        let mut stream = long.as_bytes();
        assert_eq!(read_key(&mut stream).await, Some(key.clone()));
        assert_eq!(stream, b"rest");
        assert_eq!(read_key(&mut &key.as_bytes()[1..]).await, None);
        assert_eq!(read_key(&mut &[0xffu8; KEY_LEN][..]).await, None);
    }

    /// A server with the limits on loopback, and a client that trusts it.
    fn endpoints() -> (quinn::Endpoint, quinn::Endpoint) {
        let local = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let key = quinn::rustls::pki_types::PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der());
        let chain = vec![cert.cert.der().clone()];
        let mut config = quinn::ServerConfig::with_single_cert(chain, key.into()).unwrap();
        limit_server(&mut config, quinn::TransportConfig::default());
        let server = quinn::Endpoint::server(config, local).unwrap();
        let mut roots = quinn::rustls::RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        let mut client = quinn::Endpoint::client(local).unwrap();
        client.set_default_client_config(
            quinn::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap(),
        );
        (server, client)
    }

    #[tokio::test]
    async fn over_quic_a_retry_comes_first_and_floods_are_refused() {
        let (server, client) = endpoints();
        let to = server.local_addr().unwrap();
        let gate = Gate::new();
        let (g, s) = (gate.clone(), server.clone());
        // How many first packets were seen and how many connections got through.
        let task = tokio::spawn(async move {
            let (mut seen, mut through) = (0, Vec::new());
            while let Some(incoming) = s.accept().await {
                seen += 1;
                if let Some((connecting, pending)) = g.accept(incoming) {
                    through.push((connecting.await.unwrap(), pending));
                }
            }
            (seen, through.len())
        });
        for _ in 0..MAX_PENDING_PER_ADDRESS {
            let c = client.connect(to, "localhost").unwrap().await.unwrap();
            c.close(0u32.into(), b"");
        }
        let refused = client.connect(to, "localhost").unwrap().await;
        assert!(matches!(
            refused,
            Err(quinn::ConnectionError::ConnectionClosed(_))
        ));
        server.close(0u32.into(), b"");
        let (seen, through) = task.await.unwrap();
        assert_eq!(through, MAX_PENDING_PER_ADDRESS);
        // Each came twice: without and with the retry's token.
        assert_eq!(seen, 2 * (MAX_PENDING_PER_ADDRESS + 1));
    }

    #[tokio::test]
    async fn over_quic_little_can_be_sent_before_the_key() {
        let (server, client) = endpoints();
        let to = server.local_addr().unwrap();
        let gate = Gate::new();
        let accept = async {
            loop {
                if let Some((connecting, pending)) = gate.accept(server.accept().await.unwrap()) {
                    break (connecting.await.unwrap(), pending);
                }
            }
        };
        let connect = client.connect(to, "localhost").unwrap();
        let ((host, pending), viewer) = tokio::join!(accept, connect);
        let viewer = viewer.unwrap();
        pending.limit(&host);
        // The host reads all it gets, as an HTTP/3 library does.
        let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (h, r) = (host.clone(), read.clone());
        tokio::spawn(async move {
            let mut stream = h.accept_uni().await.unwrap();
            let mut buffer = [0; 4096];
            while let Ok(Some(n)) = stream.read(&mut buffer).await {
                r.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let total = 4 * RECEIVE_WINDOW as usize;
        let mut stream = viewer.open_uni().await.unwrap();
        let sent = tokio::spawn(async move {
            stream.write_all(&vec![0; total]).await.unwrap();
            stream.finish().unwrap();
            let _ = stream.stopped().await;
        });
        tokio::time::sleep(300 * MS).await;
        let before = read.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(before, RECEIVE_WINDOW as usize);
        let session = pending.accepted(&host).unwrap();
        tokio::time::timeout(Duration::from_secs(10), sent)
            .await
            .expect("the window opens")
            .unwrap();
        assert_eq!(read.load(std::sync::atomic::Ordering::Relaxed), total);
        drop(session);
        assert_eq!(gate.0.lock().sessions, 0);
    }
}
