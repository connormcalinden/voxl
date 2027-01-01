//! Mirrors VoxlKit/UploadFile.swift and TransferProblem.swift.

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransferProblem {
    #[error("File transfer is turned off on this machine.")]
    TurnedOff,
    #[error("The machine didn’t accept the password.")]
    SignInRefused,
    #[error("The machine’s certificate changed, so nothing was sent.")]
    CertificateChanged,
    #[error("It’s larger than this machine allows.")]
    TooLarge,
    #[error("The machine’s disk is full.")]
    MachineIsFull,
    #[error("There isn’t enough space on this computer.")]
    LocalIsFull,
    #[error("The connection was lost.")]
    LostConnection,
    #[error("It changed during the transfer. Try again.")]
    Changed,
    #[error("It isn’t there any more.")]
    Vanished,
    #[error("{0}")]
    Local(String),
    #[error("{0}")]
    Refused(String),
}

impl TransferProblem {
    pub fn ends_batch(&self) -> bool {
        matches!(
            self,
            Self::TurnedOff
                | Self::SignInRefused
                | Self::CertificateChanged
                | Self::MachineIsFull
                | Self::LocalIsFull
                | Self::LostConnection
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadItem {
    pub path: PathBuf,
    pub name: String,
    pub folder: String,
    pub size: u64,
}
pub type Item = UploadItem;

#[derive(Debug, Clone, Default)]
pub struct UploadPlan {
    pub items: Vec<UploadItem>,
    pub skipped: usize,
    pub empty_folders: usize,
    pub has_folders: bool,
}

impl UploadPlan {
    pub async fn new(_dropped: &[PathBuf], _os: Option<&str>) -> Result<Self, TransferProblem> {
        Ok(Self::default())
    }
    pub fn total(&self) -> u64 {
        self.items
            .iter()
            .fold(0u64, |sum, item| sum.saturating_add(item.size))
    }
}
