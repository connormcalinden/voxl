//! One machine's uploads and downloads. Mirrors Files/Transfers.swift.

use crate::notify::Notifier;
use std::path::PathBuf;
use std::rc::Rc;
use voxl_client_core::library::Machine;
use voxl_client_core::protocol::Hello;

/// Something for the notice or the panel to show again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransfersChange {
    Progress,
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
}
