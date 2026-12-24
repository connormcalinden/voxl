//! What the viewer's Machines section asks for: the saved machines, whether each is awake,
//! and to wake one. All behind the login and the Origin check of the whole server, and none
//! of it for read-only viewers: these are another machine's addresses, and waking it is an
//! action. Voxl only wakes and only contacts machines on the saved list, so nobody can name
//! an address of their own in a request.

use super::peers::{self, Peer};
use super::Mac;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::{spawn_blocking, JoinSet};

/// A machine that is up on the same network accepts a connection within a few ms.
const CHECK: Duration = Duration::from_millis(500);
/// Several viewers polling at once share one round of checks.
const CHECK_KEPT: Duration = Duration::from_millis(1000);
/// Addresses tried per machine: its name may have both an IPv4 and an IPv6 one.
const CHECK_ADDRESSES: usize = 4;
/// This machine's cards and settings, which may take a system tool to read.
const ABOUT_KEPT: Duration = Duration::from_secs(15);
const ABOUT_LIMIT: Duration = Duration::from_secs(3);
/// At most this many wakes in this long, enough to wake a rack of machines by hand, ...
const WAKES: usize = 10;
const WAKES_IN: Duration = Duration::from_secs(30);
/// ... and the same machine only this often: one wake already sends three rounds.
const WAKE_AGAIN: Duration = Duration::from_secs(3);

type Answer = Result<Response, (StatusCode, String)>;

struct Api {
    read_only: bool,
    file: Result<PathBuf, String>,
    /// Sends the packets; tests put their own here.
    wake: fn(Mac) -> Result<usize, String>,
    about: fn() -> Value,
    /// Held from reading the file to replacing it.
    saving: parking_lot::Mutex<()>,
    wakes: parking_lot::Mutex<Wakes>,
    awake: tokio::sync::Mutex<Option<(Instant, HashMap<String, bool>)>>,
    known: tokio::sync::Mutex<Option<(Instant, Value)>>,
    /// Name lookups can't be cancelled, so the ones still running are counted.
    lookups: Arc<Semaphore>,
}

pub fn router(read_only: bool) -> Router {
    Api::new(read_only, peers::path(), super::wake, about).router()
}

impl Api {
    fn new(
        read_only: bool,
        file: Result<PathBuf, String>,
        wake: fn(Mac) -> Result<usize, String>,
        about: fn() -> Value,
    ) -> Self {
        Api {
            read_only,
            file,
            wake,
            about,
            saving: Default::default(),
            wakes: Default::default(),
            awake: Default::default(),
            known: Default::default(),
            lookups: Arc::new(Semaphore::new(peers::MAX_PEERS)),
        }
    }

    fn router(self) -> Router {
        let api = Arc::new(self);
        Router::new()
            .route("/peers", get(list).put(replace))
            .route("/wake", post(wake))
            .layer(DefaultBodyLimit::max(peers::MAX_BYTES))
            .layer(axum::middleware::from_fn_with_state(api.clone(), guard))
            .with_state(api)
    }

    fn file(&self) -> Result<PathBuf, String> {
        self.file.clone()
    }

    /// Which of these pages accept a connection. Checked all at once, so it takes `CHECK` at
    /// most, however many are asleep.
    async fn awake(&self, peers: &[Peer]) -> HashMap<String, bool> {
        let urls: Vec<&String> = peers.iter().filter_map(|p| p.url.as_ref()).collect();
        // Held while checking, so requests that arrive meanwhile wait for this round.
        let mut kept = self.awake.lock().await;
        if let Some((at, seen)) = kept.as_ref() {
            if at.elapsed() < CHECK_KEPT && urls.iter().all(|u| seen.contains_key(*u)) {
                return seen.clone();
            }
        }
        let mut checks = JoinSet::new();
        for url in urls {
            let (url, lookups) = (url.clone(), self.lookups.clone());
            checks.spawn(async move {
                let awake = tokio::time::timeout(CHECK, answers(&url, lookups)).await;
                (url, awake.unwrap_or(false))
            });
        }
        let mut seen = HashMap::new();
        while let Some(done) = checks.join_next().await {
            seen.extend(done.ok());
        }
        *kept = Some((Instant::now(), seen.clone()));
        seen
    }

    async fn about(&self) -> Value {
        let mut kept = self.known.lock().await;
        if let Some((at, about)) = kept.as_ref() {
            if at.elapsed() < ABOUT_KEPT {
                return about.clone();
            }
        }
        let about = tokio::time::timeout(ABOUT_LIMIT, spawn_blocking(self.about)).await;
        let about = about.ok().and_then(Result::ok).unwrap_or_else(
            || json!({"name": "", "macs": [], "warnings": ["Voxl could not read this machine's network settings."]}),
        );
        *kept = Some((Instant::now(), about.clone()));
        about
    }
}

