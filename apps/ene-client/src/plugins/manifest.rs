//! `plugin.json`: what a desktop plugin declares about itself.
use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Manifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default = "default_main")]
    pub main: String,
    /// Native extension per OS (`windows`, `linux`, `macos`).
    #[serde(default)]
    pub native: BTreeMap<String, String>,
    /// Motion name to a `.vrma` file in the plugin folder.
    #[serde(default)]
    pub motions: BTreeMap<String, String>,
    /// MCP servers whose listed tools become this plugin's capabilities.
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServer>,
}

/// An MCP server a plugin starts over standard input and output.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct McpServer {
    /// The program and its arguments; `./` names a file in the plugin folder.
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Where it runs (`windows`, `macos`, `linux`, `linux-x11`,
    /// `linux-wayland`); empty means everywhere.
    #[serde(default)]
    pub when: Vec<String>,
    /// The tools offered to companions. Any other tool is never called.
    pub tools: Vec<String>,
}

fn default_main() -> String {
    "main.js".into()
}

impl Manifest {
    pub(crate) fn read(dir: &Path) -> Result<Self> {
        let text = std::fs::read(dir.join("plugin.json")).context("plugin.json is missing")?;
        let manifest: Self = serde_json::from_slice(&text).context("invalid plugin.json")?;
        ensure!(
            !manifest.id.is_empty()
                && manifest.id.len() <= 64
                && manifest
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "plugin id must be lowercase letters, digits and hyphens"
        );
        inside(dir, &manifest.main)?;
        for file in manifest.motions.values().chain(manifest.native.values()) {
            inside(dir, file)?;
        }
        for server in manifest.mcp_servers.values() {
            let program = server
                .command
                .first()
                .context("an MCP server needs a command")?;
            if program.starts_with("./") {
                inside(dir, program)?;
            }
        }
        Ok(manifest)
    }

    /// The native extension for this OS, if the plugin ships one.
    pub(crate) fn native_library(&self, dir: &Path) -> Option<PathBuf> {
        let file = self.native.get(std::env::consts::OS)?;
        inside(dir, file).ok()
    }
}

/// A plugin-relative path, refused if it would leave the plugin folder.
pub(crate) fn inside(dir: &Path, file: &str) -> Result<PathBuf> {
    let relative = Path::new(file);
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
        "{file} must stay inside the plugin folder"
    );
    Ok(dir.join(relative))
}

/// A digest of every file in the folder, so a changed plugin is a new
/// approval receiver.
pub(crate) fn revision(dir: &Path) -> Result<String> {
    fn walk(root: &Path, dir: &Path, hash: &mut Sha256) -> Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                walk(root, &path, hash)?;
            } else if kind.is_file() {
                let name = path
                    .strip_prefix(root)?
                    .to_string_lossy()
                    .replace('\\', "/");
                hash.update((name.len() as u64).to_le_bytes());
                hash.update(name.as_bytes());
                let bytes = std::fs::read(&path)?;
                hash.update((bytes.len() as u64).to_le_bytes());
                hash.update(&bytes);
            }
        }
        Ok(())
    }
    let mut hash = Sha256::new();
    walk(dir, dir, &mut hash)?;
    Ok(hash
        .finalize()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_in_the_folder_and_edits_change_the_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(
            dir.path().join("plugin.json"),
            r#"{"id":"party","name":"Party","motions":{"wave":"motions/wave.vrma"}}"#,
        )?;
        let manifest = Manifest::read(dir.path())?;
        assert_eq!(manifest.main, "main.js");
        assert!(inside(dir.path(), "../outside.js").is_err());
        let before = revision(dir.path())?;
        std::fs::write(dir.path().join("main.js"), "export function start() {}")?;
        assert_ne!(before, revision(dir.path())?);
        std::fs::write(
            dir.path().join("plugin.json"),
            r#"{"id":"Party","name":"Party"}"#,
        )?;
        assert!(Manifest::read(dir.path()).is_err());
        Ok(())
    }
}
