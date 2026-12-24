//! The whole of `voxl wake` and the Machines API together, as a viewer and a terminal use
//! them. The server and the command run in processes of their own with their own config
//! folder, so nobody's real peers.json is touched, and `wake` sends to loopback in tests.

use super::{packet, peers, Mac};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// What the child processes below are told to do; unset, they are skipped.
const ROLE: &str = "VOXL_WAKE_TEST";
const PASSWORD: &str = "VOXL_WAKE_TEST_PASSWORD";
/// Before the address the server prints, as the test harness prints things too.
const AT: &str = "listening at ";
/// Three rounds to two ports of the one loopback address.
const SENT: u64 = 6;
const MAC: &str = "02:11:22:33:44:55";

/// Not a test of its own: the process the others start (see `child`).
#[test]
#[ignore = "started by the other tests"]
fn child_process() {
    match std::env::var(ROLE).as_deref() {
        Ok("server") => serve(false),
        Ok("read-only server") => serve(true),
        Ok(name) => std::process::exit(super::cli::run(&[name.to_string()])),
        Err(_) => {}
    }
}

/// Serves the real routes behind the login and the Origin check, in the order `run` puts
/// them, until the parent closes our input.
fn serve(read_only: bool) {
    use axum::middleware::from_fn_with_state;
    use std::sync::Arc;
    let login = crate::login::Login::new(None, std::env::var(PASSWORD).unwrap());
    let access = crate::access::Access::new(None, None);
    let app = super::router(read_only)
        .layer(from_fn_with_state(Arc::new(login), crate::login::check))
        .layer(from_fn_with_state(Arc::new(access), crate::access::check));
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        println!("\n{AT}{}", tcp.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(tcp, app).await.unwrap() });
        let _ = tokio::task::spawn_blocking(|| std::io::stdin().read(&mut [0])).await;
    });
}

