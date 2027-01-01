//! One machine's uploads and downloads. Mirrors Files/Transfers.swift.

use crate::notify::Notifier;
use std::path::PathBuf;
use std::rc::Rc;
use voxl_client_core::library::Machine;
use voxl_client_core::protocol::Hello;

// Files panel API. Re-export the corresponding core types here when they land.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteFile {
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    pub modified: f64,
}

pub struct RemoteFolder {
    pub files: Vec<RemoteFile>,
    pub is_cut_short: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    KeepBoth,
    Replace,
    Stop,
}

#[derive(Clone, Debug)]
pub struct Destination {
    pub folder: PathBuf,
    pub name: String,
    pub conflict: Conflict,
}

/// Something for the notice or the panel to show again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransfersChange {
    Progress,
    /// An upload ended, including a partial success. Refresh the listing.
    Done,
}

#[derive(Default)]
pub struct Transfers {
    pub changed: Notifier<TransfersChange>,
}

impl Transfers {
    pub fn new() -> Rc<Self> {
        Rc::default()
    }
    pub fn connect(&self, _rt: &tokio::runtime::Handle, _machine: Machine, _password: String) {}
    pub fn connected(&self, _hello: &Hello) {}
    /// Ends everything, deleting what's half done; the reason is shown if there is one.
    pub fn stop(&self, _why: Option<&str>) {}
    /// Uploads files and folders. `at` is the desktop point they were dropped on, if they
    /// should go to the app there.
    pub fn upload(self: &Rc<Self>, _paths: Vec<PathBuf>, _at: Option<(i32, i32)>) {}

    pub async fn list(&self, _folder: &str) -> Result<RemoteFolder, String> {
        Err("The machine is no longer connected.".into())
    }

    /// Returns the actual saved path. See ui::notices::downloads for progress and cancel.
    pub async fn download(
        self: &Rc<Self>,
        _file: RemoteFile,
        _folder: String,
        _destination: Destination,
    ) -> Result<PathBuf, String> {
        Err("The machine is no longer connected.".into())
    }
}
