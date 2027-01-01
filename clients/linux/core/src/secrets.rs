//! Mirrors the protocol in VoxlKit/Secrets.swift. The app implements it on the Secret Service.

use parking_lot::Mutex;
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SecretError(pub String);

/// May block while the user is asked to unlock it: never call it on the main thread.
pub trait SecretStore: Send + Sync {
    fn password(&self, id: Uuid) -> Result<Option<String>, SecretError>;
    /// An empty password deletes the saved one.
    fn set_password(&self, password: &str, id: Uuid) -> Result<(), SecretError>;
}

/// For tests, and for desktops without a secret service if the user agrees.
#[derive(Default)]
pub struct MemorySecrets(Mutex<HashMap<Uuid, String>>);

impl SecretStore for MemorySecrets {
    fn password(&self, id: Uuid) -> Result<Option<String>, SecretError> {
        Ok(self.0.lock().get(&id).cloned())
    }
    fn set_password(&self, password: &str, id: Uuid) -> Result<(), SecretError> {
        if password.is_empty() {
            self.0.lock().remove(&id);
        } else {
            self.0.lock().insert(id, password.to_owned());
        }
        Ok(())
    }
}