/// Whether something accepts a TCP connection at the URL's host and port. Nothing is sent.
async fn answers(url: &str, lookups: Arc<Semaphore>) -> bool {
    let Ok((host, port)) = peers::address(url) else {
        return false;
    };
    // An address needs no lookup, so slow ones can't hold it up.
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return tokio::net::TcpStream::connect((ip, port)).await.is_ok();
    }
    let Ok(running) = lookups.acquire_owned().await else {
        return false;
    };
    let found = spawn_blocking(move || {
        let _running = running;
        std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port))
            .map(|a| a.take(CHECK_ADDRESSES).collect::<Vec<_>>())
    });
    let mut tries = JoinSet::new();
    for address in found.await.ok().and_then(Result::ok).unwrap_or_default() {
        tries.spawn(async move { tokio::net::TcpStream::connect(address).await.is_ok() });
    }
    while let Some(done) = tries.join_next().await {
        if matches!(done, Ok(true)) {
            return true;
        }
    }
    false
}

/// The wakes of the last `WAKES_IN`, never more than `WAKES`.
#[derive(Default)]
struct Wakes(VecDeque<(Instant, Mac)>);

impl Wakes {
    /// Counts a wake, or says how long to wait before asking again. By MAC address, which a
    /// machine keeps when it's renamed.
    fn take(&mut self, mac: Mac, now: Instant) -> Result<(), Duration> {
        while self.0.front().is_some_and(|(at, _)| now - *at >= WAKES_IN) {
            self.0.pop_front();
        }
        let same = self.0.iter().rev().find(|(_, m)| *m == mac);
        if let Some(left) = same.and_then(|(at, _)| WAKE_AGAIN.checked_sub(now - *at)) {
            if !left.is_zero() {
                return Err(left);
            }
        }
        if self.0.len() >= WAKES {
            return Err(WAKES_IN - (now - self.0[0].0));
        }
        self.0.push_back((now, mac));
        Ok(())
    }
}

/// Before every handler here. Other sites' pages are already turned away by their `Origin`
/// (access.rs), but browsers send none with a plain GET, such as an image's: its answer
/// stays hidden from that page, yet it would set off the awake checks.
async fn guard(State(api): State<Arc<Api>>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let site = headers.get("sec-fetch-site").map(|v| v.as_bytes());
    let foreign =
        matches!(site, Some(b"cross-site" | b"same-site")) && !headers.contains_key(header::ORIGIN);
    let mut answer = if api.read_only || foreign {
        let why = if foreign {
            "not for other sites' pages"
        } else {
            "not for read-only viewers"
        };
        refuse(StatusCode::FORBIDDEN, why)
    } else {
        next.run(req).await
    };
    let no_store = header::HeaderValue::from_static("no-store");
    answer.headers_mut().insert(header::CACHE_CONTROL, no_store);
    answer
}

fn refuse(status: StatusCode, why: &str) -> Response {
    (status, axum::Json(json!({ "error": why }))).into_response()
}

fn answer(result: Answer) -> Response {
    result.unwrap_or_else(|(status, why)| refuse(status, &why))
}

/// A form or a script on another site can send a body without asking first, but not one of
/// this type.
fn body(headers: &HeaderMap, body: &[u8]) -> Result<Value, (StatusCode, String)> {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "send Content-Type: application/json".into(),
        ));
    }
    serde_json::from_slice(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("not valid JSON: {e}")))
}

/// Runs file work and packet sending off the threads that serve the stream.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, (StatusCode, String)> + Send + 'static,
) -> Result<T, (StatusCode, String)> {
    spawn_blocking(f)
        .await
        .map_err(|_| failed("Voxl couldn't do that".into()))?
}

fn failed(why: String) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, why)
}

async fn list(State(api): State<Arc<Api>>) -> Response {
    let file = api.file();
    let peers =
        match blocking(move || file.and_then(|f| peers::load_from(&f)).map_err(failed)).await {
            Ok(peers) => peers,
            // Not an empty list: the viewer has to say that the file needs correcting.
            Err((status, why)) => return refuse(status, &why),
        };
    let (awake, about) = tokio::join!(api.awake(&peers), api.about());
    let peers: Vec<Value> = peers
        .iter()
        .map(|p| {
            let mut entry = json!(p);
            if let Some(awake) = p.url.as_ref().and_then(|u| awake.get(u)) {
                entry["awake"] = (*awake).into();
            }
            entry
        })
        .collect();
    axum::Json(json!({"peers": peers, "self": about})).into_response()
}

