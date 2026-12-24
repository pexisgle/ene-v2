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
    use std::path::PathBuf;
    use tempfile::TempDir;

    /// The endpoint a test publishes.
    const ENDPOINT: &str = "http://127.0.0.1:1234/rpc";

    /// A temporary root folder and its canonical path.
    fn root() -> Result<(TempDir, PathBuf)> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        Ok((temp, root))
    }

    /// What a runtime folder published in its `connection.json`.
    fn published(runtime: &Path) -> Result<serde_json::Value> {
        let bytes = fs::read(runtime.join("connection.json"))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    #[test]
    fn discovery_is_private_exclusive_rotates_and_is_removed() -> Result<()> {
        let (_temp, root) = root()?;
        let state = root.join("state");
        let runtime = root.join("runtime");
        let connection = runtime.join("connection.json");
        let first = Access::acquire(&state, &runtime)?;
        let first_token = first.publish(ENDPOINT)?;
        private_fs::verify(&File::open(&connection)?)?;
        assert_eq!(published(&runtime)?["token"], first_token);
        first.publish("http://127.0.0.1:4321/rpc")?;
        assert_eq!(
            published(&runtime)?["endpoint"],
            "http://127.0.0.1:4321/rpc"
        );
        assert!(Access::acquire(&state, &root.join("other-runtime")).is_err());
        assert!(Access::acquire(&root.join("other-state"), &runtime).is_err());
        drop(first);
        assert!(!connection.exists());
        let second = Access::acquire(&state, &runtime)?;
        assert_ne!(first_token, second.publish(ENDPOINT)?);
        Ok(())
    }

    #[test]
    fn an_empty_folder_made_beforehand_is_made_private_and_a_full_one_is_kept() -> Result<()> {
        let (_temp, root) = root()?;
        let (state, runtime, full) = (root.join("state"), root.join("runtime"), root.join("full"));
        for directory in [&state, &runtime, &full] {
            fs::create_dir(directory)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(directory, fs::Permissions::from_mode(0o755))?;
            }
        }
        fs::write(full.join("kept"), b"data")?;
        let access = Access::acquire(&state, &runtime)?;
        access.publish(ENDPOINT)?;
        private_fs::verify(&File::open(runtime.join("connection.json"))?)?;
        drop(access);
        assert!(full.join("kept").exists());
        Ok(())
    }

    #[test]
    fn one_directory_can_serve_as_both_state_and_runtime() -> Result<()> {
        let (_temp, root) = root()?;
        let shared = root.join("shared");
        let first = Access::acquire(&shared, &shared)?;
        first.publish(ENDPOINT)?;
        assert!(shared.join("connection.json").exists());
        // The same directory spelled differently is still the same lock.
        assert!(Access::acquire(&shared, &shared.join(".")).is_err());
        assert!(Access::acquire(&shared, &root.join("other-runtime")).is_err());
        assert!(Access::acquire(&root.join("other-state"), &shared).is_err());
        drop(first);
        assert!(Access::acquire(&shared, &shared).is_ok());
        Ok(())
    }

    /// A folder that is not private is refused in words that name it and say
    /// what to do, whether it holds something or is only a link to a folder.
    #[cfg(unix)]
    #[test]
    fn a_refusal_names_the_folder_and_what_to_do() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let (_temp, root) = root()?;
        let runtime = root.join("runtime");
        // A full folder with ordinary permissions is refused outright.
        let full = root.join("full");
        fs::create_dir(&full)?;
        fs::set_permissions(&full, fs::Permissions::from_mode(0o755))?;
        fs::write(full.join("kept"), b"data")?;
        // A link reads as an empty folder, but cannot be made private as one.
        let open = root.join("open");
        fs::create_dir(&open)?;
        let link = root.join("link");
        symlink(&open, &link)?;
        for (folder, name) in [(&full, "full"), (&link, "link")] {
            let error = Access::acquire(folder, &runtime)
                .err()
                .context("a folder that is not private is refused")?;
            let message = format!("{error:#}");
            assert!(
                message.contains("must be readable only by this user"),
                "{message}"
            );
            assert!(message.contains(name), "{message}");
        }
        Ok(())
    }
}
