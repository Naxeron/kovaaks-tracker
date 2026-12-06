//! Native operating-system credential storage (`KovaaKsTracker` service).
//!
//! Never writes secrets to disk and never includes secret values or raw backend
//! exception strings in user-facing error messages.

use crate::constants::KEYRING_SERVICE;

pub const UNAVAILABLE_MESSAGE: &str = "Secure password storage is unavailable or locked. Unlock your system credential store and try again, or use this session only.";
pub const READ_MESSAGE: &str =
    "Could not access the saved password. Unlock your system credential store and try again.";
pub const SAVE_MESSAGE: &str =
    "Could not securely save the password. Unlock your system credential store and try again.";
pub const DELETE_MESSAGE: &str =
    "Could not remove the saved password. Unlock your system credential store and try again.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialStorage {
    Empty,
    Saved,
    Session,
    Unavailable,
}

impl CredentialStorage {
    pub fn default_message(self) -> &'static str {
        match self {
            Self::Saved => "Password saved securely on this device.",
            Self::Session => {
                "Password is available for this session only. Enter it again after restarting."
            }
            Self::Unavailable => {
                "Secure password storage is unavailable. You can still sign in for this session."
            }
            Self::Empty => "No password saved.",
        }
    }

    pub fn should_show_notice(self, warning: bool) -> bool {
        warning || matches!(self, Self::Session | Self::Unavailable)
    }
}

#[derive(Debug, Clone)]
pub struct CredentialError {
    pub message: &'static str,
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for CredentialError {}

pub trait CredentialStore: Send + Sync {
    fn get_password(&self, username: &str) -> Result<Option<String>, CredentialError>;
    fn set_password(&self, username: &str, password: &str) -> Result<(), CredentialError>;
    fn delete_password(&self, username: &str) -> Result<(), CredentialError>;
}

/// Native OS keychain / Secret Service / Windows Credential Manager store.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeCredentialStore;

impl CredentialStore for NativeCredentialStore {
    fn get_password(&self, username: &str) -> Result<Option<String>, CredentialError> {
        if username.is_empty() {
            return Ok(None);
        }
        let entry = keyring::Entry::new(KEYRING_SERVICE, username)
            .map_err(|_| CredentialError { message: UNAVAILABLE_MESSAGE })?;
        match entry.get_password() {
            Ok(pw) => Ok(Some(pw)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_)) => {
                Err(CredentialError { message: READ_MESSAGE })
            }
            Err(_) => Err(CredentialError { message: READ_MESSAGE }),
        }
    }

    fn set_password(&self, username: &str, password: &str) -> Result<(), CredentialError> {
        if username.is_empty() || password.is_empty() {
            return Err(CredentialError {
                message: "A username and password are required to save credentials.",
            });
        }
        let entry = keyring::Entry::new(KEYRING_SERVICE, username)
            .map_err(|_| CredentialError { message: UNAVAILABLE_MESSAGE })?;
        entry
            .set_password(password)
            .map_err(|_| CredentialError { message: SAVE_MESSAGE })?;
        // Verify read-back before allowing callers to discard any legacy copy.
        match entry.get_password() {
            Ok(stored) if stored == password => Ok(()),
            _ => Err(CredentialError { message: SAVE_MESSAGE }),
        }
    }

    fn delete_password(&self, username: &str) -> Result<(), CredentialError> {
        if username.is_empty() {
            return Ok(());
        }
        let entry = keyring::Entry::new(KEYRING_SERVICE, username)
            .map_err(|_| CredentialError { message: UNAVAILABLE_MESSAGE })?;
        match entry.get_password() {
            Err(keyring::Error::NoEntry) => return Ok(()),
            Err(_) => return Err(CredentialError { message: DELETE_MESSAGE }),
            Ok(_) => {}
        }
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(_) => {
                if matches!(entry.get_password(), Err(keyring::Error::NoEntry)) {
                    return Ok(());
                }
                return Err(CredentialError { message: DELETE_MESSAGE });
            }
        }
        match entry.get_password() {
            Err(keyring::Error::NoEntry) => Ok(()),
            _ => Err(CredentialError { message: DELETE_MESSAGE }),
        }
    }
}
