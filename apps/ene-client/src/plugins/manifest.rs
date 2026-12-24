//! `plugin.json`: what a desktop plugin declares about itself.

use anyhow::{Context as _, Result, ensure};
use ene_sidecar::{download::Pinned, template};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default = "default_main")]
    pub main: String,
    /// Whether a bundled plugin runs before the user asks for it, which also
    /// means before anything it needs is downloaded.
    #[serde(default = "default_true")]
    pub enabled_by_default: bool,
    /// Motion name to a `.vrma` file in the plugin folder.
    #[serde(default)]
    pub motions: BTreeMap<String, String>,
    /// Programs fetched into the desktop's data folder when this plugin is
    /// enabled, one pinned release per platform.
    #[serde(default)]
    pub downloads: BTreeMap<String, Download>,
    /// Programs the plugin works with. The tools it lists of one become its
    /// capabilities.
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServer>,
}

/// An MCP server a plugin starts over standard input and output.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct McpServer {
    /// The program and its arguments; `./` names a file in the plugin folder,
    /// `${download:<name>}` the folder a download was installed into, `${data}`
    /// the folder the plugin keeps its own state in and `${arch}` the processor.
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Where it runs (`windows`, `macos`, `linux`, `linux-x11`,
    /// `linux-wayland`); empty means everywhere.
    #[serde(default)]
    pub when: Vec<String>,
    /// The tools offered to companions, and what of each one is offered. Any
    /// other tool answers only to the plugin's own script.
    #[serde(default)]
    pub tools: BTreeMap<String, Offer>,
    /// Runs the server's calls one at a time, in the order they arrive.
    #[serde(default)]
    pub exclusive: bool,
    /// The characters kept of the head of a long line of a tool result. Its
    /// end stays too, with a marker between them. Absent keeps the text as the
    /// server wrote it.
    #[serde(default)]
    pub max_line_chars: Option<usize>,
}

/// What a plugin offers of one tool one of its MCP servers lists, written as
/// `{"description": …, "arguments": {...}}`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Offer {
    /// Replaces the server's own description of the tool.
    pub description: Option<String>,
    /// The arguments offered, when the plugin offers fewer than the server
    /// declares: only these are offered, and a string replaces the server's
    /// description of that argument while `null` keeps it. Absent offers every
    /// argument the server declares.
    pub arguments: Option<BTreeMap<String, Option<String>>>,
}

/// The longest tool or argument name a plugin may offer.
const MAX_TOOL_CHARS: usize = 128;

/// The fewest characters `max_line_chars` may ask to keep: shorter than a row
/// of an element tree, so the row would no longer say which element it names.
const MIN_LINE_CHARS: usize = 80;

/// The most a plugin may ask to keep: past this a line is not a row any more,
/// and the cap stops keeping a result small.
const MAX_LINE_CHARS: usize = 100_000;

/// A program a plugin fetches, pinned for each platform.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Download {
    /// What the user is told it is.
    pub version: String,
    /// The licence to show the user before enabling, inside the plugin folder.
    pub license: Option<String>,
    /// One release per platform key such as `windows-x86_64`.
    #[serde(flatten)]
    pub releases: BTreeMap<String, Pinned>,
}

/// What stands for the plugin's own data folder in `${…}`.
pub(super) const DATA: &str = "data";
/// What stands for the processor there, called as in the `downloads` keys.
pub(super) const ARCH: &str = "arch";
/// What the name of every download starts with there.
pub(super) const DOWNLOAD: &str = "download:";

fn default_main() -> String {
    "main.js".into()
}

fn default_true() -> bool {
    true
}

