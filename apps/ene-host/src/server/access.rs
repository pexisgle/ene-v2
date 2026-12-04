//! Private discovery and single-host exclusion.
//!
//! Directory permissions, atomic publication and lock checks belong to
//! `private-fs`; the host only supplies the paths and token.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use io_lifetimes::AsFilelike;
use private_fs::{
    Durability, FileAccess, FileCreation, OpenOptions, PrivateDir, PrivateFile, Publication,
};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};

use anyhow::Result;

pub(super) struct Access {
    _locks: Vec<PrivateFile>,
    directory: PrivateDir,
    pub(super) receipt_key: [u8; 32],
}

impl Access {
    pub(super) fn acquire(state_path: &Path, runtime_path: &Path) -> Result<Self> {
        for path in [state_path, runtime_path] {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
        }
        let state = PrivateDir::ensure(state_path)?;
        let directory = PrivateDir::ensure(runtime_path)?;
        let options = OpenOptions {
            access: FileAccess::ReadWrite,
            ..Default::default()
        };
        let mut receipt_key = [0; 32];
        let state_lock = match state.open_file_with("host.lock", options) {
            Err(private_fs::Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
                let mut lock = state.atomic_with_policy(
                    "host.lock",
                    Durability::Full,
                    Publication::CreateNew,
                )?;
                getrandom::fill(&mut receipt_key)?;
                lock.write_all(&receipt_key)?;
                lock.commit()?;
                state.open_file_with("host.lock", options)?
            }
            result => result?,
        };
        // A directory serving both roles has one lock file; a second handle to
        // it would always lose its own exclusive lock and refuse to start.
        let mut locks = vec![state_lock];
        if fs::canonicalize(state_path)? != fs::canonicalize(runtime_path)? {
            locks.push(directory.open_file_with(
                "host.lock",
                OpenOptions {
                    creation: FileCreation::OpenOrCreate,
                    ..options
                },
            )?);
        }
        for lock in &locks {
            lock.as_filelike_view::<File>()
                .try_lock()
                .map_err(|_| io::Error::other("state or runtime directory already in use"))?;
        }
        anyhow::ensure!(
            locks[0].as_filelike_view::<File>().metadata()?.len() == 32,
            "invalid credential receipt key"
        );
        locks[0].read_exact(&mut receipt_key)?;
        Ok(Self {
            _locks: locks,
            directory,
            receipt_key,
        })
    }

    pub(super) fn publish(&self, endpoint: &str) -> Result<String> {
        let mut token = [0u8; 32];
        getrandom::fill(&mut token)?;
        let target = ene_rpc::HostTarget {
            endpoint: endpoint.into(),
            token: URL_SAFE_NO_PAD.encode(token),
        };
        self.directory
            .write_atomic_durable("connection.json", &serde_json::to_vec(&target)?)?;
        Ok(target.token)
    }
}

impl Drop for Access {
    fn drop(&mut self) {
        let _discarded = self
            .directory
            .remove_file("connection.json", Durability::None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_is_private_exclusive_rotates_and_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let state = root.join("state");
        let runtime = root.join("runtime");
        let connection = runtime.join("connection.json");
        let first = Access::acquire(&state, &runtime).unwrap();
        let receipt_key = first.receipt_key;
        let first_token = first.publish("http://127.0.0.1:1234/rpc").unwrap();
        private_fs::verify(&File::open(&connection).unwrap()).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(&connection).unwrap()).unwrap();
        assert_eq!(value["token"], first_token);
        first.publish("http://127.0.0.1:4321/rpc").unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(&connection).unwrap()).unwrap();
        assert_eq!(value["endpoint"], "http://127.0.0.1:4321/rpc");
        assert!(Access::acquire(&state, &root.join("other-runtime")).is_err());
        assert!(Access::acquire(&root.join("other-state"), &runtime).is_err());
        drop(first);
        assert!(!connection.exists());
        let second = Access::acquire(&state, &runtime).unwrap();
        assert_eq!(second.receipt_key, receipt_key);
        assert_ne!(
            first_token,
            second.publish("http://127.0.0.1:1234/rpc").unwrap()
        );
        drop(second);
        fs::write(state.join("host.lock"), []).unwrap();
        assert!(Access::acquire(&state, &runtime).is_err());
    }

    #[test]
    fn one_directory_can_serve_as_both_state_and_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let shared = root.join("shared");
        let first = Access::acquire(&shared, &shared).unwrap();
        let receipt_key = first.receipt_key;
        first.publish("http://127.0.0.1:1234/rpc").unwrap();
        assert!(shared.join("connection.json").exists());
        // The same directory spelled differently is still the same lock.
        assert!(Access::acquire(&shared, &shared.join(".")).is_err());
        assert!(Access::acquire(&shared, &root.join("other-runtime")).is_err());
        assert!(Access::acquire(&root.join("other-state"), &shared).is_err());
        drop(first);
        let second = Access::acquire(&shared, &shared).unwrap();
        assert_eq!(second.receipt_key, receipt_key);
    }
}
