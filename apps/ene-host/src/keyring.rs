//! Platform keychain access plus explicit headless / session credential stores.

use anyhow::{Context, Result};
#[cfg(target_os = "macos")]
use apple_native_keyring_store::keychain::Store as PlatformStore;
use keyring_core::api::CredentialStoreApi as _;
use keyring_core::{Entry, Error};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::LazyLock,
};
#[cfg(windows)]
use windows_native_keyring_store::Store as PlatformStore;
#[cfg(target_os = "linux")]
use zbus_secret_service_keyring_store::Store as PlatformStore;

static SESSION_SECRETS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Whether a test asked for this process's in-memory store instead of the
/// owner's keychain.
#[cfg(test)]
static SESSION_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static HEADLESS_FILE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn env_truthy(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        let trimmed = value.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

/// Keeps this process's credentials in memory, so a test never reads or writes
/// the owner's system keychain.
#[cfg(test)]
pub(crate) fn use_session_store() {
    SESSION_ONLY.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether credentials of this process live in its memory: headless runs and
/// tests ask for that.
fn session_store() -> bool {
    #[cfg(test)]
    if SESSION_ONLY.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    env_truthy("ENE_HOST_SESSION_CREDENTIALS")
}

fn headless_file(state_dir: &Path) -> Option<PathBuf> {
    if let Ok(path) = std::env::var("ENE_HOST_CREDENTIAL_FILE")
        && !path.trim().is_empty()
    {
        return Some(PathBuf::from(path));
    }
    if env_truthy("ENE_HOST_HEADLESS_CREDENTIALS") {
        return Some(state_dir.join("credentials.json"));
    }
    None
}

pub(crate) fn entry(account: &str) -> Result<Entry, Error> {
    // The entry retains the native connection. Dropping it may also block.
    PlatformStore::new()?.build("ene-host", account, None)
}

/// Reports a missing or locked system keychain as such, so the owner learns
/// why a key could not be saved instead of seeing a generic failure. The
/// client matches this exact message.
fn native(error: Error) -> anyhow::Error {
    match error {
        Error::NoStorageAccess(_) | Error::PlatformFailure(_) | Error::NoDefaultStore => {
            crate::error::ApiError(
                connectrpc::ErrorCode::FailedPrecondition,
                "system keychain unavailable",
            )
            .into()
        }
        other => other.into(),
    }
}

/// Stores `secret` under `account`, or forgets the account when it is `None`.
fn put(map: &mut HashMap<String, String>, account: &str, secret: Option<&str>) {
    match secret {
        Some(value) => {
            map.insert(account.to_owned(), value.to_owned());
        }
        None => {
            map.remove(account);
        }
    }
}

pub(crate) fn get_secret(state_dir: &Path, account: &str) -> Result<String> {
    if session_store() {
        return SESSION_SECRETS
            .lock()
            .get(account)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("session credential not found"));
    }
    if let Some(path) = headless_file(state_dir) {
        let _guard = HEADLESS_FILE_LOCK.lock();
        let map = read_headless_file(&path)?;
        return map
            .get(account)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("headless credential not found"));
    }
    entry(account)
        .and_then(|entry| entry.get_password())
        .map_err(native)
}

pub(crate) fn set_secret(state_dir: &Path, account: &str, secret: Option<&str>) -> Result<()> {
    if session_store() {
        put(&mut SESSION_SECRETS.lock(), account, secret);
        return Ok(());
    }
    if let Some(path) = headless_file(state_dir) {
        let _guard = HEADLESS_FILE_LOCK.lock();
        let mut map = match read_headless_file(&path) {
            Ok(existing) => existing,
            Err(_) if !path.exists() => HashMap::new(),
            Err(error) => return Err(error),
        };
        put(&mut map, account, secret);
        write_headless_file(&path, &map)?;
        return Ok(());
    }
    let entry = entry(account).map_err(native)?;
    if let Some(secret) = secret {
        entry.set_password(secret).map_err(native)?;
    } else if let Err(error) = entry.delete_credential()
        && !matches!(error, Error::NoEntry)
    {
        return Err(native(error));
    }
    Ok(())
}

/// The directory holding the credential file; a bare file name such as
/// `credentials.json` lives in the working directory.
fn credential_parent(path: &Path) -> Result<&Path> {
    let parent = path.parent().context("credential file parent missing")?;
    Ok(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })
}

fn read_headless_file(path: &Path) -> Result<HashMap<String, String>> {
    use private_fs::PrivateDir;
    let parent = credential_parent(path)?;
    let name = path.file_name().context("credential file name missing")?;
    let dir = PrivateDir::open(parent)?;
    Ok(serde_json::from_reader(std::io::BufReader::new(
        dir.open_file(name)?,
    ))?)
}

fn write_headless_file(path: &Path, map: &HashMap<String, String>) -> Result<()> {
    use private_fs::PrivateDir;
    let parent = credential_parent(path)?;
    let name = path.file_name().context("credential file name missing")?;
    let dir = PrivateDir::ensure(parent)?;
    let payload = serde_json::to_vec(map)?;
    dir.write_atomic_durable(name, &payload)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_credential_file_name_lives_in_the_working_directory() {
        assert_eq!(
            credential_parent(Path::new("credentials.json")).ok(),
            Some(Path::new("."))
        );
        assert_eq!(
            credential_parent(Path::new("dir/credentials.json")).ok(),
            Some(Path::new("dir"))
        );
    }
}