impl Manifest {
    pub(crate) fn read(dir: &Path) -> Result<Self> {
        let text = std::fs::read(dir.join("plugin.json")).context("plugin.json is missing")?;
        let manifest: Self = serde_json::from_slice(&text).context("invalid plugin.json")?;
        // Each becomes the name of a folder.
        for name in manifest.downloads.keys().chain([&manifest.id]) {
            ensure!(
                is_name(name),
                "{name} must be lowercase letters, digits and hyphens"
            );
        }
        inside(dir, &manifest.main)?;
        for file in manifest.motions.values() {
            inside(dir, file)?;
        }
        for download in manifest.downloads.values() {
            if let Some(file) = &download.license {
                inside(dir, file)?;
            }
        }
        for (name, server) in &manifest.mcp_servers {
            let program = server
                .command
                .first()
                .context("an MCP server needs a command")?;
            if program.starts_with("./") {
                inside(dir, program)?;
            }
            for named in server.texts().flat_map(template::names) {
                let download = named.strip_prefix(DOWNLOAD);
                ensure!(
                    [DATA, ARCH].contains(&named)
                        || download.is_some_and(|name| manifest.downloads.contains_key(name)),
                    "MCP server {name} names {named}, which this desktop does not know"
                );
            }
            if let Some(cap) = server.max_line_chars {
                ensure!(
                    (MIN_LINE_CHARS..=MAX_LINE_CHARS).contains(&cap),
                    "MCP server {name} has max_line_chars {cap}, which must be \
                     {MIN_LINE_CHARS}..={MAX_LINE_CHARS}"
                );
            }
            for (tool, offer) in &server.tools {
                ensure!(
                    !tool.is_empty() && tool.len() <= MAX_TOOL_CHARS,
                    "MCP server {name} offers a tool whose name cannot be offered"
                );
                for argument in offer.arguments.iter().flat_map(BTreeMap::keys) {
                    ensure!(
                        !argument.is_empty() && argument.len() <= MAX_TOOL_CHARS,
                        "MCP server {name} offers an argument of {tool} whose name \
                         cannot be offered"
                    );
                }
            }
        }
        Ok(manifest)
    }

    /// The servers that run on this desktop.
    pub(crate) fn servers(&self) -> impl Iterator<Item = (&String, &McpServer)> {
        let here = environments();
        self.mcp_servers
            .iter()
            .filter(move |(_, server)| server.applies(&here))
    }

    /// The downloads that the servers of this desktop name.
    pub(crate) fn needed(&self) -> BTreeMap<&String, &Download> {
        let texts = self.servers().flat_map(|(_, server)| server.texts());
        texts
            .flat_map(template::names)
            .filter_map(|name| name.strip_prefix(DOWNLOAD))
            .filter_map(|name| self.downloads.get_key_value(name))
            .collect()
    }
}

impl McpServer {
    /// What may name something of this desktop as `${…}`.
    fn texts(&self) -> impl Iterator<Item = &str> {
        let texts = self.command.iter().chain(self.env.values());
        texts.map(String::as_str)
    }

    /// Whether this server runs where `here` names this desktop.
    fn applies(&self, here: &[&str]) -> bool {
        self.when.is_empty() || self.when.iter().any(|when| here.contains(&&**when))
    }
}

/// The names this desktop matches in `when`: the OS, and on Linux the display
/// server.
pub(crate) fn environments() -> Vec<&'static str> {
    let mut names = vec![std::env::consts::OS];
    if cfg!(target_os = "linux") {
        names.push(if ene_platform_os::wayland_session() {
            "linux-wayland"
        } else {
            "linux-x11"
        });
    }
    names
}

fn is_name(text: &str) -> bool {
    let kept = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    (1..=64).contains(&text.len()) && text.bytes().all(kept)
}

