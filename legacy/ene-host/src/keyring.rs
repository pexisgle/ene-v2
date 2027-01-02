//! Where the host keeps secrets: the signed-in person's system keychain, one
//! private JSON file for a host without a desktop session, or this process's
//! memory. Every reader and writer of a secret shares the one store the host was
//! started with.

use crate::error::{Reason, reject};
use anyhow::{Context, Result};
#[cfg(target_os = "macos")]
use apple_native_keyring_store::keychain::Store as PlatformStore;
use keyring_core::api::CredentialStoreApi as _;
use keyring_core::{Entry, Error};
use parking_lot::Mutex;
use private_fs::PrivateDir;
use std::{
    collections::HashMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Arc,
};
#[cfg(windows)]
use windows_native_keyring_store::Store as PlatformStore;
#[cfg(target_os = "linux")]
use zbus_secret_service_keyring_store::Store as PlatformStore;

/// Where the host keeps secrets.
#[derive(Clone)]
pub(crate) enum Keychain {
    /// The signed-in person's system keychain.
    System,
    /// One private JSON file, for a host without a desktop session.
    File(Arc<SecretFile>),
    /// This process's memory.
    Memory(Arc<Mutex<HashMap<String, String>>>),
}

/// The private file the host keeps its secrets in, and the lock that serializes
/// its rewrite.
pub(crate) struct SecretFile {
    path: PathBuf,
    lock: Mutex<()>,
}

impl Keychain {
    /// The store in the private file at `path`, which is made when it first holds
    /// something.
    pub(crate) fn file(path: PathBuf) -> Self {
        Self::File(Arc::new(SecretFile {
            path,
            lock: Mutex::new(()),
        }))
    }

    /// Reads the secret kept under `account`.
    pub(crate) async fn get(&self, account: String) -> Result<String> {
        self.run(move |keychain| match keychain {
            Self::System => entry(&account)
                .and_then(|entry| entry.get_password())
                .map_err(native),
            Self::File(file) => file.read()?.remove(&account).context("secret not found"),
            Self::Memory(secrets) => {
                let secrets = secrets.lock();
                secrets.get(&account).cloned().context("secret not found")
            }
        })
        .await
    }

    /// Keeps `secret` under `account`, or forgets the account when it is `None`.
    pub(crate) async fn set(&self, account: String, secret: Option<String>) -> Result<()> {
        self.run(move |keychain| match keychain {
            Self::System => set_system(&account, secret.as_deref()),
            Self::File(file) => file.write(account, secret),
            Self::Memory(secrets) => {
                put(&mut secrets.lock(), account, secret);
                Ok(())
            }
        })
        .await
    }

    /// Runs `job` off the async threads, since a keychain may wait for the person.
    async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let keychain = self.clone();
        tokio::task::spawn_blocking(move || job(&keychain)).await?
    }
}

impl SecretFile {
    /// The directory that holds the file, and the file's name in it.
    fn place(&self) -> Result<(&Path, &OsStr)> {
        let place = self.path.parent().zip(self.path.file_name());
        place.context("no credential file name")
    }

    fn read(&self) -> Result<HashMap<String, String>> {
        let (parent, name) = self.place()?;
        let file = PrivateDir::open(parent)?.open_file(name)?;
        Ok(serde_json::from_reader(std::io::BufReader::new(file))?)
    }

    /// Rewrites the file with `account` holding `secret`, one rewrite at a time.
    fn write(&self, account: String, secret: Option<String>) -> Result<()> {
        let _one_at_a_time = self.lock.lock();
        let mut secrets = if self.path.exists() {
            self.read()?
        } else {
            HashMap::new()
        };
        put(&mut secrets, account, secret);
        let (parent, name) = self.place()?;
        PrivateDir::ensure(parent)?.write_atomic_durable(name, &serde_json::to_vec(&secrets)?)?;
        Ok(())
    }
}

fn entry(account: &str) -> Result<Entry, Error> {
    // The entry retains the native connection. Dropping it may also block.
    PlatformStore::new()?.build("ene-host", account, None)
}

/// Reports a missing or locked system keychain as such, so the owner learns
/// why a key could not be saved instead of seeing a generic failure.
fn native(error: Error) -> anyhow::Error {
    match error {
        Error::NoStorageAccess(_) | Error::PlatformFailure(_) | Error::NoDefaultStore => {
            reject(Reason::KeychainUnavailable)
        }
        other => other.into(),
    }
}

/// Writes one account of the system keychain.
fn set_system(account: &str, secret: Option<&str>) -> Result<()> {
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

    /// Whichever store it is, a secret stays until it is forgotten, and forgetting
    /// one that is not there is no error.
    #[tokio::test]
    async fn a_secret_stays_until_it_is_forgotten() -> Result<()> {
        let state = tempfile::tempdir()?;
        // The host makes the folder of the file, which is private to the person.
        let path = state.path().join("private/credentials.json");
        for keychain in [Keychain::Memory(Arc::default()), Keychain::file(path)] {
            keychain.set("key".into(), None).await?;
            assert!(keychain.get("key".into()).await.is_err());
            keychain.set("key".into(), Some("secret".into())).await?;
            assert_eq!(keychain.get("key".into()).await?, "secret");
            keychain.set("key".into(), None).await?;
            assert!(keychain.get("key".into()).await.is_err());
        }
        Ok(())
    }

    /// The system keychain keeps its native connection across the runtimes of two
    /// hosts.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an unlocked, isolated Linux Secret Service"]
    fn the_system_keychain_outlives_a_host() -> Result<()> {
        let account = crate::actor::id();
        let run = |job: std::pin::Pin<Box<dyn Future<Output = Result<()>>>>| {
            tokio::runtime::Runtime::new()?.block_on(job)
        };
        let first = account.clone();
        run(Box::pin(async move {
            Keychain::System.set(first, Some("secret".into())).await
        }))?;
        run(Box::pin(async move {
            assert_eq!(Keychain::System.get(account.clone()).await?, "secret");
            Keychain::System.set(account, None).await
        }))
    }
}