async fn replace(State(api): State<Arc<Api>>, headers: HeaderMap, data: Bytes) -> Response {
    let run = async {
        let mut list = body(&headers, &data)?;
        // The list alone, or as GET gives it.
        if let Some(inner) = list.get_mut("peers") {
            list = inner.take();
        }
        let peers = peers::parse(list.to_string().as_bytes(), false)
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        blocking(move || {
            let file = api.file().map_err(failed)?;
            let _saving = api.saving.lock();
            // Someone has to correct a bad file by hand; replacing it would lose what's in it.
            peers::load_from(&file).map_err(|e| (StatusCode::CONFLICT, e))?;
            peers::save_to(&file, &peers).map_err(failed)?;
            Ok(axum::Json(json!({ "peers": peers })).into_response())
        })
        .await
    };
    answer(run.await)
}

async fn wake(State(api): State<Arc<Api>>, headers: HeaderMap, data: Bytes) -> Response {
    let run = async {
        let request = body(&headers, &data)?;
        let name = request["name"]
            .as_str()
            .ok_or((StatusCode::BAD_REQUEST, "expected {name}".to_string()))?
            .to_owned();
        blocking(move || {
            let peers = api
                .file()
                .and_then(|f| peers::load_from(&f))
                .map_err(failed)?;
            let peer = peers::find(&peers, &name).ok_or((
                StatusCode::NOT_FOUND,
                "no machine of that name is saved here".into(),
            ))?;
            if let Err(wait) = api.wakes.lock().take(peer.mac, Instant::now()) {
                let seconds = wait.as_secs_f64().ceil() as u64;
                let why = format!("too many wake requests: try again in {seconds} s");
                let retry = [(header::RETRY_AFTER, seconds.to_string())];
                return Ok((retry, refuse(StatusCode::TOO_MANY_REQUESTS, &why)).into_response());
            }
            let sent = (api.wake)(peer.mac).map_err(failed)?;
            log::info!("sent {sent} wake packets");
            Ok(axum::Json(json!({ "sent": sent })).into_response())
        })
        .await
    };
    answer(run.await)
}

/// This machine: what to enter on another Voxl host to wake this one from there.
fn about() -> Value {
    let macs: Vec<Value> = super::interfaces()
        .iter()
        .map(|i| json!({"name": i.name, "mac": i.mac, "wired": i.wired}))
        .collect();
    json!({"name": host_name(), "macs": macs, "warnings": super::setup::warnings()})
}

#[cfg(unix)]
fn host_name() -> String {
    let mut name = [0u8; 256];
    // SAFETY: the buffer is writable for its whole length; the last byte stays zero.
    if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) } != 0 {
        return String::new();
    }
    let end = name.iter().position(|b| *b == 0).unwrap_or(0);
    let name = String::from_utf8_lossy(&name[..end]);
    // macOS adds the network's domain, usually ".local".
    name.split('.').next().unwrap_or_default().into()
}

