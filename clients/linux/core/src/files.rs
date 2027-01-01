//! Mirrors VoxlKit/FileClient.swift, MachineAccess.swift and VoxlProtocol/FileRequest.swift.

pub use crate::http::TransferMeter;
use crate::http::{Exchange, Transfer};
use crate::library::Machine;
use crate::local::PartialFile;
pub use crate::local::{Conflict, Destination};
use crate::trust;
use crate::upload::UploadFile;
pub use crate::upload::{TransferProblem, UploadItem, UploadPlan};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use std::cmp::Ordering;
use std::fmt::{self, Write};
use std::{path::PathBuf, time::Duration};
use url::Position;

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RemoteFile {
    pub name: String,
    #[serde(rename = "dir")]
    pub is_folder: bool,
    pub size: u64,
    /// Milliseconds since 1970.
    #[serde(rename = "mtime")]
    pub modified: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(from = "Listing")]
pub struct RemoteFolder {
    pub files: Vec<RemoteFile>,
    pub is_cut_short: bool,
}

impl RemoteFolder {
    pub const LIMIT: usize = 5000;
}

pub struct RemotePath;
impl RemotePath {
    pub fn join(folder: &str, name: &str) -> String {
        if folder.is_empty() {
            name.to_owned()
        } else {
            format!("{folder}/{name}")
        }
    }
    pub fn parent(path: &str) -> String {
        let mut parts = path.split('/').filter(|s| !s.is_empty());
        parts.next_back();
        parts.collect::<Vec<_>>().join("/")
    }
    pub fn title(path: &str) -> String {
        path.rsplit('/')
            .find(|s| !s.is_empty())
            .map_or_else(|| "Home".into(), crate::names::LocalName::clean)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Saved {
    pub path: String,
    #[serde(rename = "dropReceipt")]
    pub receipt: Option<String>,
}

#[derive(Clone)]
pub struct MachineAccess {
    machine: Machine,
    password: String,
}

impl MachineAccess {
    pub fn new(machine: Machine, password: String) -> Self {
        Self { machine, password }
    }
}

#[derive(Clone)]
pub struct FileClient {
    access: MachineAccess,
    patience: Duration,
}

impl FileClient {
    pub const DROP_LIMIT: usize = 256;

    pub fn new(machine: Machine, password: String) -> Self {
        Self::from_access(MachineAccess::new(machine, password))
    }
    pub fn from_access(access: MachineAccess) -> Self {
        Self {
            access,
            patience: Duration::from_secs(30),
        }
    }
    pub fn with_patience(mut self, patience: Duration) -> Self {
        self.patience = patience;
        self
    }
    fn exchange(&self, request: FileRequest) -> Exchange<'_> {
        Exchange {
            access: &self.access,
            patience: self.patience,
            request,
        }
    }

    /// Any other page of the machine's that talks JSON.
    pub async fn call<T: DeserializeOwned + Send + 'static>(
        &self,
        method: &'static str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<T, TransferProblem> {
        let request = match body {
            Some(value) => FileRequest {
                method,
                ..FileRequest::post(path, value)
            },
            None => FileRequest {
                method,
                target: path.into(),
                headers: String::new(),
                body: Vec::new(),
                length: 0,
            },
        };
        self.answer(request, self.patience).await
    }

