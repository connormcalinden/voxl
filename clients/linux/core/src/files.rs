//! Mirrors VoxlKit/FileClient.swift, MachineAccess.swift and VoxlProtocol/FileRequest.swift.

pub use crate::http::TransferMeter;
use crate::library::Machine;
pub use crate::local::{Conflict, Destination};
pub use crate::upload::{TransferProblem, UploadItem, UploadPlan};
use serde::Deserialize;
use std::{path::PathBuf, time::Duration};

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

#[derive(Debug, Clone, PartialEq)]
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
    pub async fn list(&self, _folder: &str) -> Result<RemoteFolder, TransferProblem> {
        Err(TransferProblem::LostConnection)
    }
    pub async fn start_drop(&self, _x: i32, _y: i32) -> Option<String> {
        None
    }
    pub async fn finish_drop(&self, _batch: &str, _files: &[Saved]) -> bool {
        false
    }
    pub async fn upload(
        &self,
        _item: &UploadItem,
        _batch: Option<&str>,
        _meter: &TransferMeter,
    ) -> Result<Saved, TransferProblem> {
        Err(TransferProblem::LostConnection)
    }
    pub async fn download(
        &self,
        _remote: &RemoteFile,
        _folder: &str,
        _destination: Destination,
        _meter: &TransferMeter,
    ) -> Result<PathBuf, TransferProblem> {
        Err(TransferProblem::LostConnection)
    }
}