#[cfg(not(unix))]
fn host_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::super::peers::tests::Folder;
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const MAC: &str = "02:11:22:33:44:55";

    fn no_packets(mac: Mac) -> Result<usize, String> {
        assert_eq!(mac.to_string(), MAC);
        Ok(12)
    }

    fn no_wake(_: Mac) -> Result<usize, String> {
        panic!("must not wake")
    }

    fn me() -> Value {
        json!({"name": "me", "macs": [], "warnings": []})
    }

    fn api(dir: &Folder, read_only: bool) -> Api {
        Api::new(read_only, Ok(dir.file()), no_packets, me)
    }

    /// Serves `api` on loopback as voxl does, with the Origin check in front.
    async fn serve(api: Api) -> std::net::SocketAddr {
        let access = Arc::new(crate::access::Access::new(None, None));
        let app = api.router().layer(axum::middleware::from_fn_with_state(
            access,
            crate::access::check,
        ));
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(tcp, app).await.unwrap() });
        addr
    }

    /// One request; `headers` are whole lines. The answer's status, head and JSON.
    async fn send(
        addr: std::net::SocketAddr,
        request: &str,
        headers: &[&str],
        body: &str,
    ) -> (u16, String, Value) {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        let headers: String = headers.iter().map(|h| format!("{h}\r\n")).collect();
        let text = format!(
            "{request} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        );
        tcp.write_all(text.as_bytes()).await.unwrap();
        let mut answer = String::new();
        tcp.read_to_string(&mut answer).await.unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        let body = serde_json::from_str(body).unwrap_or(Value::Null);
        (status, head.to_ascii_lowercase(), body)
    }

    const JSON: &str = "Content-Type: application/json";

    #[tokio::test]
    async fn a_machine_is_saved_listed_and_woken() {
        let dir = Folder::new();
        let addr = serve(api(&dir, false)).await;
        let (status, head, empty) = send(addr, "GET /peers", &[], "").await;
        assert_eq!((status, &empty), (200, &json!({"peers": [], "self": me()})));
        assert!(head.contains("cache-control: no-store"));

        // The viewer may send back what GET gave it.
        let list = json!([{"name": "pc", "mac": "02-11-22-33-44-55", "url": null, "awake": true}]);
        let saved = json!([{"name": "pc", "mac": MAC, "url": null}]);
        for sent in [list.clone(), json!({ "peers": list })] {
            let (status, _, body) = send(addr, "PUT /peers", &[JSON], &sent.to_string()).await;
            assert_eq!((status, &body["peers"]), (200, &saved));
        }
        let (_, _, body) = send(addr, "GET /peers", &[], "").await;
        assert_eq!(body["peers"], saved);

        let (status, _, body) = send(addr, "POST /wake", &[JSON], r#"{"name":"PC"}"#).await;
        assert_eq!((status, body), (200, json!({"sent": 12})));
        let (status, head, body) = send(addr, "POST /wake", &[JSON], r#"{"name":"pc"}"#).await;
        assert_eq!(status, 429, "{body}");
        assert!(head.contains("retry-after: 3"), "{head}");
    }

    #[tokio::test]
    async fn only_saved_machines_are_woken() {
        let dir = Folder::new();
        dir.write(&json!([{"name": "pc", "mac": MAC}]).to_string());
        let mut api = api(&dir, false);
        api.wake = no_wake;
        let addr = serve(api).await;
        for (body, expected) in [
            (r#"{"name":"other"}"#, 404),
            (r#"{"name":"02:11:22:33:44:55"}"#, 404),
            (r#"{"mac":"02:11:22:33:44:55"}"#, 400),
            ("[]", 400),
            ("{", 400),
        ] {
            let (status, ..) = send(addr, "POST /wake", &[JSON], body).await;
            assert_eq!(status, expected, "{body}");
        }
    }

    #[tokio::test]
    async fn a_bad_list_is_refused_and_a_bad_file_kept() {
        let dir = Folder::new();
        let addr = serve(api(&dir, false)).await;
        let big = format!("[{}]", " ".repeat(peers::MAX_BYTES));
        for (body, expected) in [
            ("{", 400),
            ("{}", 400),
            (r#"[{"name":"pc","mac":"x"}]"#, 400),
            (&big, 413),
        ] {
            let (status, ..) = send(addr, "PUT /peers", &[JSON], body).await;
            assert_eq!(status, expected);
            assert!(!dir.file().exists());
        }
        dir.write("[{oops");
        let (status, _, body) = send(addr, "PUT /peers", &[JSON], "[]").await;
        assert_eq!(status, 409, "{body}");
        let (status, _, body) = send(addr, "GET /peers", &[], "").await;
        assert_eq!(status, 500);
        assert!(body["error"].as_str().unwrap().contains("peers.json"));
        assert_eq!(std::fs::read_to_string(dir.file()).unwrap(), "[{oops");
    }

    #[tokio::test]
    async fn read_only_viewers_get_nothing() {
        let dir = Folder::new();
        let saved = json!([{"name": "pc", "mac": MAC}]).to_string();
        dir.write(&saved);
        let mut api = api(&dir, true);
        api.wake = no_wake;
        let addr = serve(api).await;
        for (request, body) in [
            ("GET /peers", ""),
            ("PUT /peers", "[]"),
            ("POST /wake", r#"{"name":"pc"}"#),
        ] {
            let (status, _, body) = send(addr, request, &[JSON], body).await;
            assert_eq!(status, 403, "{request}");
            assert_eq!(body, json!({"error": "not for read-only viewers"}));
        }
        assert_eq!(std::fs::read_to_string(dir.file()).unwrap(), saved);
    }

    #[tokio::test]
    async fn other_sites_are_refused() {
        let dir = Folder::new();
        let saved = json!([{"name": "pc", "mac": MAC}]).to_string();
        dir.write(&saved);
        let mut api = api(&dir, false);
        api.wake = no_wake;
        let addr = serve(api).await;
        let origin = "Origin: https://another-site.example";
        let wake = r#"{"name":"pc"}"#;
        for (request, headers, body, expected) in [
            ("GET /peers", vec![origin], "", 403),
            ("PUT /peers", vec![origin, JSON], "[]", 403),
            ("POST /wake", vec![origin, JSON], wake, 403),
            ("POST /wake", vec!["Origin: null", JSON], wake, 403),
            // A page's image or link, which names no origin.
            ("GET /peers", vec!["Sec-Fetch-Site: cross-site"], "", 403),
            ("GET /peers", vec!["Sec-Fetch-Site: same-site"], "", 403),
            ("GET /peers", vec!["Sec-Fetch-Site: same-origin"], "", 200),
            // What a form can send.
            ("POST /wake", vec!["Content-Type: text/plain"], wake, 415),
            ("POST /wake", vec![], wake, 415),
            (
                "POST /wake",
                vec!["Content-Type: application/x-www-form-urlencoded"],
                wake,
                415,
            ),
            ("PUT /peers", vec!["Content-Type: text/plain"], "[]", 415),
            ("GET /wake", vec![], "", 405),
        ] {
            let (status, ..) = send(addr, request, &headers, body).await;
            assert_eq!(status, expected, "{request} {headers:?}");
        }
        assert_eq!(std::fs::read_to_string(dir.file()).unwrap(), saved);
    }

    #[tokio::test]
    async fn awake_is_whether_the_port_answers() {
        let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let down = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = |t: &TcpListener| format!("http://{}/", t.local_addr().unwrap());
        let list = json!([
            {"name": "up", "mac": MAC, "url": at(&up)},
            {"name": "down", "mac": MAC, "url": at(&down)},
            {"name": "unknown", "mac": MAC},
        ]);
        drop(down);
        let dir = Folder::new();
        dir.write(&list.to_string());
        let addr = serve(api(&dir, false)).await;
        let (_, _, body) = send(addr, "GET /peers", &[], "").await;
        assert_eq!(body["peers"][0]["awake"], true);
        assert_eq!(body["peers"][1]["awake"], false);
        assert!(body["peers"][2].get("awake").is_none());
        // Nothing is said on the connection.
        let (mut seen, _) = up.accept().await.unwrap();
        let mut said = Vec::new();
        seen.read_to_end(&mut said).await.unwrap();
        assert!(said.is_empty());
        // Asking again at once doesn't connect again.
        send(addr, "GET /peers", &[], "").await;
        let again = tokio::time::timeout(Duration::from_millis(50), up.accept()).await;
        assert!(again.is_err());
    }

    /// Loopback ports that never answer: their queue of waiting connections is full.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sleeping_machines_are_checked_at_once() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let full = socket.listen(1).unwrap();
        let at = full.local_addr().unwrap();
        let mut waiting = Vec::new();
        while let Ok(c) =
            tokio::time::timeout(Duration::from_millis(100), TcpStream::connect(at)).await
        {
            waiting.push(c.unwrap());
        }
        let list: Vec<Value> = (0..peers::MAX_PEERS)
            // Paths of their own, so that each is checked.
            .map(|i| json!({"name": format!("pc {i}"), "mac": MAC, "url": format!("http://{at}/{i}")}))
            .collect();
        let dir = Folder::new();
        dir.write(&json!(list).to_string());
        let addr = serve(api(&dir, false)).await;
        let start = Instant::now();
        let (_, _, body) = send(addr, "GET /peers", &[], "").await;
        assert!(start.elapsed() >= CHECK, "{:?}", start.elapsed());
        assert!(start.elapsed() < CHECK * 4, "{:?}", start.elapsed());
        let peers = body["peers"].as_array().unwrap();
        assert_eq!(peers.len(), peers::MAX_PEERS);
        assert!(peers.iter().all(|p| p["awake"] == false));
    }

    #[test]
    fn wakes_are_limited() {
        let mac = |n: u8| format!("02:00:00:00:00:{n:02x}").parse::<Mac>().unwrap();
        let mut wakes = Wakes::default();
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        assert_eq!(wakes.take(mac(0), after(0)), Ok(()));
        assert_eq!(wakes.take(mac(0), after(1000)), Err(Duration::from_secs(2)));
        assert_eq!(wakes.take(mac(0), after(3000)), Ok(()));
        for n in 2..WAKES as u8 {
            assert_eq!(wakes.take(mac(n), after(3000)), Ok(()));
        }
        assert_eq!(
            wakes.take(mac(99), after(4000)),
            Err(Duration::from_secs(26))
        );
        assert_eq!(wakes.0.len(), WAKES);
        assert_eq!(wakes.take(mac(99), after(30_000)), Ok(()));
        assert!(wakes.take(mac(98), after(30_000)).is_err());
    }
}