    async fn answer<T: DeserializeOwned + Send + 'static>(
        &self,
        request: FileRequest,
        patience: Duration,
    ) -> Result<T, TransferProblem> {
        let mut exchange = self.exchange(request);
        exchange.patience = patience;
        let body = exchange.run(Transfer::Message).await?;
        tokio::task::spawn_blocking(move || decode(&body))
            .await
            .map_err(|_| TransferProblem::malformed())?
    }

    pub async fn list(&self, folder: &str) -> Result<RemoteFolder, TransferProblem> {
        if folder.len() > 4096 {
            return Err(TransferProblem::malformed());
        }
        self.answer(FileRequest::list(folder), self.patience).await
    }

    pub async fn start_drop(&self, x: i32, y: i32) -> Option<String> {
        #[derive(Deserialize)]
        struct Answer {
            batch: Option<String>,
        }
        self.answer::<Answer>(FileRequest::start_drop(x, y), Duration::from_secs(3))
            .await
            .ok()?
            .batch
            .filter(|s| is_token(s))
    }

    pub async fn finish_drop(&self, batch: &str, files: &[Saved]) -> bool {
        #[derive(Deserialize)]
        struct Answer {
            dropped: bool,
        }
        if files.len() > Self::DROP_LIMIT || !is_token(batch) {
            return false;
        }
        let receipts: Option<Vec<_>> = files
            .iter()
            .map(|f| f.receipt.as_deref().filter(|s| is_token(s)))
            .collect();
        let Some(receipts) = receipts.filter(|v| !v.is_empty()) else {
            return false;
        };
        self.answer::<Answer>(FileRequest::finish_drop(batch, &receipts), self.patience)
            .await
            .is_ok_and(|a| a.dropped)
    }

    pub async fn upload(
        &self,
        item: &UploadItem,
        batch: Option<&str>,
        meter: &TransferMeter,
    ) -> Result<Saved, TransferProblem> {
        let file = UploadFile::open(&item.path).await?;
        if file.size != item.size {
            return Err(TransferProblem::Changed);
        }
        let request = FileRequest::upload(&item.name, &item.folder, file.size, batch);
        let body = self
            .exchange(request)
            .run(Transfer::Upload(file, meter))
            .await?;
        let mut saved: Saved = decode(&body)?;
        saved.receipt = saved.receipt.filter(|s| is_token(s));
        if saved.path.len() > 4096 {
            return Err(TransferProblem::malformed());
        }
        Ok(saved)
    }

    pub async fn download(
        &self,
        remote: &RemoteFile,
        folder: &str,
        destination: Destination,
        meter: &TransferMeter,
    ) -> Result<PathBuf, TransferProblem> {
        if folder.len() > 4096 || remote.name.len() > 1024 {
            return Err(TransferProblem::malformed());
        }
        // Record only the origin, never credentials, a query or the remote path.
        let origin = self.access.machine.url.origin().ascii_serialization();
        let mut partial = PartialFile::new(destination, origin).await?;
        if !remote.is_folder {
            partial.limit(remote.size);
        }
        let request = FileRequest::download(&RemotePath::join(folder, &remote.name));
        let mut started = false;
        match self
            .exchange(request)
            .run(Transfer::Download(&mut partial, meter, &mut started))
            .await
        {
            Ok(_) => partial.finish().await,
            Err(TransferProblem::LostConnection) if started => {
                drop(partial);
                Err(self.why(remote, folder).await)
            }
            Err(e) => Err(e),
        }
    }

    // voxl hangs up if a file becomes shorter while it's being sent.
    async fn why(&self, remote: &RemoteFile, folder: &str) -> TransferProblem {
        let Ok(now) = self
            .answer::<RemoteFolder>(FileRequest::list(folder), Duration::from_secs(5))
            .await
        else {
            return TransferProblem::LostConnection;
        };
        match now.files.iter().find(|f| f.name == remote.name) {
            None if !now.is_cut_short => TransferProblem::Vanished,
            Some(_) if remote.is_folder => TransferProblem::Refused(
                "The machine stopped before all of the folder was sent.".into(),
            ),
            Some(file) if file != remote => TransferProblem::Changed,
            _ => TransferProblem::LostConnection,
        }
    }
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, TransferProblem> {
    serde_json::from_slice(body).map_err(|_| TransferProblem::malformed())
}

impl fmt::Debug for MachineAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MachineAccess")
    }
}

impl MachineAccess {
    pub(crate) async fn connect(&self) -> Result<trust::Stream, TransferProblem> {
        trust::connect(&self.machine.url, self.machine.certificate.as_deref())
            .await
            .map_err(|e| match e {
                trust::Error::UnknownCertificate(_) => TransferProblem::CertificateChanged,
                trust::Error::Io(_) => TransferProblem::LostConnection,
            })
    }

    pub(crate) fn refusal(&self, status: u16, body: &[u8]) -> TransferProblem {
        TransferProblem::answer(status, body, &self.password)
    }

