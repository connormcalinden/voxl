//! Mirrors VoxlKit/UploadFile.swift and TransferProblem.swift.

use crate::files::RemotePath;
use crate::names::{RemoteName, is_format};
use rustix::fs::{self, CWD, Dir, Mode, OFlags};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use tokio::fs::File;
use tokio::io::AsyncReadExt;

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
    pub fn total(&self) -> u64 {
        self.items
            .iter()
            .fold(0u64, |sum, item| sum.saturating_add(item.size))
    }
}

impl TransferProblem {
    pub(crate) fn malformed() -> Self {
        Self::Refused("The machine’s answer couldn’t be read.".into())
    }

    pub(crate) fn answer(status: u16, body: &[u8], password: &str) -> Self {
        #[derive(serde::Deserialize)]
        struct Reason {
            error: String,
        }
        let said = serde_json::from_slice::<Reason>(body)
            .map(|r| r.error)
            .unwrap_or_default();
        match status {
            401 => Self::SignInRefused,
            403 if said.ends_with("disabled") => Self::TurnedOff,
            404 => Self::Vanished,
            413 => Self::TooLarge,
            500..
                if ["os error 28)", "os error 112)", "os error 122)"]
                    .iter()
                    .any(|e| said.contains(e)) =>
            {
                Self::MachineIsFull
            }
            _ if !said.is_empty() && (password.is_empty() || !said.contains(password)) => {
                let reason: String = said
                    .chars()
                    .take(200)
                    .map(|c| {
                        if c.is_control() || is_format(c) || matches!(c, '\u{2028}' | '\u{2029}') {
                            ' '
                        } else {
                            c
                        }
                    })
                    .collect();
                Self::Refused(format!("The machine said: {reason}"))
            }
            _ => Self::Refused(format!("The machine answered with an error ({status}).")),
        }
    }
}

impl From<Errno> for TransferProblem {
    fn from(e: Errno) -> Self {
        io::Error::from(e).into()
    }
}

impl From<io::Error> for TransferProblem {
    fn from(e: io::Error) -> Self {
        match Errno::from_io_error(&e) {
            Some(Errno::NOSPC | Errno::DQUOT) => Self::LocalIsFull,
            Some(Errno::NOENT) => Self::Vanished,
            _ => Self::Local(format!("{e}.")),
        }
    }
}

// Recheck the directories as well as the leaf when opening a planned file. A folder
// could have been replaced by a link while other uploads were running.
pub(crate) fn open(path: &Path, directory: bool) -> Result<std::fs::File, TransferProblem> {
    let common = OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut flags = common | OFlags::RDONLY;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    #[cfg(target_os = "linux")]
    {
        let mut dir = None;
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            let at = dir.as_ref().map_or(CWD, std::os::fd::AsFd::as_fd);
            let mode = if parts.peek().is_none() {
                flags
            } else {
                common | OFlags::DIRECTORY | OFlags::PATH
            };
            dir = Some(fs::openat(at, part.as_os_str(), mode, Mode::empty())?);
        }
        Ok(dir.ok_or(TransferProblem::Vanished)?.into())
    }
    #[cfg(not(target_os = "linux"))]
    Ok(fs::openat(CWD, path, flags, Mode::empty())?.into())
}

impl UploadPlan {
    pub async fn new(dropped: &[PathBuf], os: Option<&str>) -> Result<Self, TransferProblem> {
        let os = os.map(str::to_owned);
        let mut todo: Vec<_> = dropped
            .iter()
            .rev()
            .map(|p| (p.components().collect::<PathBuf>(), String::new()))
            .collect();
        // Dropping the receiver also stops a walk already running on the blocking pool.
        let (tx, _rx) = tokio::sync::oneshot::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let mut plan = Self::default();
            while let Some((path, folder)) = todo.pop() {
                if tx.is_closed() {
                    return Ok(plan);
                }
                let info = path.symlink_metadata()?;
                let name = RemoteName::clean(
                    &path.file_name().unwrap_or_default().to_string_lossy(),
                    os.as_deref(),
                );
                if info.is_file() {
                    plan.items.push(UploadItem {
                        path,
                        name,
                        folder,
                        size: info.len(),
                    });
                } else if info.is_dir() {
                    plan.has_folders = true;
                    let mut children = Vec::new();
                    for entry in Dir::new(open(&path, true)?)? {
                        if tx.is_closed() {
                            return Ok(plan);
                        }
                        let entry = entry?;
                        let bytes = entry.file_name().to_bytes();
                        if bytes != b"." && bytes != b".." {
                            children.push(path.join(OsStr::from_bytes(bytes)));
                        }
                    }
                    if children.is_empty() {
                        plan.empty_folders += 1;
                    }
                    children.sort_unstable();
                    let inside = RemotePath::join(&folder, &name);
                    todo.extend(children.into_iter().rev().map(|p| (p, inside.clone())));
                } else {
                    plan.skipped += 1;
                }
            }
            Ok(plan)
        })
        .await
        .map_err(io::Error::other)?
    }
}

