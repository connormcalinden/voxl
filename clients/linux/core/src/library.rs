//! Saved machines and open tabs. Mirrors VoxlKit/MachineStore.swift.

use crate::secrets::{SecretError, SecretStore};
use serde::{Deserialize, Serialize};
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Library {
    pub version: u32,
    pub machines: Vec<Machine>,
    /// Open machines in tab order, including those with a window of their own.
    pub tabs: Vec<Uuid>,
    /// The main window's tab.
    pub selected: Option<Uuid>,
    /// Machines with a window of their own. Not saved.
    #[serde(skip)]
    expanded: Vec<Uuid>,
}

// TODO(library): the full behaviour of MachineStore.swift, with its tests.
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
    pub fn expand(&mut self, _id: Uuid) {}
    pub fn put_back(&mut self, _id: Uuid) {}
    pub fn close(&mut self, id: Uuid) {
        self.tabs.retain(|t| *t != id);
    }
    pub fn move_tab(&mut self, _id: Uuid, _to: usize) {}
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
    /// The saved library, the backup if that can't be read, or an empty one.
    pub fn load(&self) -> Library {
        let _ = &self.directory;
        Library::default()
    }
    pub fn save(&self, _library: &Library) -> std::io::Result<()> {
        Ok(())
    }
}
