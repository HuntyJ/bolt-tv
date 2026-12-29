//! Keeps the receiver's password in the system's password store, which
//! encrypts it. It is never written anywhere else.
//!
//! These functions may wait for the user to unlock the store.

/// Whose password it is: one login on one receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub address: String,
    pub user: String,
}

pub type Result<T> = std::result::Result<T, String>;

#[cfg(any(
    target_os = "android",
    target_os = "linux",
    target_os = "macos",
    windows
))]
mod store {
    use super::{Account, Result};
    use keyring_core::{CredentialStore, Entry, Error};
    use std::sync::Arc;

    /// Windows Credential Manager.
    #[cfg(windows)]
    use windows_native_keyring_store::Store;

    /// The login keychain.
    #[cfg(target_os = "macos")]
    use apple_native_keyring_store::keychain::Store;

    /// GNOME Keyring, KWallet, or whatever else offers the Secret Service.
    #[cfg(target_os = "linux")]
    use zbus_secret_service_keyring_store::Store;

    /// The Android Keystore holds the key, and the app's own storage what it
    /// encrypted.
    #[cfg(target_os = "android")]
    use android_native_keyring_store::Store;

    fn entry(account: &Account) -> Result<Entry> {
        let store: Arc<CredentialStore> = Store::new().map_err(|e| e.to_string())?;
        let name = format!("{}@{}", account.user, account.address);
        Entry::new_in_store(&store, "bolt-tv", &name).map_err(|e| e.to_string())
    }

    pub fn load(account: &Account) -> Result<String> {
        entry(account)?.get_password().map_err(|e| e.to_string())
    }

    pub fn save(account: &Account, password: &str) -> Result<()> {
        entry(account)?
            .set_password(password)
            .map_err(|e| e.to_string())
    }

    pub fn forget(account: &Account) -> Result<()> {
        match entry(account)?.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(not(any(
    target_os = "android",
    target_os = "linux",
    target_os = "macos",
    windows
)))]
mod store {
    use super::{Account, Result};

    fn unsupported<T>() -> Result<T> {
        Err("Bolt TV cannot use this system's password store yet".to_owned())
    }

    pub fn load(_: &Account) -> Result<String> {
        unsupported()
    }

    pub fn save(_: &Account, _: &str) -> Result<()> {
        unsupported()
    }

    pub fn forget(_: &Account) -> Result<()> {
        unsupported()
    }
}

pub use store::{forget, load, save};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "uses the password store of whoever runs it"]
    fn keeps_and_forgets_a_password() {
        let account = Account {
            address: "test.invalid".into(),
            user: format!("test-{}", std::process::id()),
        };
        assert!(load(&account).is_err());
        save(&account, "sécret 1").unwrap();
        save(&account, "sécret 2").unwrap();
        assert_eq!(load(&account).unwrap(), "sécret 2");
        forget(&account).unwrap();
        assert!(load(&account).is_err());
        forget(&account).unwrap();
    }
}
