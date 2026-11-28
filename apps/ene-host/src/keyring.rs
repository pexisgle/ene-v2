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
static HEADLESS_FILE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn env_truthy(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        let trimmed = value.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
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

pub(crate) fn get_secret(state_dir: &Path, account: &str) -> Result<String> {
    if env_truthy("ENE_HOST_SESSION_CREDENTIALS") {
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
    Ok(entry(account)?.get_password()?)
}

pub(crate) fn set_secret(state_dir: &Path, account: &str, secret: Option<&str>) -> Result<()> {
    if env_truthy("ENE_HOST_SESSION_CREDENTIALS") {
        let mut map = SESSION_SECRETS.lock();
        match secret {
            Some(value) => {
                map.insert(account.to_owned(), value.to_owned());
            }
            None => {
                map.remove(account);
            }
        }
        return Ok(());
    }
    if let Some(path) = headless_file(state_dir) {
        let _guard = HEADLESS_FILE_LOCK.lock();
        let mut map = match read_headless_file(&path) {
            Ok(existing) => existing,
            Err(_) if !path.exists() => HashMap::new(),
            Err(error) => return Err(error),
        };
        match secret {
            Some(value) => {
                map.insert(account.to_owned(), value.to_owned());
            }
            None => {
                map.remove(account);
            }
        }
        write_headless_file(&path, &map)?;
        return Ok(());
    }
    let entry = entry(account)?;
    if let Some(secret) = secret {
        entry.set_password(secret)?;
    } else if let Err(error) = entry.delete_credential()
        && !matches!(error, Error::NoEntry)
    {
        return Err(error.into());
    }
    Ok(())
}

fn read_headless_file(path: &Path) -> Result<HashMap<String, String>> {
    use private_fs::{FileAccess, FileCreation, OpenOptions, PrivateDir};
    let parent = path.parent().context("credential file parent missing")?;
    let name = path.file_name().context("credential file name missing")?;
    let dir = PrivateDir::open(parent)?;
    let mut file = dir.open_file_with(
        name,
        OpenOptions {
            access: FileAccess::Read,
            creation: FileCreation::Existing,
            ..Default::default()
        },
    )?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn write_headless_file(path: &Path, map: &HashMap<String, String>) -> Result<()> {
    use private_fs::PrivateDir;
    let parent = path.parent().context("credential file parent missing")?;
    let name = path.file_name().context("credential file name missing")?;
    let dir = PrivateDir::ensure(parent)?;
    let payload = serde_json::to_vec(map)?;
    dir.write_atomic_durable(name, &payload)?;
    Ok(())
}
