//! Saved machines and open tabs. Mirrors VoxlKit/MachineStore.swift.

use crate::secrets::{SecretError, SecretStore};
use rustix::fs::{self, AtFlags, Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::fs::{DirBuilder, File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use url::Url;
use uuid::Uuid;

/// A machine the user added. Its password is in the secret store, never here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub id: Uuid,
    pub name: String,
    pub url: Url,
    /// SHA-256 of the self-signed certificate the user chose to trust.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    /// From its last hello.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Library {
    pub version: u32,
    pub machines: Vec<Machine>,
    /// Open machines in tab order, including those with a window of their own.
    pub tabs: Vec<Uuid>,
    /// The main window's tab.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<Uuid>,
    /// Machines with a window of their own. Not saved.
    #[serde(skip)]
    expanded: Vec<Uuid>,
}

impl Default for Library {
    fn default() -> Self {
        Self {
            version: 1,
            machines: Vec::new(),
            tabs: Vec::new(),
            selected: None,
            expanded: Vec::new(),
        }
    }
}

impl Library {
    pub fn machine(&self, id: Uuid) -> Option<&Machine> {
        self.machines.iter().find(|m| m.id == id)
    }
    pub fn expanded(&self) -> &[Uuid] {
        &self.expanded
    }
    /// The tabs in the main window.
    pub fn shown(&self) -> Vec<Uuid> {
        self.tabs
            .iter()
            .copied()
            .filter(|id| !self.expanded.contains(id))
            .collect()
    }
    /// Give a tab its own window, keeping its place among all the tabs.
    pub fn expand(&mut self, id: Uuid) {
        let Some(index) = self.shown().iter().position(|&t| t == id) else {
            return;
        };
        self.expanded.push(id);
        if self.selected == Some(id) {
            self.select_neighbour(index);
        }
    }

    pub fn put_back(&mut self, id: Uuid) {
        if let Some(index) = self.expanded.iter().position(|&t| t == id) {
            self.expanded.remove(index);
            self.selected.get_or_insert(id);
        }
    }

    pub fn close(&mut self, id: Uuid) {
        let index = self.shown().iter().position(|&t| t == id);
        self.tabs.retain(|t| *t != id);
        self.expanded.retain(|t| *t != id);
        if let Some(index) = index
            && self.selected == Some(id)
        {
            self.select_neighbour(index);
        }
    }

    fn select_neighbour(&mut self, index: usize) {
        let shown = self.shown();
        self.selected = shown.get(index).or_else(|| shown.last()).copied();
    }

    /// Reorder only the tabs in the main window.
    pub fn move_tab(&mut self, id: Uuid, to: usize) {
        let mut order = self.shown();
        let Some(from) = order.iter().position(|&t| t == id) else {
            return;
        };
        if to >= order.len() || from == to {
            return;
        }
        order.remove(from);
        order.insert(to, id);
        let shown = self.tabs.iter_mut().filter(|t| !self.expanded.contains(t));
        for (tab, new) in shown.zip(order) {
            *tab = new;
        }
    }

    /// `None` leaves the saved password alone. Changes nothing if it can't be saved.
    pub fn save(
        &mut self,
        machine: Machine,
        password: Option<&str>,
        secrets: &dyn SecretStore,
    ) -> Result<(), SecretError> {
        if let Some(p) = password {
            secrets.set_password(p, machine.id)?;
        }
        match self.machines.iter_mut().find(|m| m.id == machine.id) {
            Some(m) => *m = machine,
            None => self.machines.push(machine),
        }
        Ok(())
    }
    pub fn trust(&mut self, fingerprint: &str, id: Uuid) -> Option<Machine> {
        let m = self.machines.iter_mut().find(|m| m.id == id)?;
        m.certificate = Some(fingerprint.to_owned());
        Some(m.clone())
    }
    pub fn remove(&mut self, id: Uuid, secrets: &dyn SecretStore) -> Result<(), SecretError> {
        secrets.set_password("", id)?;
        self.machines.retain(|m| m.id != id);
        Ok(())
    }
}

/// A JSON file with the previous version beside it as a backup.
#[derive(Debug, Clone)]
pub struct MachineStore {
    directory: PathBuf,
}

impl MachineStore {
    /// The app passes `$XDG_CONFIG_HOME/voxl-client`.
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }
    const FILE: &str = "machines.json";
    const BACKUP: &str = "machines.json.backup";

    fn open(&self) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir = File::from(fs::open(&self.directory, flags, Mode::empty())?);
        if dir.metadata()?.uid() != rustix::process::geteuid().as_raw() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(dir)
    }

    fn read(dir: &File, name: &str) -> Option<Library> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(fs::openat(dir, name, flags, Mode::empty()).ok()?);
        let info = file.metadata().ok()?;
        if !info.is_file()
            || info.uid() != rustix::process::geteuid().as_raw()
            || info.mode() & 0o022 != 0
        {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(Self::LIMIT + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > Self::LIMIT {
            return None;
        }
        let library: Library = serde_json::from_slice(&bytes).ok()?;
        Self::valid(&library).then_some(library)
    }

    const LIMIT: u64 = 16 << 20;

    fn valid(library: &Library) -> bool {
        let mut ids = std::collections::HashSet::new();
        library.machines.iter().all(|m| {
            ids.insert(m.id)
                && matches!(m.url.scheme(), "http" | "https")
                && m.url.has_host()
                && m.url.username().is_empty()
                && m.url.password().is_none()
                && m.url.query().is_none()
                && m.url.fragment().is_none()
                && m.url.path() == "/"
                && (m.certificate.is_none() || m.url.scheme() == "https")
        })
    }

    /// The saved library, the backup if that can't be read, or an empty one.
    pub fn load(&self) -> Library {
        let Ok(dir) = self.open() else {
            return Library::default();
        };
        let mut library: Library = Self::read(&dir, Self::FILE)
            .or_else(|| Self::read(&dir, Self::BACKUP))
            .unwrap_or_default();
        // JSON can contain NUL, but desktop labels and D-Bus strings cannot.
        for machine in &mut library.machines {
            if machine.name.contains('\0') {
                machine.name = machine.name.replace('\0', "�");
            }
        }
        library
    }

    pub fn save(&self, library: &Library) -> io::Result<()> {
        if !Self::valid(library) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)?;
        let dir = self.open()?;
        dir.set_permissions(Permissions::from_mode(0o700))?;
        let data = serde_json::to_vec_pretty(library)?;
        if data.len() as u64 > Self::LIMIT {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        // Keep the last good backup if we're recovering from a damaged file.
        if let Some(mut old) =
            Self::read(&dir, Self::FILE).or_else(|| Self::read(&dir, Self::BACKUP))
        {
            // The secret store has only today's password for each id. Never restore
            // an earlier destination or certificate alongside it.
            let by_id: std::collections::HashMap<_, _> =
                library.machines.iter().map(|m| (m.id, m)).collect();
            for saved in &mut old.machines {
                if let Some(current) = by_id.get(&saved.id) {
                    saved.url = current.url.clone();
                    saved.certificate = current.certificate.clone();
                }
            }
            Self::replace(&dir, Self::BACKUP, &serde_json::to_vec_pretty(&old)?)?;
        }
        Self::replace(&dir, Self::FILE, &data)?;
        dir.sync_all()
    }

    fn replace(dir: &File, name: &str, data: &[u8]) -> io::Result<()> {
        let tmp = format!(".machines-{}", Uuid::new_v4());
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mut file = File::from(fs::openat(dir, &tmp, flags, Mode::RUSR | Mode::WUSR)?);
        let result = (|| {
            file.set_permissions(Permissions::from_mode(0o600))?;
            file.write_all(data)?;
            file.sync_all()?;
            fs::renameat(dir, &tmp, dir, name)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::unlinkat(dir, tmp, AtFlags::empty());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MemorySecrets;
    use std::fs;
    use tempfile::tempdir;

    impl MachineStore {
        fn file(&self) -> PathBuf {
            self.directory.join(Self::FILE)
        }

        fn backup(&self) -> PathBuf {
            self.directory.join(Self::BACKUP)
        }
    }

    fn library(selected: usize) -> (Library, [Uuid; 4]) {
        let ids = std::array::from_fn(|_| Uuid::new_v4());
        let machines = ids
            .iter()
            .map(|&id| Machine {
                id,
                name: "Pi".into(),
                url: Url::parse("https://10.0.0.2:6901").unwrap(),
                certificate: Some("AB".into()),
                os: None,
            })
            .collect();
        (
            Library {
                machines,
                tabs: ids.to_vec(),
                selected: Some(ids[selected]),
                ..Library::default()
            },
            ids,
        )
    }

    #[test]
    fn expanding_selects_the_tab_beside_it() {
        let (mut l, [a, b, c, d]) = library(1);
        l.expand(b);
        assert_eq!(l.shown(), [a, c, d]);
        assert_eq!(l.selected, Some(c));
        l.expand(d);
        assert_eq!(l.selected, Some(c));
        l.expand(c);
        assert_eq!(l.shown(), [a]);
        assert_eq!(l.selected, Some(a));
        l.expand(c);
        assert_eq!(l.expanded(), [b, d, c]);
    }

    #[test]
    fn putting_back_restores_position_and_leaves_selection() {
        let (mut l, [a, b, c, d]) = library(0);
        l.expand(b);
        l.expand(c);
        l.put_back(c);
        assert_eq!(l.shown(), [a, c, d]);
        assert_eq!(l.selected, Some(a));
        l.put_back(b);
        assert_eq!(l.shown(), [a, b, c, d]);
        assert!(l.expanded().is_empty());
        assert_eq!(l.selected, Some(a));
    }

    #[test]
    fn no_selection_until_a_tab_returns() {
        let (mut l, ids) = library(0);
        for id in ids {
            l.expand(id);
        }
        assert!(l.shown().is_empty());
        assert_eq!(l.selected, None);
        assert_eq!(l.tabs, ids);
        l.put_back(ids[2]);
        assert_eq!(l.shown(), [ids[2]]);
        assert_eq!(l.selected, Some(ids[2]));
    }

    #[test]
    fn moving_tabs_keeps_expanded_positions() {
        let (mut l, [a, b, c, d]) = library(0);
        l.expand(b);
        l.move_tab(a, 2);
        assert_eq!(l.shown(), [c, d, a]);
        l.put_back(b);
        assert_eq!(l.shown(), [c, b, d, a]);
        l.move_tab(a, 9);
        assert_eq!(l.shown(), [c, b, d, a]);
    }

    #[test]
    fn closing_an_expanded_machine_leaves_tabs_alone() {
        let (mut l, [a, b, c, d]) = library(0);
        l.expand(b);
        l.close(b);
        assert_eq!(l.tabs, [a, c, d]);
        assert!(l.expanded().is_empty());
        assert_eq!(l.selected, Some(a));
        l.put_back(b);
        assert!(!l.tabs.contains(&b));
        l.close(a);
        assert_eq!(l.selected, Some(c));
    }

    #[test]
    fn expanded_machines_are_tabs_on_relaunch() -> io::Result<()> {
        let dir = tempdir()?;
        let store = MachineStore::new(dir.path().join("client"));
        let (mut l, ids) = library(0);
        l.expand(ids[0]);
        store.save(&l)?;
        let restored = store.load();
        assert_eq!(restored.shown(), ids);
        assert!(restored.expanded().is_empty());
        assert_eq!(restored.selected, Some(ids[1]));
        Ok(())
    }

    #[test]
    fn save_preserves_the_last_readable_backup() -> io::Result<()> {
        let dir = tempdir()?;
        let store = MachineStore::new(dir.path().join("client"));
        assert_eq!(store.load(), Library::default());
        let (library, _) = library(0);
        store.save(&library)?;
        assert_eq!(store.load(), library);
        let mut newer = library.clone();
        newer.machines[0].name = "Raspberry Pi".into();
        store.save(&newer)?;
        assert_eq!(store.load(), newer);
        fs::write(store.file(), "{ cut short")?;
        assert_eq!(store.load(), library);
        store.save(&newer)?;
        fs::write(store.file(), "")?;
        assert_eq!(store.load(), library);
        Ok(())
    }

    #[test]
    fn a_damaged_name_does_not_hide_the_rest_of_the_library() -> io::Result<()> {
        let dir = tempdir()?;
        let store = MachineStore::new(dir.path().join("client"));
        let (mut library, _) = library(0);
        library.machines[0].name = "A\0B".into();
        store.save(&library)?;
        library.machines[0].name = "A�B".into();
        assert_eq!(store.load(), library);
        Ok(())
    }

    #[test]
    fn private_atomic_replacements() -> io::Result<()> {
        let dir = tempdir()?;
        let store = MachineStore::new(dir.path().join("client"));
        let (mut library, _) = library(0);
        store.save(&library)?;
        let old = File::open(store.file())?;
        fs::set_permissions(&store.directory, Permissions::from_mode(0o755))?;
        library.selected = None;
        store.save(&library)?;
        assert_ne!(old.metadata()?.ino(), fs::metadata(store.file())?.ino());
        assert_eq!(fs::metadata(&store.directory)?.mode() & 0o777, 0o700);
        for file in [store.file(), store.backup()] {
            assert_eq!(fs::metadata(file)?.mode() & 0o777, 0o600);
        }
        Ok(())
    }

    #[test]
    fn failed_replacement_cleans_up_its_temporary_file() -> io::Result<()> {
        let dir = tempdir()?;
        let store = MachineStore::new(dir.path().to_owned());
        fs::create_dir(store.file())?;
        assert!(store.save(&Library::default()).is_err());
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        assert!(store.file().is_dir());
        Ok(())
    }

    struct Locked;
    impl SecretStore for Locked {
        fn password(&self, _: Uuid) -> Result<Option<String>, SecretError> {
            panic!("unexpected password read")
        }
        fn set_password(&self, _: &str, _: Uuid) -> Result<(), SecretError> {
            Err(SecretError("Locked.".into()))
        }
    }

    #[test]
    fn trust_and_rename_leave_the_password_alone() -> Result<(), SecretError> {
        let secrets = MemorySecrets::default();
        let mut l = Library::default();
        let machine = library(0).0.machines.remove(0);
        let id = machine.id;
        l.save(machine, Some("secret"), &secrets)?;
        let mut renamed = l.trust("NEW", id).unwrap();
        assert_eq!(renamed.certificate.as_deref(), Some("NEW"));
        renamed.name = "raspberry".into();
        l.save(renamed.clone(), None, &Locked)?;
        assert_eq!(l.machines, [renamed]);
        assert!(secrets.password(id)?.as_deref() == Some("secret"));
        l.remove(id, &secrets)?;
        assert!(secrets.password(id)?.is_none());
        Ok(())
    }

    #[test]
    fn refused_password_write_or_delete_changes_nothing() {
        let (mut l, ids) = library(0);
        let before = l.clone();
        let mut moved = l.machines[0].clone();
        moved.url = Url::parse("https://10.0.0.3:6901").unwrap();
        assert!(l.save(moved, Some("other"), &Locked).is_err());
        assert!(l.remove(ids[0], &Locked).is_err());
        assert_eq!(l, before);
    }

    #[test]
    fn backup_never_pairs_a_current_password_with_an_old_address_or_pin() -> io::Result<()> {
        let dir = tempdir()?;
        let store = MachineStore::new(dir.path().join("client"));
        let (mut current, _) = library(0);
        store.save(&current)?;
        current.machines[0].url = Url::parse("https://replacement").unwrap();
        current.machines[1].certificate = Some("NEW".into());
        store.save(&current)?;
        fs::write(store.file(), "{")?;
        assert_eq!(store.load(), current);
        Ok(())
    }

    #[test]
    fn machine_store_does_not_follow_links_or_save_sign_in_links() -> io::Result<()> {
        let home = tempdir()?;
        let store = MachineStore::new(home.path().to_owned());
        let (mut current, _) = library(0);
        let other = home.path().join("other");
        fs::write(&other, serde_json::to_vec(&current)?)?;
        std::os::unix::fs::symlink(&other, store.file())?;
        assert_eq!(store.load(), Library::default());
        current.machines[0].url.set_query(Some("token=synthetic"));
        assert!(store.save(&current).is_err());
        Ok(())
    }

    #[test]
    fn redirected_store_cannot_supply_a_different_host() -> io::Result<()> {
        let home = tempdir()?;
        let real = MachineStore::new(home.path().join("real"));
        let redirected = MachineStore::new(home.path().join("redirected"));
        real.save(&library(0).0)?;
        std::os::unix::fs::symlink(&real.directory, &redirected.directory)?;
        assert_eq!(redirected.load(), Library::default());
        assert!(redirected.save(&Library::default()).is_err());
        Ok(())
    }
}
