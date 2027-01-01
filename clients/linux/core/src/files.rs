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
        path.rsplit_once('/')
            .map_or_else(String::new, |(parent, _)| parent.to_owned())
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

    async fn answer<T: DeserializeOwned>(
        &self,
        request: FileRequest,
        patience: Duration,
    ) -> Result<T, TransferProblem> {
        let mut exchange = self.exchange(request);
        exchange.patience = patience;
        let body = exchange.run(Transfer::Message).await?;
        decode(&body)
    }

    pub async fn list(&self, folder: &str) -> Result<RemoteFolder, TransferProblem> {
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
    }

    pub async fn finish_drop(&self, batch: &str, files: &[Saved]) -> bool {
        #[derive(Deserialize)]
        struct Answer {
            dropped: bool,
        }
        let receipts: Option<Vec<_>> = files.iter().map(|f| f.receipt.as_deref()).collect();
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
        let request = FileRequest::upload(&item.name, &item.folder, file.size, batch);
        let body = self
            .exchange(request)
            .run(Transfer::Upload(file, meter))
            .await?;
        decode(&body)
    }

    pub async fn download(
        &self,
        remote: &RemoteFile,
        folder: &str,
        destination: Destination,
        meter: &TransferMeter,
    ) -> Result<PathBuf, TransferProblem> {
        let mut partial = PartialFile::new(destination).await?;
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
        if let Some(token) = batch.filter(|s| {
            (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
        }) {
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
            .filter(|f| !matches!(f.name.as_str(), "" | "." | "..") && !f.name.contains('/'))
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
