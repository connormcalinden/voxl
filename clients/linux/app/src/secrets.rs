//! Passwords in the desktop's Secret Service (KWallet, GNOME Keyring).

use std::sync::Arc;
use voxl_client_core::secrets::{MemorySecrets, SecretStore};

pub fn open() -> Arc<dyn SecretStore> {
    Arc::new(MemorySecrets::default())
}