pub(crate) struct UploadFile {
    file: File,
    pub size: u64,
    modified: (i64, i64),
    offset: u64,
}

impl UploadFile {
    pub async fn open(path: &Path) -> Result<Self, TransferProblem> {
        let path = path.to_owned();
        let file = tokio::task::spawn_blocking(move || open(&path, false))
            .await
            .map_err(io::Error::other)??;
        let file = File::from_std(file);
        let info = file.metadata().await?;
        if !info.is_file() {
            return Err(TransferProblem::Local("It isn’t a file.".into()));
        }
        Ok(Self {
            file,
            size: info.len(),
            modified: (info.mtime(), info.mtime_nsec()),
            offset: 0,
        })
    }

    /// Check the version before handing over the last piece.
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize, TransferProblem> {
        let remaining = self.size - self.offset;
        if remaining == 0 {
            return Ok(0);
        }
        let count = remaining.min(buf.len() as u64) as usize;
        let n = self.file.read(&mut buf[..count]).await?;
        if n == 0 {
            return Err(TransferProblem::Changed);
        }
        self.offset += n as u64;
        if self.offset == self.size {
            let now = self.file.metadata().await?;
            if self.size != now.len() || self.modified != (now.mtime(), now.mtime_nsec()) {
                return Err(TransferProblem::Changed);
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn answers_become_words() {
        use TransferProblem::*;
        for (code, body, expected) in [
            (403, r#"{"error":"uploads are disabled"}"#, TurnedOff),
            (401, "", SignInRefused),
            (413, "<html>", TooLarge),
            (
                507,
                r#"{"error":"cannot write: No space left on device (os error 28)"}"#,
                MachineIsFull,
            ),
            (404, "", Vanished),
            (
                500,
                r#"{"error":"a\nb\u202e"}"#,
                Refused("The machine said: a b ".into()),
            ),
        ] {
            assert_eq!(TransferProblem::answer(code, body.as_bytes(), ""), expected);
        }
        assert!(MachineIsFull.ends_batch() && !TooLarge.ends_batch());
        assert_eq!(TransferProblem::from(Errno::DQUOT), LocalIsFull);
    }

    #[tokio::test]
    async fn only_what_was_dropped() -> Result<(), TransferProblem> {
        let home = tempfile::tempdir()?;
        let root = home.path().join("Photos");
        fs::create_dir_all(root.join("a\\b/empty"))?;
        let private = home.path().join("private");
        fs::write(&private, b"private")?;
        fs::write(root.join("one"), b"1")?;
        fs::write(root.join("a\\b/two"), b"22")?;
        symlink(&private, root.join("link"))?;
        symlink(home.path(), root.join("up"))?;
        let plan = UploadPlan::new(std::slice::from_ref(&root), Some("linux")).await?;
        assert_eq!(
            plan.items
                .iter()
                .map(|f| format!("{}/{}", f.folder, f.name))
                .collect::<Vec<_>>(),
            ["Photos/a_b/two", "Photos/one"]
        );
        assert_eq!(
            (
                plan.total(),
                plan.skipped,
                plan.empty_folders,
                plan.has_folders
            ),
            (3, 2, 1, true)
        );
        let links = UploadPlan::new(&[root.join("link"), root.join("up/")], None).await?;
        assert!(links.items.is_empty() && links.skipped == 2);
        assert!(UploadFile::open(&root.join("link")).await.is_err());
        #[cfg(target_os = "linux")]
        {
            fs::rename(&root, home.path().join("original"))?;
            symlink(home.path(), &root)?;
            fs::write(home.path().join("one"), b"private")?;
            assert!(UploadFile::open(&plan.items[1].path).await.is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn changed_file_never_sends_its_last_piece() -> Result<(), TransferProblem> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("file");
        fs::write(&path, [0; 1000])?;
        let mut open = UploadFile::open(&path).await?;
        let other = home.path().join("other");
        fs::write(&other, [1; 1000])?;
        fs::rename(&other, &path)?;
        assert_eq!(open.read(&mut [0; 4096]).await?, 1000);

        let mut edited = UploadFile::open(&path).await?;
        assert_eq!(edited.read(&mut [0; 500]).await?, 500);
        let handle = fs::File::options().write(true).open(&path)?;
        handle.set_modified(std::time::UNIX_EPOCH)?;
        assert_eq!(
            edited.read(&mut [0; 500]).await,
            Err(TransferProblem::Changed)
        );
        let mut shorter = UploadFile::open(&path).await?;
        assert_eq!(shorter.read(&mut [0; 500]).await?, 500);
        handle.set_len(100)?;
        assert_eq!(
            shorter.read(&mut [0; 500]).await,
            Err(TransferProblem::Changed)
        );
        fs::remove_file(&path)?;
        assert!(matches!(
            UploadFile::open(&path).await,
            Err(TransferProblem::Vanished)
        ));
        Ok(())
    }
}