/// A config folder of its own, deleted at the end.
struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("voxl-wake-{}", crate::login::random_password()));
        std::fs::create_dir(&dir).unwrap();
        Home(dir)
    }

    fn file(&self) -> PathBuf {
        self.0.join("voxl/peers.json")
    }

    fn write(&self, text: &str) {
        std::fs::create_dir_all(self.0.join("voxl")).unwrap();
        std::fs::write(self.file(), text).unwrap();
    }

    /// This test program again, running only `child_process`.
    fn child(&self, role: &str) -> Command {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["wake::tests::child_process", "--exact"])
            .args(["--include-ignored", "--nocapture"])
            .env(ROLE, role)
            .env("XDG_CONFIG_HOME", &self.0)
            .env("APPDATA", &self.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    /// `voxl wake <who>`: its exit code and all it printed.
    fn wake(&self, who: &str) -> (Option<i32>, String) {
        let out = self.child(who).output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        (out.status.code(), String::from_utf8(text).unwrap())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    child: Child,
    addr: SocketAddr,
    password: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(home: &Home, role: &str) -> Self {
        let password = crate::login::random_password();
        let mut child = home
            .child(role)
            .env(PASSWORD, &password)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let addr = BufReader::new(child.stdout.as_mut().unwrap())
            .lines()
            .map_while(Result::ok)
            .find_map(|l| l.strip_prefix(AT)?.parse().ok());
        // Made first, so that a failed start still stops the process.
        let server = Server {
            child,
            addr: addr.unwrap_or(([127, 0, 0, 1], 0).into()),
            password,
        };
        assert!(addr.is_some(), "the server didn't start");
        server
    }

    /// One request with these header lines: the answer's status and JSON.
    fn raw(&self, request: &str, headers: &[&str], body: &str) -> (u16, Value) {
        let mut tcp = TcpStream::connect(self.addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let headers: String = headers.iter().map(|h| format!("{h}\r\n")).collect();
        write!(
            tcp,
            "{request} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            self.addr,
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        tcp.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        (
            head.split(' ').nth(1).unwrap().parse().unwrap(),
            serde_json::from_str(body).unwrap_or(Value::Null),
        )
    }

    /// As the viewer sends it: signed in, from voxl's own page.
    fn send(&self, request: &str, body: Value) -> (u16, Value) {
        let login = format!("Authorization: Bearer {}", self.password);
        let origin = format!("Origin: http://{}", self.addr);
        let json = "Content-Type: application/json";
        self.raw(request, &[&login, &origin, json], &body.to_string())
    }
}

/// What a sleeping network card does: looks for its own address, sixteen times after six
/// 0xff bytes, anywhere in a packet. Written apart from `packet::magic` on purpose.
fn card_wakes(own: [u8; 6], packet: &[u8]) -> bool {
    packet
        .windows(102)
        .any(|w| w[..6] == [0xff; 6] && (0..16).all(|i| w[6 + i * 6..][..6] == own))
}

#[test]
fn a_machine_saved_in_the_viewer_is_woken_from_there_and_from_a_terminal() {
    let home = Home::new();
    let server = Server::start(&home, "server");
    let awake = TcpListener::bind("127.0.0.1:0").unwrap();
    let list = json!([
        {"name": "Office Mac", "mac": "2-11-22-33-44-55", "url": format!("http://{}", awake.local_addr().unwrap())},
        {"name": "pc", "mac": "02:11:22:33:44:56"},
    ]);
    let (status, body) = server.send("PUT /peers", list);
    assert_eq!(status, 200, "{body}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(home.file()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let (status, body) = server.send("GET /peers", Value::Null);
    assert_eq!(status, 200);
    assert_eq!(body["peers"][0]["mac"], MAC);
    assert_eq!(body["peers"][0]["awake"], true);
    assert!(body["peers"][1].get("awake").is_none(), "{body}");
    assert!(body["self"]["name"].is_string() && body["self"]["macs"].is_array());
    assert!(body["self"]["warnings"].is_array(), "{body}");

    assert_eq!(
        server.send("POST /wake", json!({"name": "Office Mac"})),
        (200, json!({ "sent": SENT }))
    );
    let (code, text) = home.wake("office mac");
    assert_eq!(code, Some(0), "{text}");
    assert!(
        text.contains(&format!("Sent {SENT} wake packets")),
        "{text}"
    );
    assert!(text.contains(MAC), "{text}");
    // The server's limit is no concern of the terminal's, nor is the saved list of a MAC.
    assert_eq!(home.wake("02-99-99-99-99-99").0, Some(0));
    let (code, text) = home.wake("laptop");
    assert_eq!(code, Some(1));
    assert!(text.contains("Office Mac, pc"), "{text}");
}

#[test]
fn a_file_edited_by_hand_counts_at_once_and_a_broken_one_survives() {
    let home = Home::new();
    let server = Server::start(&home, "server");
    assert_eq!(server.send("GET /peers", Value::Null).1["peers"], json!([]));
    home.write(&json!([{"name": "nas", "mac": MAC}]).to_string());
    let (_, body) = server.send("GET /peers", Value::Null);
    assert_eq!(body["peers"][0]["name"], "nas");
    assert_eq!(server.send("POST /wake", json!({"name": "nas"})).0, 200);

    let broken = format!("[{{\"name\": \"nas\", \"mac\": \"{MAC}\"}},]");
    home.write(&broken);
    let (status, body) = server.send("GET /peers", Value::Null);
    assert_eq!(status, 500);
    let why = body["error"].as_str().unwrap();
    assert!(why.contains("peers.json"), "{why}");
    assert_eq!(server.send("PUT /peers", json!([])).0, 409);
    assert_eq!(server.send("POST /wake", json!({"name": "nas"})).0, 500);
    let (code, text) = home.wake("nas");
    assert_eq!(code, Some(1));
    assert!(text.contains("peers.json"), "{text}");
    // A MAC address needs no list.
    assert_eq!(home.wake(MAC).0, Some(0));
    assert_eq!(std::fs::read_to_string(home.file()).unwrap(), broken);
}

#[test]
fn nothing_is_told_or_done_without_the_password_or_for_other_sites() {
    let home = Home::new();
    let saved = json!([{"name": "nas", "mac": MAC}]).to_string();
    home.write(&saved);
    let server = Server::start(&home, "server");
    let json = "Content-Type: application/json";
    let wake = r#"{"name":"nas"}"#;
    let login = format!("Authorization: Bearer {}", server.password);
    for (request, body) in [
        ("GET /peers", ""),
        ("PUT /peers", "[]"),
        ("POST /wake", wake),
    ] {
        let (status, answer) = server.raw(request, &[json], body);
        assert_eq!((status, answer), (401, Value::Null), "{request}");
        let wrong = "Authorization: Bearer 0123456789abcdef0123456789abcdef";
        assert_eq!(server.raw(request, &[json, wrong], body).0, 401);
        // A signed-in browser sends its password along with another site's requests.
        let other = "Origin: http://127.0.0.1:1";
        assert_eq!(server.raw(request, &[json, &login, other], body).0, 403);
    }
    // A form on another site, in a browser that names no origin.
    let form = "Content-Type: text/plain";
    assert_eq!(server.raw("POST /wake", &[form, &login], wake).0, 415);
    assert_eq!(server.raw("POST /wake", &[json, &login], wake).0, 200);
    assert_eq!(std::fs::read_to_string(home.file()).unwrap(), saved);

    let server = Server::start(&home, "read-only server");
    for (request, body) in [
        ("GET /peers", Value::Null),
        ("PUT /peers", json!([])),
        ("POST /wake", json!({"name": "nas"})),
    ] {
        let (status, answer) = server.send(request, body);
        assert_eq!(status, 403, "{request}");
        assert!(!answer.to_string().contains(MAC), "{answer}");
    }
    assert_eq!(std::fs::read_to_string(home.file()).unwrap(), saved);
}

#[test]
fn many_requests_at_once_stay_within_the_limits() {
    let home = Home::new();
    let list = |tag: usize| -> Value {
        (0..peers::MAX_PEERS)
            .map(|i| json!({"name": format!("pc {i}"), "mac": format!("02:00:00:00:{tag:02x}:{i:02x}")}))
            .collect()
    };
    let server = Server::start(&home, "server");
    let at_once = |f: &(dyn Fn(usize) -> (u16, Value) + Sync)| -> Vec<u16> {
        std::thread::scope(|s| {
            let all: Vec<_> = (0..24).map(|i| s.spawn(move || f(i).0)).collect();
            all.into_iter().map(|t| t.join().unwrap()).collect()
        })
    };
    // Whoever is last wins, whole.
    let saved = at_once(&|i| server.send("PUT /peers", list(i)));
    assert!(saved.iter().all(|s| *s == 200), "{saved:?}");
    let left = peers::load_from(&home.file()).unwrap();
    assert_eq!(left.len(), peers::MAX_PEERS);
    assert!(left
        .iter()
        .all(|p| p.mac.bytes()[4] == left[0].mac.bytes()[4]));
    assert_eq!(std::fs::read_dir(home.0.join("voxl")).unwrap().count(), 1);

    // One machine, asked for by everyone, is woken once.
    let same = at_once(&|_| server.send("POST /wake", json!({"name": "pc 0"})));
    assert_eq!(same.iter().filter(|s| **s == 200).count(), 1, "{same:?}");
    // And all of them together no faster than the limit.
    let each = at_once(&|i| server.send("POST /wake", json!({"name": format!("pc {i}")})));
    assert_eq!(each.iter().filter(|s| **s == 200).count(), 9, "{each:?}");
    assert!(same.iter().chain(&each).all(|s| matches!(s, 200 | 429)));
}

#[test]
fn the_card_of_the_saved_machine_and_no_other_hears_its_packet() {
    let home = Home::new();
    let own = [0x3c, 0x07, 0x54, 0x00, 0xff, 0x0a];
    home.write(
        r#"[{"name": "mac", "mac": "3c07.5400.ff0a"}, {"name": "pc", "mac": "3c:7:54:0:ff:b"}]"#,
    );
    let list = peers::load_from(&home.file()).unwrap();
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let port = socket.local_addr().unwrap().port();
    let heard = |name| {
        let mac = peers::find(&list, name).unwrap().mac;
        assert_eq!(packet::send(mac, &[packet::loopback()], &[port]), Ok(3));
        (0..3)
            .map(|_| {
                let mut data = [0; 300];
                let n = socket.recv(&mut data).unwrap();
                card_wakes(own, &data[..n])
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(heard("MAC"), [true; 3]);
    assert_eq!(heard("pc"), [false; 3]);
}

/// Anything people may type or paste is either an address that reads back or an error.
#[test]
fn no_text_breaks_the_address_parser() {
    let parts = [
        "0", "f", "ff", "0a", "1b", ":", "-", ".", " ", "é", "\0", "+1", "0x", "fff", "",
    ];
    // xorshift, seeded: the same texts each time.
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut read = 0;
    for _ in 0..200_000 {
        let mut text = String::new();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        // Mostly six groups with one separator, so that some are right.
        let odd = x % 4 == 0;
        for i in 0..6 {
            let pick = |shift: u32, n: usize| (x >> shift) as usize % n;
            text += parts[pick(8 + 6 * i, if odd { parts.len() } else { 5 })];
            if i < 5 {
                text += if odd { parts[5 + pick(3 * i, 5)] } else { ":" };
            }
        }
        if let Ok(mac) = text.parse::<Mac>() {
            read += 1;
            assert_eq!(mac.to_string().parse(), Ok(mac), "{text:?}");
            assert_eq!(mac.bytes()[0] & 1, 0, "{text:?}");
        }
    }
    assert!(read > 1000, "{read}");
}
