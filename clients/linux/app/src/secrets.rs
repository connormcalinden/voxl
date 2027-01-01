//! Passwords in the desktop's Secret Service (KWallet, GNOME Keyring).

use oo7::dbus::{Collection, Error, Service, ServiceError};
use parking_lot::Mutex;
use std::sync::Arc;
use uuid::Uuid;
use voxl_client_core::secrets::{MemorySecrets, SecretError, SecretStore};

pub fn open() -> Arc<dyn SecretStore> {
    if std::env::var("VOXL_TEST_SECRETS").as_deref() == Ok("memory") {
        return Arc::new(MemorySecrets::default());
    }
    Arc::new(Wallet(Mutex::new(())))
}

// Restoring several tabs should only ask once to unlock the wallet.
struct Wallet(Mutex<()>);

impl Wallet {
    // Called on a GIO worker. Connect afresh so Retry works after the service restarts.
    fn run<T>(
        &self,
        action: &str,
        operation: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, SecretError> {
        let _guard = self.0.lock();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(Error::IO)
            .and_then(|runtime| runtime.block_on(operation))
            .map_err(|error| problem(action, error))
    }

    async fn collection() -> Result<Collection, Error> {
        let wallet = Service::new().await?.default_collection().await?;
        // A locked collection can report no matches, which would mean "no password".
        if wallet.is_locked().await? {
            wallet.unlock(None).await?;
            if wallet.is_locked().await? {
                return Err(Error::Service(ServiceError::IsLocked(String::new())));
            }
        }
        Ok(wallet)
    }
}

fn problem(action: &str, error: Error) -> SecretError {
    let reason = match error {
        Error::Dismissed => "The request was cancelled.",
        Error::Service(ServiceError::IsLocked(_)) => "The wallet is locked.",
        Error::ZBus(_) | Error::Service(ServiceError::ZBus(_)) => {
            "Check that a Secret Service such as KWallet or GNOME Keyring is running and allows access."
        }
        Error::Deleted | Error::NotFound(_) | Error::Service(ServiceError::NoSuchObject(_)) => {
            "The wallet or item is no longer available."
        }
        _ => "Unlock the wallet and try again.",
    };
    SecretError(format!(
        "The desktop wallet didn’t {action} the password. {reason}"
    ))
}

fn attributes(id: &str) -> [(&str, &str); 2] {
    [("application", crate::APP_ID), ("machine", id)]
}

impl SecretStore for Wallet {
    fn password(&self, id: Uuid) -> Result<Option<String>, SecretError> {
        let secret = self.run("read", async {
            let wallet = Self::collection().await?;
            let items = wallet.search_items(&attributes(&id.to_string())).await?;
            match items.first() {
                Some(item) => item.secret().await.map(Some),
                None => Ok(None),
            }
        })?;
        secret
            .map(|value| {
                std::str::from_utf8(value.as_bytes())
                    .ok()
                    .filter(|password| !password.chars().any(char::is_control))
                    .map(str::to_owned)
                    .ok_or_else(|| SecretError("The saved password isn’t valid text.".into()))
            })
            .transpose()
    }

    fn set_password(&self, password: &str, id: Uuid) -> Result<(), SecretError> {
        // Don't overwrite a working secret with text we cannot send or read back.
        if password.chars().any(char::is_control) {
            return Err(SecretError(
                "Couldn’t save the password. Remove control characters and try again.".into(),
            ));
        }
        let delete = password.is_empty();
        self.run(if delete { "delete" } else { "save" }, async {
            let wallet = Self::collection().await?;
            let id = id.to_string();
            let attrs = attributes(&id);
            if delete {
                for item in wallet.search_items(&attrs).await? {
                    item.delete(None).await?;
                }
            } else {
                wallet
                    .create_item(&format!("voxl — {id}"), &attrs, password, true, None)
                    .await?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wallet_errors_name_the_operation() {
        let read = problem("read", Error::Dismissed);
        assert!(read.0.contains("read") && read.0.contains("cancelled"));
        let delete = problem(
            "delete",
            Error::Service(ServiceError::IsLocked(String::new())),
        );
        assert!(delete.0.contains("delete") && delete.0.contains("locked"));
    }

    #[test]
    #[ignore = "only on a private test-desktop.sh bus with a disposable wallet"]
    fn private_wallet() -> Result<(), SecretError> {
        let root = std::env::var("VOXL_TEST_ROOT").expect("private desktop");
        assert!(!root.is_empty());
        assert_eq!(std::env::var("HOME").as_deref(), Ok(root.as_str()));
        assert!(
            std::env::var("DBUS_SESSION_BUS_ADDRESS")
                .is_ok_and(|a| a.starts_with(&format!("unix:path={root}/run/")))
        );
        let wallet = open();
        let id = Uuid::new_v4();
        if std::env::var_os("VOXL_TEST_NO_SERVICE").is_some() {
            assert!(wallet.password(id).is_err());
            assert!(wallet.set_password("test", id).is_err());
            assert!(wallet.set_password("", id).is_err());
            return Ok(());
        }
        assert!(wallet.password(id)?.is_none());
        for password in ["first", "sëcond"] {
            wallet.set_password(password, id)?;
            assert!(wallet.password(id)?.as_deref() == Some(password));
            assert!(wallet.password(Uuid::new_v4())?.is_none());
        }
        assert!(wallet.set_password("invalid\ttext", id).is_err());
        assert!(wallet.password(id)?.as_deref() == Some("sëcond"));
        wallet.set_password("", id)?;
        assert!(wallet.password(id)?.is_none());
        wallet.set_password("", id)
    }
}