/// The `downloads` key for this desktop, such as `windows-x86_64`.
pub(crate) fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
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
    Ok(hex::encode(&hash.finalize()[..16]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::testing::merge;
    use serde_json::{Value, json};

    /// The plugin `party` with `more` in its manifest.
    fn party(more: Value) -> Result<Manifest> {
        let dir = tempfile::tempdir()?;
        let mut manifest = json!({"id": "party", "name": "Party"});
        merge(&mut manifest, more);
        std::fs::write(dir.path().join("plugin.json"), manifest.to_string())?;
        Manifest::read(dir.path())
    }

    /// The same with one MCP server, `probe`.
    fn served(more: Value) -> Result<McpServer> {
        let mut server = json!({"command": ["probe"]});
        merge(&mut server, more);
        let mut manifest = party(json!({"mcp_servers": {"probe": server}}))?;
        manifest.mcp_servers.remove("probe").context("the server")
    }

    #[test]
    fn a_plugin_keeps_to_its_folder_and_its_name() -> Result<()> {
        assert_eq!(party(json!({}))?.main, "main.js");
        for refused in [
            json!({"id": "Party"}),
            json!({"main": "../outside.js"}),
            json!({"motions": {"wave": "../wave.vrma"}}),
            json!({"colour": "red"}),
        ] {
            assert!(party(refused.clone()).is_err(), "{refused}");
        }
        Ok(())
    }

    #[test]
    fn an_edit_changes_the_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let before = revision(dir.path())?;
        std::fs::write(dir.path().join("main.js"), "export function start() {}")?;
        assert_ne!(before, revision(dir.path())?);
        Ok(())
    }

    #[test]
    fn only_the_servers_of_this_desktop_need_their_downloads() -> Result<()> {
        let manifest = |sha256: &str| {
            let release = json!({"url": "https://example.com/a", "sha256": sha256, "size": 9});
            party(json!({
                "downloads": {
                    "tool": {"version": "1.2.3", platform(): release},
                    "other": {"version": "2.0.0"},
                },
                "mcp_servers": {
                    "here": {"command": ["${download:tool}/tool"]},
                    "elsewhere": {"command": ["${download:other}/tool"], "when": ["nowhere"]},
                },
            }))
        };
        let pinned = manifest(&"a".repeat(64))?;
        assert!(pinned.needed().into_keys().eq(["tool"]));
        assert!(manifest("abc").is_err(), "it could not be checked");
        Ok(())
    }

    #[test]
    fn a_server_may_name_only_what_this_desktop_knows() {
        assert!(served(json!({"env": {"HOME": "${data}/${arch}"}})).is_ok());
        for unknown in ["${home}", "${download:tool}"] {
            let error = served(json!({"env": {"HOME": unknown}})).expect_err(unknown);
            assert!(error.to_string().contains("does not know"), "{error}");
        }
    }

    #[test]
    fn a_line_cap_leaves_a_row_readable_and_a_result_small() -> Result<()> {
        assert_eq!(served(json!({}))?.max_line_chars, None);
        for cap in [MIN_LINE_CHARS, MAX_LINE_CHARS] {
            assert_eq!(
                served(json!({"max_line_chars": cap}))?.max_line_chars,
                Some(cap)
            );
        }
        for cap in [MIN_LINE_CHARS - 1, MAX_LINE_CHARS + 1] {
            let error = served(json!({"max_line_chars": cap})).expect_err("out of range");
            assert!(error.to_string().contains("max_line_chars"), "{error}");
        }
        Ok(())
    }

    #[test]
    fn what_is_offered_of_each_tool_is_read() -> Result<()> {
        let click =
            json!({"description": "Click it.", "arguments": {"pid": "Its process.", "x": null}});
        let server = served(json!({"tools": {"click": click, "list_apps": {}}}))?;
        let click = &server.tools["click"];
        assert_eq!(click.description.as_deref(), Some("Click it."));
        let arguments = click.arguments.as_ref().context("the offered arguments")?;
        assert_eq!(arguments["pid"].as_deref(), Some("Its process."));
        // `null` keeps the server's own words, and `{}` the whole tool as it is.
        assert_eq!(arguments["x"], None);
        assert!(server.tools["list_apps"].arguments.is_none());
        // No server could answer to these.
        for tools in [json!({"": {}}), json!({"click": {"arguments": {"": null}}})] {
            let error = served(json!({"tools": tools})).expect_err("an empty name");
            assert!(error.to_string().contains("cannot be offered"), "{error}");
        }
        Ok(())
    }
}