    pub(crate) fn head(&self, request: &FileRequest) -> Result<Vec<u8>, TransferProblem> {
        if self.password.chars().any(char::is_control) {
            return Err(TransferProblem::SignInRefused);
        }
        let url = &self.machine.url;
        if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
            return Err(TransferProblem::LostConnection);
        }
        let host = &url[Position::BeforeHost..Position::AfterPort];
        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept-Encoding: identity\r\n",
            request.method, request.target
        );
        if !self.password.is_empty() {
            head.push_str("Authorization: Bearer ");
            head.push_str(&self.password);
            head.push_str("\r\n");
        }
        head.push_str(&request.headers);
        if request.method != "GET" {
            let _ = write!(head, "Content-Length: {}\r\n", request.length);
        }
        head.push_str("\r\n");
        Ok(head.into_bytes())
    }
}

/// Only MachineAccess can add a password. Request targets are always origin-relative.
pub(crate) struct FileRequest {
    method: &'static str,
    target: String,
    headers: String,
    pub body: Vec<u8>,
    length: u64,
}

fn is_token(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

impl FileRequest {
    fn get(endpoint: &str, path: &str) -> Self {
        Self {
            method: "GET",
            target: format!("/files/{endpoint}?path={}", encode(path)),
            headers: String::new(),
            body: Vec::new(),
            length: 0,
        }
    }
    fn list(path: &str) -> Self {
        Self::get("list", path)
    }
    fn download(path: &str) -> Self {
        Self::get("download", path)
    }

    fn upload(name: &str, sub: &str, length: u64, batch: Option<&str>) -> Self {
        let mut target = format!("/files/upload?name={}", encode(name));
        if !sub.is_empty() {
            target.push_str(&format!("&sub={}", encode(sub)));
        }
        let mut headers =
            "X-Voxl-Upload: 1\r\nContent-Type: application/octet-stream\r\n".to_owned();
        if let Some(token) = batch.filter(|s| is_token(s)) {
            let _ = write!(headers, "X-Voxl-Drop-Batch: {token}\r\n");
        }
        Self {
            method: "PUT",
            target,
            headers,
            body: Vec::new(),
            length,
        }
    }

    fn post(path: &str, value: serde_json::Value) -> Self {
        let body = value.to_string().into_bytes();
        Self {
            method: "POST",
            target: path.into(),
            headers: "X-Voxl-Upload: 1\r\nContent-Type: application/json\r\n".into(),
            length: body.len() as u64,
            body,
        }
    }
    fn start_drop(x: i32, y: i32) -> Self {
        Self::post("/files/drop/start", json!({"x": x, "y": y}))
    }
    fn finish_drop(batch: &str, receipts: &[&str]) -> Self {
        Self::post("/files/drop", json!({"batch": batch, "receipts": receipts}))
    }
}

#[derive(Deserialize)]
struct Listing {
    entries: Vec<RemoteFile>,
}

impl From<Listing> for RemoteFolder {
    fn from(listing: Listing) -> Self {
        let is_cut_short = listing.entries.len() >= Self::LIMIT;
        let mut entries: Vec<_> = listing
            .entries
            .into_iter()
            .take(Self::LIMIT)
            .filter(|f| {
                !matches!(f.name.as_str(), "" | "." | "..")
                    && f.name.len() <= 1024
                    && !f.name.contains(['/', '\0'])
            })
            .map(|f| (f.name.to_lowercase(), f))
            .collect();
        entries.sort_by(|(an, a), (bn, b)| {
            b.is_folder
                .cmp(&a.is_folder)
                .then_with(|| {
                    if a.is_folder {
                        Ordering::Equal
                    } else {
                        b.modified.total_cmp(&a.modified)
                    }
                })
                .then_with(|| natural(an.as_bytes(), bn.as_bytes()))
        });
        Self {
            files: entries.into_iter().map(|(_, f)| f).collect(),
            is_cut_short,
        }
    }
}

// Compare digit runs by magnitude, even if they're too long to fit an integer.
fn natural(mut a: &[u8], mut b: &[u8]) -> Ordering {
    fn number(s: &[u8]) -> (&[u8], &[u8]) {
        let (digits, rest) = s.split_at(s.iter().take_while(|c| c.is_ascii_digit()).count());
        (
            &digits[digits.iter().take_while(|&&c| c == b'0').count()..],
            rest,
        )
    }
    while !a.is_empty() && !b.is_empty() {
        if a[0].is_ascii_digit() && b[0].is_ascii_digit() {
            let (x, ar) = number(a);
            let (y, br) = number(b);
            let ord = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
            if ord != Ordering::Equal {
                return ord;
            }
            (a, b) = (ar, br);
        } else if a[0] != b[0] {
            return a[0].cmp(&b[0]);
        } else {
            (a, b) = (&a[1..], &b[1..]);
        }
    }
    a.len().cmp(&b.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::io;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::{sleep, timeout};
    use uuid::Uuid;

    type Test = Result<(), Box<dyn std::error::Error>>;

    struct Request {
        target: String,
        authorized: bool,
        batch: bool,
        length: usize,
        digest: [u8; 32],
    }

    struct Server {
        machine: Machine,
        requests: Arc<Mutex<Vec<Request>>>,
        task: tokio::task::JoinHandle<io::Result<()>>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn reply(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    impl Server {
        async fn new(answer: String) -> io::Result<Self> {
            Self::serve(false, usize::MAX, false, move |_| answer.clone()).await
        }

        // A fresh loopback port per test. Record a digest, never the body or password.
        async fn serve(
            tls: bool,
            limit: usize,
            hold: bool,
            answer: impl Fn(&str) -> String + Send + 'static,
        ) -> io::Result<Self> {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let scheme = if tls { "https" } else { "http" };
            let identity = tls.then(trust::test_server);
            let machine = Machine {
                id: Uuid::new_v4(),
                name: "test".into(),
                url: format!("{scheme}://{}", listener.local_addr()?)
                    .parse()
                    .map_err(io::Error::other)?,
                certificate: identity.as_ref().map(|(_, pin)| pin.clone()),
                os: None,
            };
            let requests = Arc::new(Mutex::new(Vec::new()));
            let seen = requests.clone();
            let task = tokio::spawn(async move {
                loop {
                    let (tcp, _) = listener.accept().await?;
                    let stream: trust::Stream = match &identity {
                        Some((tls, _)) => match tls.accept(tcp).await {
                            Ok(stream) => Box::new(stream),
                            Err(_) => continue,
                        },
                        None => Box::new(tcp),
                    };
                    let mut reader = BufReader::new(stream);
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        if reader.read_line(&mut head).await? == 0 {
                            break;
                        }
                    }
                    if head.is_empty() {
                        continue;
                    }
                    let target = head
                        .split_ascii_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_owned();
                    let expected = head
                        .lines()
                        .find_map(|s| s.strip_prefix("Content-Length: ")?.parse::<usize>().ok())
                        .unwrap_or_default();
                    let authorized = head.matches("synthetic").count() == 1
                        && head.lines().any(|s| s == "Authorization: Bearer synthetic");
                    let batch = head.lines().any(|s| s == "X-Voxl-Drop-Batch: b");
                    let mut length = 0;
                    let mut hasher = Sha256::new();
                    let mut buf = vec![0; 64 << 10];
                    while length < expected.min(limit) {
                        let n = reader.read(&mut buf).await?;
                        if n == 0 {
                            break;
                        }
                        length += n;
                        hasher.update(&buf[..n]);
                    }
                    let response = answer(&target);
                    seen.lock().push(Request {
                        target,
                        authorized,
                        batch,
                        length,
                        digest: hasher.finalize().into(),
                    });
                    reader.write_all(response.as_bytes()).await?;
                    reader.flush().await?;
                    if hold {
                        let _ = reader.read(&mut buf).await;
                    }
                }
            });
            Ok(Self {
                machine,
                requests,
                task,
            })
        }

        fn client(&self) -> FileClient {
            FileClient::new(self.machine.clone(), "synthetic".into())
                .with_patience(Duration::from_secs(3))
        }
    }

    fn remote(name: &str) -> RemoteFile {
        RemoteFile {
            name: name.into(),
            is_folder: false,
            size: 9,
            modified: 1.0,
        }
    }

    async fn item(folder: &Path, data: &[u8]) -> Result<UploadItem, TransferProblem> {
        let path = folder.join("a");
        fs::write(&path, data)?;
        UploadPlan::new(&[path], Some("linux"))
            .await?
            .items
            .pop()
            .ok_or(TransferProblem::Vanished)
    }

    #[test]
    fn listing_and_paths() -> Test {
        let folder: RemoteFolder = decode(br#"{"path":"","entries":[{"name":"b","dir":false,"size":1,"mtime":1},{"name":"../x","dir":false,"size":1,"mtime":9},{"name":"..","dir":true,"size":1,"mtime":9},{"name":"new","dir":false,"size":1,"mtime":5},{"name":"z10","dir":true,"size":0,"mtime":0},{"name":"Z2","dir":true,"size":0,"mtime":0}]}"#)?;
        assert_eq!(
            folder
                .files
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            ["Z2", "z10", "new", "b"]
        );
        assert_eq!(RemotePath::parent("a/b/c"), "a/b");
        assert_eq!(RemotePath::parent("a"), "");
        assert_eq!(RemotePath::parent("/a//b/c/"), "a/b");
        assert_eq!(RemotePath::join("", "a"), "a");
        assert_eq!(RemotePath::title("a/.b"), "_b");
        assert_eq!(RemotePath::title(""), "Home");
        let truncated = RemoteFolder::from(Listing {
            entries: vec![remote(".."); RemoteFolder::LIMIT],
        });
        assert!(truncated.is_cut_short && truncated.files.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn credentials_belong_to_one_header() -> Test {
        let server = Server::new(reply(
            200,
            r#"{"path":"a","entries":[],"batch":"b","dropped":true,"dropReceipt":"r"}"#,
        ))
        .await?;
        let home = tempfile::tempdir()?;
        let client = server.client();
        let meter = TransferMeter::default();
        client.list("Down loads").await?;
        let batch = client.start_drop(1, 2).await;
        assert_eq!(batch.as_deref(), Some("b"));
        let upload = item(home.path(), b"hello").await?;
        let saved = client.upload(&upload, batch.as_deref(), &meter).await?;
        assert!(client.finish_drop("b", &[saved]).await);
        assert!(!client.finish_drop("b", &[]).await);
        assert!(
            !client
                .finish_drop(
                    "b",
                    &[Saved {
                        path: "a".into(),
                        receipt: None
                    }]
                )
                .await
        );
        client
            .download(
                &RemoteFile {
                    size: 128,
                    ..remote("a")
                },
                "",
                Destination::new(home.path(), "b", Conflict::Stop),
                &TransferMeter::default(),
            )
            .await?;
        let requests = server.requests.lock();
        assert_eq!(requests.len(), 5);
        assert!(
            requests
                .iter()
                .all(|r| r.authorized && !r.target.contains("synthetic"))
        );
        assert_eq!(requests[0].target, "/files/list?path=Down%20loads");
        assert!(requests[2].batch);
        assert!(
            requests[3].digest
                == <[u8; 32]>::from(Sha256::digest(br#"{"batch":"b","receipts":["r"]}"#))
        );
        Ok(())
    }

    #[tokio::test]
    async fn header_injection_is_refused() -> Test {
        let server = Server::new(reply(200, "{}")).await?;
        let invalid = FileClient::new(server.machine.clone(), "a\r\nX: y".into());
        assert_eq!(invalid.list("").await, Err(TransferProblem::SignInRefused));
        assert!(server.requests.lock().is_empty());
        let mut ipv6 = FileClient::new(server.machine.clone(), String::new());
        ipv6.access.machine.url = "http://[::1]:8080/".parse()?;
        let plain = String::from_utf8(ipv6.access.head(&FileRequest::list(""))?)
            .ok()
            .ok_or("invalid header")?;
        assert!(plain.contains("Host: [::1]:8080\r\n") && !plain.contains("Authorization:"));
        let access = server.client().access;
        assert!(format!("{access:?}") == "MachineAccess");
        let request = FileRequest::upload(
            "a&path=/etc b\r\nX: y#%é",
            "x/y&z",
            3,
            Some("ab\r\nEvil: 1"),
        );
        assert_eq!(
            request.target,
            "/files/upload?name=a%26path%3D%2Fetc%20b%0D%0AX%3A%20y%23%25%C3%A9&sub=x%2Fy%26z"
        );
        let head = String::from_utf8(access.head(&request)?)
            .ok()
            .ok_or("invalid header")?;
        assert!(!head.contains("Evil") && head.ends_with("Content-Length: 3\r\n\r\n"));
        assert!(head.contains("\r\nX-Voxl-Upload: 1\r\n"));
        Ok(())
    }

    #[tokio::test]
    async fn only_the_accepted_certificate_gets_a_request() -> Test {
        let server =
            Server::serve(true, usize::MAX, false, |_| reply(200, r#"{"entries":[]}"#)).await?;
        let home = tempfile::tempdir()?;
        let upload = item(home.path(), b"private").await?;
        for pin in [Some(trust::test_server().1), None] {
            let mut client = server.client();
            client.access.machine.certificate = pin;
            let meter = TransferMeter::default();
            let dest = Destination::new(home.path(), "b", Conflict::Stop);
            assert_eq!(
                client.list("").await,
                Err(TransferProblem::CertificateChanged)
            );
            assert_eq!(
                client.upload(&upload, None, &meter).await,
                Err(TransferProblem::CertificateChanged)
            );
            assert_eq!(
                client.download(&remote("a"), "", dest, &meter).await,
                Err(TransferProblem::CertificateChanged)
            );
            assert!(client.start_drop(0, 0).await.is_none());
        }
        assert!(server.requests.lock().is_empty());
        assert_eq!(home.path().read_dir()?.count(), 1);
        assert!(server.client().list("").await?.files.is_empty());
        assert_eq!(server.requests.lock().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn no_redirects() -> Test {
        let other = Server::new(reply(200, "{}")).await?;
        let home = tempfile::tempdir()?;
        let upload = item(home.path(), b"x").await?;
        for status in [301, 302, 307, 308] {
            let server = Server::new(format!(
                "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nLocation: {}files/list\r\n\r\n",
                other.machine.url
            ))
            .await?;
            let client = server.client();
            let meter = TransferMeter::default();
            assert!(client.list("").await.is_err());
            assert!(client.upload(&upload, None, &meter).await.is_err());
            assert!(
                client
                    .download(
                        &remote("a"),
                        "",
                        Destination::new(home.path(), "b", Conflict::Stop),
                        &meter
                    )
                    .await
                    .is_err()
            );
            assert_eq!(server.requests.lock().len(), 3);
            assert!(other.requests.lock().is_empty());
            assert_eq!(home.path().read_dir()?.count(), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn whole_download_has_one_safe_name_and_no_execute_bits() -> Test {
        let home = tempfile::tempdir()?;
        let raw = "../../.\u{202e}evil\n.sh";
        for (answer, total) in [
            (reply(200, "hello"), Some(5)),
            ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhe\r\n3\r\nllo\r\n0\r\n\r\n".into(), None),
            (reply(200, ""), Some(0)),
        ] {
            let server = Server::new(answer).await?;
            let meter = TransferMeter::default();
            let dest = Destination::new(home.path(), raw, Conflict::Replace);
            let saved = server.client().download(&remote(raw), "Downloads", dest, &meter).await?;
            assert_eq!(saved, home.path().join("_._.._.evil_.sh"));
            assert_eq!(home.path().read_dir()?.count(), 1);
            assert_eq!(saved.metadata()?.permissions().mode() & 0o111, 0);
            let bytes = fs::read(&saved)?;
            assert!(if total == Some(0) { bytes.is_empty() } else { bytes == b"hello" });
            assert_eq!(meter.total(), total);
            assert_eq!(meter.done(), bytes.len() as u64);
            assert_eq!(meter.fraction(), total.map(|_| 1.0));
        }
        Ok(())
    }

    #[tokio::test]
    async fn no_unapproved_replacement_even_for_broken_symlinks() -> Test {
        let server = Server::new(reply(200, "new")).await?;
        let client = server.client();
        let home = tempfile::tempdir()?;
        let old = home.path().join("a.txt");
        fs::write(&old, b"old")?;
        symlink(home.path().join("elsewhere"), home.path().join("a 2.txt"))?;
        assert!(Destination::new(home.path(), "a 2.txt", Conflict::Stop).is_taken());
        let save = async |conflict| {
            let dest = Destination::new(home.path(), "a.txt", conflict);
            client
                .download(&remote("a.txt"), "", dest, &TransferMeter::default())
                .await
        };
        assert!(save(Conflict::Stop).await.is_err());
        assert_eq!(save(Conflict::KeepBoth).await?, home.path().join("a 3.txt"));
        assert!(fs::read(&old)? == b"old");
        assert_eq!(save(Conflict::Replace).await?, old);
        assert!(fs::read(&old)? == b"new");
        assert_eq!(home.path().read_dir()?.count(), 3);
        Ok(())
    }

    const CUT: &str = "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nhello";

    #[tokio::test]
    async fn failed_downloads_leave_nothing() -> Test {
        let home = tempfile::tempdir()?;
        for answer in [
            CUT,
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n",
            "HTTP/1.1 200 OK\r\n\r\nhello",
            "HTTP/1.1 404 Not Found\r\nContent-Length: 5\r\n\r\nhello",
            "HTTP/1.1 200 OK\r\nContent-Length: 99999999999999999\r\n\r\nhello",
        ] {
            let server = Server::new(answer.into()).await?;
            let dest = Destination::new(home.path(), "a", Conflict::Replace);
            assert!(
                server
                    .client()
                    .download(&remote("a"), "", dest, &TransferMeter::default())
                    .await
                    .is_err()
            );
            assert_eq!(home.path().read_dir()?.count(), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn cut_off_download_checks_the_listing() -> Test {
        let home = tempfile::tempdir()?;
        for (listing, expected) in [
            (r#"{"entries":[]}"#, TransferProblem::Vanished),
            (
                r#"{"entries":[{"name":"a","dir":false,"size":2,"mtime":2}]}"#,
                TransferProblem::Changed,
            ),
            (
                r#"{"entries":[{"name":"a","dir":false,"size":9,"mtime":1}]}"#,
                TransferProblem::LostConnection,
            ),
        ] {
            let server = Server::serve(false, usize::MAX, false, move |path| {
                if path.starts_with("/files/list") {
                    reply(200, listing)
                } else {
                    CUT.into()
                }
            })
            .await?;
            let dest = Destination::new(home.path(), "a", Conflict::Stop);
            assert_eq!(
                server
                    .client()
                    .download(&remote("a"), "", dest, &TransferMeter::default())
                    .await,
                Err(expected)
            );
            assert_eq!(home.path().read_dir()?.count(), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_unlinks_the_partial_and_timeout_ends_a_stalled_request() -> Test {
        let home = tempfile::tempdir()?;
        let server = Server::serve(false, usize::MAX, true, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello".into()
        })
        .await?;
        let client = server.client();
        let meter = TransferMeter::default();
        let progress = meter.clone();
        let dest = Destination::new(home.path(), "a", Conflict::Stop);
        let task = tokio::spawn(async move {
            let file = RemoteFile {
                size: 10,
                ..remote("a")
            };
            client.download(&file, "", dest, &progress).await
        });
        timeout(Duration::from_secs(3), async {
            while meter.done() != 5 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        assert_eq!(meter.fraction(), Some(0.5));
        assert!(!home.path().join("a").exists());
        let mut entries = home.path().read_dir()?;
        let scratch = entries.next().ok_or("missing scratch folder")??;
        assert!(entries.next().is_none() && scratch.file_type()?.is_dir());
        assert_eq!(scratch.metadata()?.permissions().mode() & 0o077, 0);
        task.abort();
        assert!(task.await.is_err_and(|e| e.is_cancelled()));
        assert_eq!(home.path().read_dir()?.count(), 0);
        let quick = server.client().with_patience(Duration::from_millis(300));
        assert_eq!(quick.list("").await, Err(TransferProblem::LostConnection));
        Ok(())
    }

    #[tokio::test]
    async fn uploads_arrive_unchanged() -> Test {
        let home = tempfile::tempdir()?;
        for size in [0, 1, 20_000_000] {
            let server =
                Server::new(reply(200, r#"{"path":"Downloads/a","dropReceipt":"r"}"#)).await?;
            let mut data = vec![0; size];
            for i in (0..size).step_by(4099) {
                data[i] = i as u8;
            }
            let upload = item(home.path(), &data).await?;
            let meter = TransferMeter::new(Some(size as u64));
            let saved = server.client().upload(&upload, None, &meter).await?;
            assert_eq!(saved.path, "Downloads/a");
            assert_eq!(meter.done(), size as u64);
            assert_eq!(meter.fraction(), Some(1.0));
            let requests = server.requests.lock();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].length, size);
            assert!(requests[0].digest == <[u8; 32]>::from(Sha256::digest(&data)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn hears_an_early_refusal_and_never_opens_a_connection_for_missing_files() -> Test {
        let home = tempfile::tempdir()?;
        let server = Server::serve(false, 1 << 20, false, |_| {
            reply(413, r#"{"error":"file is too large"}"#)
        })
        .await?;
        let mut upload = item(home.path(), b"").await?;
        upload.size = 40_000_000;
        fs::File::create(&upload.path)?.set_len(upload.size)?;
        let meter = TransferMeter::default();
        assert_eq!(
            server.client().upload(&upload, None, &meter).await,
            Err(TransferProblem::TooLarge)
        );
        assert!(server.requests.lock()[0].length < 40_000_000);
        fs::remove_file(&upload.path)?;
        assert_eq!(
            server.client().upload(&upload, None, &meter).await,
            Err(TransferProblem::Vanished)
        );
        assert_eq!(server.requests.lock().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn file_errors_do_not_echo_the_password() -> Test {
        let server = Server::new(reply(400, r#"{"error":"Bearer synth\u0065tic"}"#)).await?;
        let error = server.client().list("").await.unwrap_err();
        assert!(!format!("{error:?}").contains("synthetic"));
        Ok(())
    }

    #[tokio::test]
    async fn changed_upload_size_is_checked_before_connecting() -> Test {
        let server = Server::new(reply(200, r#"{"path":"a"}"#)).await?;
        let home = tempfile::tempdir()?;
        let upload = item(home.path(), b"old").await?;
        fs::write(&upload.path, b"replacement")?;
        assert_eq!(
            server
                .client()
                .upload(&upload, None, &TransferMeter::default())
                .await,
            Err(TransferProblem::Changed)
        );
        assert!(server.requests.lock().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_file_cannot_grow_past_the_listing() -> Test {
        let home = tempfile::tempdir()?;
        for answer in [
            reply(200, "0123456789"),
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nA\r\n0123456789\r\n0\r\n\r\n"
                .into(),
        ] {
            let server = Server::new(answer).await?;
            let dest = Destination::new(home.path(), "a", Conflict::Replace);
            let result = server
                .client()
                .download(&remote("a"), "", dest, &TransferMeter::default())
                .await;
            assert_eq!(result, Err(TransferProblem::Changed));
            assert_eq!(home.path().read_dir()?.count(), 0);
        }
        Ok(())
    }

    #[test]
    fn listing_limits_are_enforced_before_display() {
        let mut entries = vec![remote("a"); RemoteFolder::LIMIT + 3];
        entries[0] = remote("a\0b");
        entries[1] = remote(&"a".repeat(4096));
        let folder = RemoteFolder::from(Listing { entries });
        assert!(folder.files.len() <= RemoteFolder::LIMIT);
        assert!(folder.files.iter().all(|f| f.name == "a"));
    }

    #[tokio::test]
    async fn a_drop_token_cannot_amplify_across_an_upload_batch() -> Test {
        let server =
            Server::new(reply(200, &json!({"batch":"x".repeat(10000)}).to_string())).await?;
        assert!(server.client().start_drop(0, 0).await.is_none());
        Ok(())
    }
}
