//! System keyring entries for the signed-in session and saved accounts.
//! Legacy publishing-key entries remain accessible for older clients.
//!
//! iOS is the one exception: a sideloaded app has no keychain entitlement
//! the `keyring` crate can use (SecItem fails with errSecMissingEntitlement),
//! so entries live in mode-600 files under the app's own data dir instead.
//! Same interface, same "only in memory and in the store" rule as the
//! keyring: the files sit in the app's private sandbox container.

use crate::{Error, Result};

const SERVICE: &str = "rustudio";
const API_KEY_USER: &str = "roblox-open-cloud-api-key";
/// Left behind by OAuth sign-in before the cookie session; removed on sight.
const OLD_OAUTH_USER: &str = "roblox-oauth-tokens";

#[cfg(not(target_os = "ios"))]
fn entry(user: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(SERVICE, user)
        .map_err(|e| Error(format!("system keyring unavailable: {e}")))
}

/// The secret stored for `user` under service `rustudio`, if any. Raw
/// bytes, so Windows (which stores a password as UTF-16) fits twice as much.
#[cfg(all(not(test), not(target_os = "ios")))]
pub(crate) fn load(user: &str) -> Result<Option<Vec<u8>>> {
    match entry(user)?.get_secret() {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(all(not(test), not(target_os = "ios")))]
pub(crate) fn save(user: &str, secret: &[u8]) -> Result<()> {
    entry(user)?.set_secret(secret)?;
    Ok(())
}

#[cfg(all(not(test), not(target_os = "ios")))]
pub(crate) fn delete(user: &str) -> Result<()> {
    match entry(user)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------- iOS files

#[cfg(all(not(test), target_os = "ios"))]
fn ios_file(user: &str) -> std::path::PathBuf {
    let name: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dirs::data_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("rustudio")
        .join("keyring")
        .join(format!("{name}.bin"))
}

#[cfg(all(not(test), target_os = "ios"))]
pub(crate) fn load(user: &str) -> Result<Option<Vec<u8>>> {
    match std::fs::read(ios_file(user)) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error(format!("session store read failed: {e}"))),
    }
}

#[cfg(all(not(test), target_os = "ios"))]
pub(crate) fn save(user: &str, secret: &[u8]) -> Result<()> {
    let path = ios_file(user);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| Error(format!("session store dir failed: {e}")))?;
    }
    std::fs::write(&path, secret).map_err(|e| Error(format!("session store write failed: {e}")))?;
    // The cookie is a full session credential: owner-only, like the
    // mode-600 import file on desktop.
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

#[cfg(all(not(test), target_os = "ios"))]
pub(crate) fn delete(user: &str) -> Result<()> {
    match std::fs::remove_file(ios_file(user)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error(format!("session store delete failed: {e}"))),
    }
}

#[cfg(test)]
thread_local! {
    /// Tests keep the entries in memory (per test thread) instead of the
    /// person's keyring.
    static MEMORY: std::cell::RefCell<std::collections::HashMap<String, Vec<u8>>> =
        Default::default();
}

#[cfg(test)]
pub(crate) fn load(user: &str) -> Result<Option<Vec<u8>>> {
    Ok(MEMORY.with(|m| m.borrow().get(user).cloned()))
}

#[cfg(test)]
pub(crate) fn save(user: &str, secret: &[u8]) -> Result<()> {
    MEMORY.with(|m| m.borrow_mut().insert(user.to_string(), secret.to_vec()));
    Ok(())
}

#[cfg(test)]
pub(crate) fn delete(user: &str) -> Result<()> {
    MEMORY.with(|m| m.borrow_mut().remove(user));
    Ok(())
}

pub struct PublishKeyStore;

#[cfg(not(target_os = "ios"))]
impl PublishKeyStore {
    fn entry(user: &str) -> Result<keyring::Entry> {
        entry(user)
    }

    pub fn save(key: &str) -> Result<()> {
        Self::entry(API_KEY_USER)?.set_password(key.trim())?;
        Ok(())
    }

    /// The saved publishing key, if any.
    pub fn load() -> Result<Option<String>> {
        match Self::entry(API_KEY_USER)?.get_password() {
            Ok(s) => Ok(Some(s).filter(|k| !k.trim().is_empty())),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn clear() -> Result<()> {
        match Self::entry(API_KEY_USER)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Deletes the OAuth tokens an older rustudio saved.
    pub fn forget_oauth_tokens() {
        if let Ok(e) = Self::entry(OLD_OAUTH_USER) {
            let _ = e.delete_credential();
        }
    }
}

#[cfg(target_os = "ios")]
impl PublishKeyStore {
    pub fn save(key: &str) -> Result<()> {
        save(API_KEY_USER, key.trim().as_bytes())
    }

    /// The saved publishing key, if any.
    pub fn load() -> Result<Option<String>> {
        match load(API_KEY_USER)? {
            Some(v) => Ok(Some(String::from_utf8_lossy(&v).into_owned())
                .filter(|k| !k.trim().is_empty())),
            None => Ok(None),
        }
    }

    pub fn clear() -> Result<()> {
        delete(API_KEY_USER)
    }

    /// Deletes the OAuth tokens an older rustudio saved.
    pub fn forget_oauth_tokens() {
        let _ = delete(OLD_OAUTH_USER);
    }
}
