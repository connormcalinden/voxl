//! Mirrors VoxlKit/LocalFile.swift.

use crate::names::LocalName;
use crate::upload::TransferProblem;
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
use rustix::io::Errno;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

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

const PART: &str = "download";

/// Keep both directory descriptors. Even if the destination moves during the
/// transfer, cleanup and publication still happen in the same directories.
#[derive(Debug)]
pub struct ScratchFolder {
    pub path: PathBuf,
    parent: OwnedFd,
    dir: OwnedFd,
    name: String,
}

impl ScratchFolder {
    pub fn new(folder: &Path) -> Result<Self, TransferProblem> {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY;
        let parent = fs::open(folder, flags, Mode::empty())?;
        let name = format!(".voxl-{}", Uuid::new_v4());
        fs::mkdirat(&parent, &name, Mode::RWXU)?;
        let dir = match fs::openat(&parent, &name, flags | OFlags::NOFOLLOW, Mode::empty()) {
            Ok(dir) => dir,
            Err(e) => {
                let _ = fs::unlinkat(&parent, &name, AtFlags::REMOVEDIR);
                return Err(e.into());
            }
        };
        Ok(Self {
            path: folder.join(&name),
            parent,
            dir,
            name,
        })
    }

    fn link(&self, name: &str) -> Result<(), Errno> {
        fs::linkat(&self.dir, PART, &self.parent, name, AtFlags::empty())
    }

    fn publish(&self, name: &str) -> Result<(), Errno> {
        match fs::renameat_with(&self.dir, PART, &self.parent, name, RenameFlags::NOREPLACE) {
            // A hard link also claims the name atomically. Drop removes the old link.
            // If neither operation works, leave the destination alone.
            Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => self.link(name),
            result => result,
        }
    }
}

impl Drop for ScratchFolder {
    fn drop(&mut self) {
        let _ = fs::unlinkat(&self.dir, PART, AtFlags::empty());
        let _ = fs::unlinkat(&self.parent, &self.name, AtFlags::REMOVEDIR);
    }
}

pub(crate) struct PartialFile {
    destination: Destination,
    scratch: ScratchFolder,
    file: File,
}

impl PartialFile {
    pub async fn new(destination: Destination, origin: String) -> Result<Self, TransferProblem> {
        tokio::task::spawn_blocking(move || {
            let scratch = ScratchFolder::new(&destination.folder)?;
            let fd = fs::openat(
                &scratch.dir,
                PART,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?;
            // Linux has no universal quarantine. Mark the private file before
            // publication on filesystems that support origin metadata.
            let _ = fs::fsetxattr(
                &fd,
                "user.xdg.origin.url",
                origin.as_bytes(),
                fs::XattrFlags::empty(),
            );
            Ok(Self {
                destination,
                scratch,
                file: File::from_std(fd.into()),
            })
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub fn reserve(&self, size: u64) -> Result<(), TransferProblem> {
        if let Ok(disk) = fs::fstatvfs(&self.file)
            && disk.f_bavail.saturating_mul(disk.f_frsize) < size
        {
            return Err(TransferProblem::LocalIsFull);
        }
        Ok(())
    }

    pub async fn write(&mut self, data: &[u8]) -> Result<(), TransferProblem> {
        self.file.write_all(data).await?;
        Ok(())
    }

    pub async fn finish(mut self) -> Result<PathBuf, TransferProblem> {
        self.file.flush().await?;
        self.file.sync_all().await?;
        drop(self.file);
        // Keep publication synchronous. A detached blocking task could otherwise
        // finish a rename after cancellation. Never inherit a replaced file's mode.
        let dest = self.destination;
        let base = LocalName::clean(&dest.name);
        if dest.conflict == Conflict::Replace {
            fs::renameat(&self.scratch.dir, PART, &self.scratch.parent, &base)?;
            return Ok(dest.folder.join(base));
        }
        for n in 1..=1000 {
            let name = if n == 1 {
                base.clone()
            } else {
                LocalName::numbered(&base, n)
            };
            match self.scratch.publish(&name) {
                Ok(()) => return Ok(dest.folder.join(name)),
                Err(Errno::EXIST) if dest.conflict == Conflict::KeepBoth => continue,
                Err(Errno::EXIST) => break,
                Err(e) => return Err(e.into()),
            }
        }
        Err(TransferProblem::Local(
            "There’s already a file with that name.".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn link_fallback_claims_a_name_without_overwriting() -> Result<(), TransferProblem> {
        let home = tempfile::tempdir()?;
        let scratch = ScratchFolder::new(home.path())?;
        fs::write(scratch.path.join(PART), b"complete")?;
        fs::write(home.path().join("taken"), b"earlier")?;
        assert_eq!(scratch.link("taken"), Err(Errno::EXIST));
        scratch.link("free")?;
        drop(scratch);
        assert!(fs::read(home.path().join("taken"))? == b"earlier");
        assert!(fs::read(home.path().join("free"))? == b"complete");
        assert_eq!(home.path().read_dir()?.count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_publication_keeps_both_complete_files() -> Result<(), TransferProblem> {
        let home = tempfile::tempdir()?;
        let dest = Destination::new(home.path(), "a.txt", Conflict::KeepBoth);
        let mut first = PartialFile::new(dest.clone(), "https://test".into()).await?;
        let mut second = PartialFile::new(dest, "https://test".into()).await?;
        first.write(b"one").await?;
        second.write(b"two").await?;
        let (one, two) = tokio::join!(first.finish(), second.finish());
        let (one, two) = (one?, two?);
        assert_ne!(one, two);
        assert!(fs::read(one)? == b"one" && fs::read(two)? == b"two");
        assert!(home.path().join("a.txt").is_file() && home.path().join("a 2.txt").is_file());
        assert_eq!(home.path().read_dir()?.count(), 2);
        Ok(())
    }
}
