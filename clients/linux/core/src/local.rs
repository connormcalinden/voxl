//! Mirrors VoxlKit/LocalFile.swift.

use crate::names::LocalName;
use crate::upload::TransferProblem;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    Stop,
    KeepBoth,
    Replace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub folder: PathBuf,
    pub name: String,
    pub conflict: Conflict,
}

impl Destination {
    pub fn new(folder: impl Into<PathBuf>, name: impl AsRef<str>, conflict: Conflict) -> Self {
        Self {
            folder: folder.into(),
            name: LocalName::clean(name.as_ref()),
            conflict,
        }
    }
    pub fn path(&self) -> PathBuf {
        self.folder.join(LocalName::clean(&self.name))
    }
    pub fn is_taken(&self) -> bool {
        self.path().symlink_metadata().is_ok()
    }
}

#[derive(Debug)]
pub struct ScratchFolder {
    pub path: PathBuf,
}
impl ScratchFolder {
    pub fn new(_folder: &Path) -> Result<Self, TransferProblem> {
        Err(TransferProblem::LostConnection)
    }
}
