//! Where the host keeps secrets: the signed-in person's system keychain, one
//! private JSON file for a host without a desktop session, or this process's
//! memory. Credentials never touch the SQLite database or a settings file.
//! Every reader and writer of a secret shares the one store the host was
//! started with.

use crate::db::{Result, StoreError, other};
use keyring_core::api::CredentialStoreApi as _;
use keyring_core::{Entry, Error as KeyringError};
use parking_lot::Mutex;
use private_fs::PrivateDir;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(target_os = "macos")]
use apple_native_keyring_store::keychain::Store as PlatformStore;
#[cfg(windows)]
use windows_native_keyring_store::Store as PlatformStore;
#[cfg(target_os = "linux")]
use zbus_secret_service_keyring_store::Store as PlatformStore;

/// Where the host keeps secrets.
#[derive(Clone, Debug)]
pub enum SecretStore {
    /// The signed-in person's system keychain.
    System,
    /// One private JSON file, for a host without a desktop session.
    File(Arc<SecretFile>),
    /// This process's memory.
    Memory(Arc<Mutex<HashMap<String, String>>>),
}

/// The private file the host keeps its secrets in, and the lock that
/// serializes its rewrite.
#[derive(Debug)]
pub struct SecretFile {
    path: PathBuf,
    lock: Mutex<()>,
}

impl SecretStore {
    /// The store in the private file at `path`, which is made when it first
    /// holds something.
    pub fn file(path: PathBuf) -> Self {
        Self::File(Arc::new(SecretFile {
            path,
            lock: Mutex::new(()),
        }))
    }

    /// This process's memory as a secret store.
    pub fn memory() -> Self {
        Self::Memory(Arc::default())
    }

    /// Reads the secret kept under `account`.
    pub async fn get(&self, account: &str) -> Result<String> {
        let account = account.to_owned();
        self.run(move |store| match store {
            Self::System => entry(&account)
                .and_then(|entry| entry.get_password())
                .map_err(native)
                .map_err(StoreError::Other),
            Self::File(file) => file
                .read()?
                .remove(&account)
                .ok_or_else(|| StoreError::NotFound(account.clone())),
            Self::Memory(secrets) => secrets
                .lock()
                .get(&account)
                .cloned()
                .ok_or_else(|| StoreError::NotFound(account.clone())),
        })
        .await
    }

    /// Keeps `secret` under `account`, or forgets the account when it is
    /// `None`.
    pub async fn set(&self, account: &str, secret: Option<&str>) -> Result<()> {
        let account = account.to_owned();
        let secret = secret.map(str::to_owned);
        self.run(move |store| match store {
            Self::System => set_system(&account, secret.as_deref()),
            Self::File(file) => file.write(account, secret),
            Self::Memory(secrets) => {
                put(&mut secrets.lock(), account, secret);
                Ok(())
            }
        })
        .await
    }

    /// Forgets the secret kept under `account`; forgetting one that is not
    /// there is not an error.
    pub async fn delete(&self, account: &str) -> Result<()> {
        self.set(account, None).await
    }

    /// Runs `job` off the async threads, since a keychain may wait for the
    /// person.
    async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || job(&store))
            .await
            .map_err(|error| other(anyhow::Error::new(error)))?
    }
}

impl SecretFile {
    /// The directory that holds the file, and the file's name in it.
    fn place(&self) -> Result<(&Path, &OsStr)> {
        self.path
            .parent()
            .zip(self.path.file_name())
            .ok_or_else(|| other(anyhow::anyhow!("no credential file name")))
    }

    /// Every secret in the file; a file that does not exist yet holds none.
    fn read(&self) -> Result<HashMap<String, String>> {
        if !self.path.exists() {
            return Ok(HashMap::new());
        }
        let (parent, name) = self.place()?;
        let file = PrivateDir::open(parent)
            .map_err(other)?
            .open_file(name)
            .map_err(other)?;
        serde_json::from_reader(std::io::BufReader::new(file)).map_err(other)
    }

    /// Rewrites the file with `account` holding `secret`, one rewrite at a
    /// time.
    fn write(&self, account: String, secret: Option<String>) -> Result<()> {
        let _one_at_a_time = self.lock.lock();
        let mut secrets = self.read()?;
        put(&mut secrets, account, secret);
        let (parent, name) = self.place()?;
        let bytes = serde_json::to_vec(&secrets).map_err(other)?;
        PrivateDir::ensure(parent)
            .map_err(other)?
            .write_atomic_durable(name, &bytes)
            .map_err(other)?;
        Ok(())
    }
}

fn entry(account: &str) -> std::result::Result<Entry, KeyringError> {
    // The entry retains the native connection. Dropping it may also block.
    PlatformStore::new()?.build("ene-host", account, None)
}

/// Reports a missing or locked system keychain as such, so the owner learns
/// why a key could not be saved instead of seeing a generic failure.
fn native(error: KeyringError) -> anyhow::Error {
    match error {
        KeyringError::NoStorageAccess(_)
        | KeyringError::PlatformFailure(_)
        | KeyringError::NoDefaultStore => {
            anyhow::Error::new(error).context("the system keychain is unavailable")
        }
        other => other.into(),
    }
}

/// Writes one account of the system keychain.
fn set_system(account: &str, secret: Option<&str>) -> Result<()> {
    let entry = entry(account).map_err(native).map_err(StoreError::Other)?;
    if let Some(secret) = secret {
        entry
            .set_password(secret)
            .map_err(native)
            .map_err(StoreError::Other)?;
    } else if let Err(error) = entry.delete_credential()
        && !matches!(error, KeyringError::NoEntry)
    {
        return Err(StoreError::Other(native(error)));
    }
    Ok(())
}

/// Keeps `secret` under `account`, or forgets the account when it is `None`.
fn put(secrets: &mut HashMap<String, String>, account: String, secret: Option<String>) {
    match secret {
        Some(secret) => secrets.insert(account, secret),
        None => secrets.remove(&account),
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whichever store it is, a secret stays until it is forgotten, and
    /// forgetting one that is not there is no error.
    #[tokio::test]
    async fn a_secret_stays_until_it_is_forgotten() -> Result<()> {
        let state = tempfile::tempdir().map_err(other)?;
        // The host makes the folder of the file, which is private to the person.
        let path = state.path().join("private").join("credentials.json");
        for store in [SecretStore::memory(), SecretStore::file(path)] {
            store.delete("key").await?;
            assert!(matches!(
                store.get("key").await,
                Err(StoreError::NotFound(_))
            ));
            store.set("key", Some("secret")).await?;
            assert_eq!(store.get("key").await?, "secret");
            store.set("key", Some("second")).await?;
            assert_eq!(store.get("key").await?, "second");
            store.delete("key").await?;
            assert!(matches!(
                store.get("key").await,
                Err(StoreError::NotFound(_))
            ));
            store.delete("key").await?;
        }
        Ok(())
    }

    /// A file store keeps its secrets across reopens of the same file.
    #[tokio::test]
    async fn a_file_store_outlives_its_store() -> Result<()> {
        let state = tempfile::tempdir().map_err(other)?;
        let path = state.path().join("private").join("credentials.json");
        SecretStore::file(path.clone())
            .set("key", Some("secret"))
            .await?;
        assert_eq!(SecretStore::file(path).get("key").await?, "secret");
        Ok(())
    }
}
