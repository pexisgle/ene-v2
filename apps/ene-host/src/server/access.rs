//! Private discovery and single-host exclusion.
//!
//! Directory permissions, atomic publication and lock checks belong to
//! `private-fs`; the host only supplies the paths and token.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use io_lifetimes::AsFilelike;
use private_fs::{Durability, FileAccess, FileCreation, OpenOptions, PrivateDir, PrivateFile};
use std::{
    fs::{self, File},
    io,
    path::Path,
};

use anyhow::{Context, Result};

pub(super) struct Access {
    _locks: Vec<PrivateFile>,
    directory: PrivateDir,
}

impl Access {
    pub(super) fn acquire(state_path: &Path, runtime_path: &Path) -> Result<Self> {
        for path in [state_path, runtime_path] {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
        }
        let state = private_dir(state_path)?;
        let directory = private_dir(runtime_path)?;
        let options = OpenOptions {
            access: FileAccess::ReadWrite,
            creation: FileCreation::OpenOrCreate,
            ..Default::default()
        };
        // A directory serving both roles has one lock file; a second handle to
        // it would always lose its own exclusive lock and refuse to start.
        let mut locks = vec![state.open_file_with("host.lock", options)?];
        if fs::canonicalize(state_path)? != fs::canonicalize(runtime_path)? {
            locks.push(directory.open_file_with("host.lock", options)?);
        }
        for lock in &locks {
            lock.as_filelike_view::<File>()
                .try_lock()
                .map_err(|_| io::Error::other("state or runtime directory already in use"))?;
        }
        Ok(Self {
            _locks: locks,
            directory,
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

/// Opens `path` as a folder only this user can read, creating it if absent.
///
/// A folder made beforehand, as by `mkdir`, carries ordinary permissions and is
/// refused rather than repaired. An empty one holds nothing to lose, so it is
/// made again with private ones.
fn private_dir(path: &Path) -> Result<PrivateDir> {
    match PrivateDir::ensure(path) {
        Ok(directory) => Ok(directory),
        Err(_) if fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none()) => {
            // Remaking the empty folder is how a folder made beforehand is
            // accepted, so a failure here is still the same refusal.
            fs::remove_dir(path).with_context(|| refused(path))?;
            Ok(PrivateDir::ensure(path).with_context(|| refused(path))?)
        }
        Err(error) => Err(anyhow::Error::from(error).context(refused(path))),
    }
}

/// Why a folder is refused, in the words a person can act on.
fn refused(path: &Path) -> String {
    format!(
        "{} must be readable only by this user; choose a new path or an empty folder",
        path.display()
    )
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
        assert_ne!(
            first_token,
            second.publish("http://127.0.0.1:1234/rpc").unwrap()
        );
    }

    #[test]
    fn an_empty_folder_made_beforehand_is_made_private_and_a_full_one_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (state, runtime, full) = (root.join("state"), root.join("runtime"), root.join("full"));
        for directory in [&state, &runtime, &full] {
            fs::create_dir(directory).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        fs::write(full.join("kept"), b"data").unwrap();
        let access = Access::acquire(&state, &runtime).unwrap();
        access.publish("http://127.0.0.1:1234/rpc").unwrap();
        private_fs::verify(&File::open(runtime.join("connection.json")).unwrap()).unwrap();
        drop(access);
        #[cfg(unix)]
        assert!(Access::acquire(&full, &runtime).is_err());
        assert!(full.join("kept").exists());
    }

    #[test]
    fn one_directory_can_serve_as_both_state_and_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let shared = root.join("shared");
        let first = Access::acquire(&shared, &shared).unwrap();
        first.publish("http://127.0.0.1:1234/rpc").unwrap();
        assert!(shared.join("connection.json").exists());
        // The same directory spelled differently is still the same lock.
        assert!(Access::acquire(&shared, &shared.join(".")).is_err());
        assert!(Access::acquire(&shared, &root.join("other-runtime")).is_err());
        assert!(Access::acquire(&root.join("other-state"), &shared).is_err());
        drop(first);
        assert!(Access::acquire(&shared, &shared).is_ok());
    }

    /// A refusal names the folder and what to do about it.
    #[test]
    fn a_refusal_names_the_folder_and_what_to_do() {
        let message = refused(Path::new("state"));
        assert!(message.contains("state"), "{message}");
        assert!(
            message.contains("must be readable only by this user"),
            "{message}"
        );
    }

    /// An empty folder that cannot be made private is refused in the same
    /// words as one that was refused outright: the person only sees the error.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_made_private_says_what_to_do() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let open = root.join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
        // A link reads as an empty folder, but cannot be removed as one.
        let link = root.join("link");
        std::os::unix::fs::symlink(&open, &link).unwrap();
        if PrivateDir::ensure(&link).is_ok() {
            // This platform accepts the link as it is, so the branch it would
            // take is the one that succeeds.
            return;
        }
        let message = match Access::acquire(&link, &root.join("runtime")) {
            Ok(_) => panic!("a folder that is not private is refused"),
            Err(error) => format!("{error:#}"),
        };
        assert!(
            message.contains("must be readable only by this user"),
            "{message}"
        );
        assert!(message.contains("link"), "{message}");
    }
}
