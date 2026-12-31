//! Filesystem layout, discovery file and bundled asset lookup for `ene-host`.
//!
//! Writable user directories (`state` and `runtime`) live on [`HostDirs`], and
//! read-only bundled assets live on [`AssetsDir`], so the server, auth store,
//! blob stores and CLI never drift on path conventions.

use directories::ProjectDirs;
use std::path::{Path, PathBuf};

/// File name of the owner-only local discovery file inside the runtime directory.
pub const DISCOVERY_FILE_NAME: &str = "connection.json";
/// File name of the unified `AppConfig` file inside the state directory.
pub const CONFIG_FILE_NAME: &str = "config.json";

/// The resolved writable directories and config file path for a host run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostDirs {
    /// Persistent state directory (`ene.sqlite`, blobs, avatars, plugin data).
    pub state: PathBuf,
    /// Owner-only runtime directory (`connection.json`, parked pairing tokens).
    pub runtime: PathBuf,
    /// Unified `AppConfig` file (`<state>/config.json` unless overridden by `--config`).
    pub config: PathBuf,
}

impl HostDirs {
    /// A host layout rooted at `state`, with its private runtime folder at
    /// `<state>/runtime` and config file at `<state>/config.json`.
    pub fn from_state(state: impl Into<PathBuf>) -> Self {
        let state = state.into();
        let runtime = state.join("runtime");
        let config = state.join(CONFIG_FILE_NAME);
        Self {
            state,
            runtime,
            config,
        }
    }

    /// Resolves the state directory, private runtime directory, and config
    /// file path, falling back to platform local-data defaults only when
    /// `state_dir` is omitted.
    pub fn resolve(
        state_dir: Option<&Path>,
        runtime_dir: Option<&Path>,
        config_file: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let state = match state_dir {
            Some(dir) => dir.to_path_buf(),
            None => Self::default_state_dir()?,
        };
        let runtime = match runtime_dir {
            Some(dir) => dir.to_path_buf(),
            None => state.join("runtime"),
        };
        let config = match config_file {
            Some(path) => path.to_path_buf(),
            None => state.join(CONFIG_FILE_NAME),
        };
        Ok(Self {
            state,
            runtime,
            config,
        })
    }

    /// The owner-only credentials file path under `state`.
    pub fn credentials_file(&self) -> PathBuf {
        self.state.join("private/credentials.json")
    }

    /// The short-lived binary blob directory under `state`.
    pub fn blobs_dir(&self) -> PathBuf {
        self.state.join("blobs")
    }

    /// The content-addressed avatar directory under `state`.
    pub fn avatars_dir(&self) -> PathBuf {
        self.state.join("avatars")
    }

    /// The private discovery file path under `runtime`.
    pub fn discovery_file(&self) -> PathBuf {
        self.runtime.join(DISCOVERY_FILE_NAME)
    }

    /// The owner-only directory holding parked pairing tokens under `runtime`.
    pub fn pairings_dir(&self) -> PathBuf {
        self.runtime.join("pairings")
    }

    /// This platform's local application data folder for `ene-host`.
    fn default_state_dir() -> anyhow::Result<PathBuf> {
        ProjectDirs::from("", "", "ene-host")
            .map(|dirs| dirs.data_local_dir().to_path_buf())
            .ok_or_else(|| anyhow::anyhow!("this platform has no data folder for the current user"))
    }
}

/// A read-only bundled assets folder (`assets/characters/*/character.toml`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetsDir(PathBuf);

impl AssetsDir {
    /// Wraps an explicit `assets/` root folder.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self(root.into())
    }

    /// Finds `assets/` next to the executable, in the working directory, or in
    /// the repository the binary was built from.
    pub fn discover() -> Option<Self> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            candidates.push(dir.join("assets"));
            candidates.push(dir.join("../../../assets"));
        }
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd.join("assets"));
            candidates.push(cwd.join("../../assets"));
        }
        if let Some(manifest) = option_env!("CARGO_MANIFEST_DIR") {
            candidates.push(PathBuf::from(manifest).join("../../assets"));
        }
        candidates
            .into_iter()
            .map(Self)
            .find(|candidate| candidate.characters_dir().is_dir())
    }

    /// The bundled character manifests directory under this assets folder.
    pub fn characters_dir(&self) -> PathBuf {
        self.0.join("characters")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_dirs_and_assets_dir_derive_their_child_paths() -> anyhow::Result<()> {
        let state = Path::new("/var/lib/ene-host");
        let dirs = HostDirs::resolve(Some(state), None, None)?;
        assert_eq!(dirs, HostDirs::from_state(state));
        assert_eq!(dirs.config, state.join("config.json"));
        assert_eq!(
            dirs.credentials_file(),
            state.join("private/credentials.json")
        );
        assert_eq!(dirs.blobs_dir(), state.join("blobs"));
        assert_eq!(dirs.avatars_dir(), state.join("avatars"));
        assert_eq!(dirs.discovery_file(), state.join("runtime/connection.json"));
        assert_eq!(dirs.pairings_dir(), state.join("runtime/pairings"));

        let custom_runtime = Path::new("/run/ene-host");
        let custom_config = Path::new("/etc/ene-host/config.json");
        let split = HostDirs::resolve(Some(state), Some(custom_runtime), Some(custom_config))?;
        assert_eq!(split.state, state);
        assert_eq!(split.runtime, custom_runtime);
        assert_eq!(split.config, custom_config);
        assert_eq!(
            split.discovery_file(),
            custom_runtime.join("connection.json")
        );
        assert_eq!(split.pairings_dir(), custom_runtime.join("pairings"));

        let assets = AssetsDir::new("/usr/share/ene/assets");
        assert_eq!(
            assets.characters_dir(),
            Path::new("/usr/share/ene/assets/characters")
        );
        Ok(())
    }
}
