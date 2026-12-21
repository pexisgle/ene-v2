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
    /// MCP servers whose listed tools become this plugin's capabilities.
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServer>,
}

/// An MCP server a plugin starts over standard input and output.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct McpServer {
    /// The program and its arguments; `./` names a file in the plugin folder
    /// and `${download:<name>}` the folder a download was installed into.
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Where it runs (`windows`, `macos`, `linux`, `linux-x11`,
    /// `linux-wayland`); empty means everywhere.
    #[serde(default)]
    pub when: Vec<String>,
    /// The tools offered to companions, and what of each one is offered. Any
    /// other tool is never called.
    pub tools: BTreeMap<String, Offer>,
    /// Runs the server's calls one at a time, in the order they arrive.
    #[serde(default)]
    pub exclusive: bool,
    /// The most characters of one line of a tool result that leave this
    /// desktop: a longer line keeps its head and, when it closes like a row,
    /// its end, with a marker between them. Absent keeps the text as the
    /// server wrote it.
    #[serde(default)]
    pub max_line_chars: Option<usize>,
}

/// What a plugin offers of one tool one of its MCP servers lists, written as
/// `{"description": …, "arguments": {...}}`.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Offer {
    /// Replaces the server's own description of the tool.
    #[serde(default)]
    pub description: Option<String>,
    /// The arguments offered, when the plugin offers fewer than the server
    /// declares: only these are offered, and a string replaces the server's
    /// description of that argument while `null` keeps it. Absent offers every
    /// argument the server declares.
    #[serde(default)]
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

/// A program a plugin fetches, pinned by version and by platform.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "RawDownload")]
pub(crate) struct Download {
    /// The installed folder is keyed by this, so a new version replaces the old.
    pub version: String,
    /// The licence to show the user before enabling, inside the plugin folder.
    pub license: Option<String>,
    /// One release per platform key such as `windows-x86_64`.
    pub releases: BTreeMap<String, Release>,
}

/// One platform's download of a pinned program.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Release {
    pub url: String,
    /// Lowercase hex SHA-256 of the file as served.
    pub sha256: String,
    pub size: u64,
}

/// `downloads` mixes fixed keys with platform keys, so the platform entries
/// are split off before they are checked.
#[derive(Deserialize)]
struct RawDownload {
    version: String,
    #[serde(default)]
    license: Option<String>,
    #[serde(flatten)]
    releases: BTreeMap<String, Release>,
}

impl TryFrom<RawDownload> for Download {
    type Error = anyhow::Error;

    fn try_from(raw: RawDownload) -> Result<Self> {
        ensure!(
            !raw.version.is_empty()
                && raw.version.len() <= 64
                && raw
                    .version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_'),
            "a download version must be letters, digits, '.', '-' and '_'"
        );
        for (platform, release) in &raw.releases {
            ensure!(platform_key(platform), "invalid platform {platform}");
            ensure!(
                release.url.starts_with("https://") || release.url.starts_with("http://"),
                "download {platform} needs an http(s) url"
            );
            ensure!(
                release.sha256.len() == 64
                    && release.sha256.bytes().all(|b| b.is_ascii_digit()
                        || (b.is_ascii_alphabetic() && b.is_ascii_lowercase())),
                "download {platform} needs a lowercase hex sha256"
            );
            ensure!(release.size > 0, "download {platform} needs a size");
        }
        Ok(Self {
            version: raw.version,
            license: raw.license,
            releases: raw.releases,
        })
    }
}

/// A platform key is `os-arch`, both ASCII without separators of their own.
fn platform_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 32
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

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

    /// The native extension for this OS, if the plugin ships one.
    pub(crate) fn native_library(&self, dir: &Path) -> Option<PathBuf> {
        let file = self.native.get(std::env::consts::OS)?;
        inside(dir, file).ok()
    }

    /// The servers that run on this desktop.
    pub(crate) fn servers(&self) -> impl Iterator<Item = (&String, &McpServer)> {
        let here = environments();
        self.mcp_servers
            .iter()
            .filter(move |(_, server)| server.applies(&here))
    }

    /// The `downloads` names the servers of this desktop refer to.
    pub(crate) fn downloads_used(&self) -> Vec<String> {
        let mut names = Vec::new();
        for (_, server) in self.servers() {
            let texts = server
                .command
                .iter()
                .chain(server.env.values())
                .map(String::as_str);
            for text in texts {
                for name in super::download::references(text) {
                    if !names.iter().any(|known| known == name) {
                        names.push(name.to_owned());
                    }
                }
            }
        }
        names
    }
}

impl McpServer {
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
        names.push(if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            "linux-wayland"
        } else {
            "linux-x11"
        });
    }
    names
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

    #[test]
    fn downloads_are_pinned_checked_and_limited_to_this_desktop() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let hash = "a".repeat(64);
        let write = |version: &str, url: &str, sha: &str, size: u64| -> Result<Manifest> {
            std::fs::write(
                dir.path().join("plugin.json"),
                format!(
                    r#"{{"id":"party","name":"Party",
                        "downloads":{{"tool":{{"version":"{version}","license":"LICENSE",
                            "{platform}":{{"url":"{url}","sha256":"{sha}","size":{size}}}}}}},
                        "mcp_servers":{{
                            "here":{{"command":["${{download:tool}}/tool","mcp"],"tools": {{"go": {{}}}}}},
                            "elsewhere":{{"command":["${{download:other}}"],"when":["nowhere"],"tools": {{"go": {{}}}}}}
                        }}}}"#,
                    platform = platform(),
                ),
            )?;
            Manifest::read(dir.path())
        };
        let manifest = write("1.2.3", "https://example.com/tool", &hash, 9)?;
        // Only the servers of this desktop ask for a download.
        assert_eq!(manifest.downloads_used(), ["tool".to_owned()]);
        assert_eq!(manifest.downloads["tool"].version, "1.2.3");
        assert_eq!(manifest.downloads["tool"].releases[&platform()].size, 9);
        // A version that could leave the data folder, and a release that
        // cannot be checked, are refused.
        assert!(write("../x", "https://example.com/tool", &hash, 9).is_err());
        assert!(write("1.2.3", "file:///tool", &hash, 9).is_err());
        assert!(write("1.2.3", "https://example.com/tool", "abc", 9).is_err());
        assert!(write("1.2.3", "https://example.com/tool", &hash, 0).is_err());
        Ok(())
    }

    #[test]
    fn a_line_cap_is_read_for_a_server_and_kept_inside_its_range() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let write = |cap: Option<usize>| -> Result<Manifest> {
            let server = cap.map_or_else(
                || r#"{"command":["probe"],"tools": {"go": {}}}"#.to_owned(),
                |cap| {
                    format!(
                        r#"{{"command":["probe"],"tools": {{"go": {{}}}},"max_line_chars":{cap}}}"#
                    )
                },
            );
            std::fs::write(
                dir.path().join("plugin.json"),
                format!(r#"{{"id":"party","name":"Party","mcp_servers":{{"probe":{server}}}}}"#),
            )?;
            Manifest::read(dir.path())
        };
        // A server that declares nothing keeps the text as it wrote it.
        assert_eq!(write(None)?.mcp_servers["probe"].max_line_chars, None);
        // The ends of the range are kept, and so is the cap of the plugin that
        // needed one.
        for cap in [MIN_LINE_CHARS, 400, MAX_LINE_CHARS] {
            assert_eq!(
                write(Some(cap))?.mcp_servers["probe"].max_line_chars,
                Some(cap)
            );
        }
        // A cap too small to hold a row, or one that keeps a result large, is
        // refused by name rather than shortening everything or nothing.
        for cap in [0, MIN_LINE_CHARS - 1, MAX_LINE_CHARS + 1] {
            let error = write(Some(cap)).expect_err("a cap outside the range");
            assert!(error.to_string().contains("max_line_chars"), "{error}");
        }
        Ok(())
    }

    /// What a plugin offers of each tool is written in the same place: a
    /// description, and the arguments it offers.
    #[test]
    fn what_is_offered_of_each_tool_is_read() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let write = |tools: &str| -> Result<Manifest> {
            std::fs::write(
                dir.path().join("plugin.json"),
                format!(
                    r#"{{"id":"party","name":"Party","mcp_servers":{{"probe":{{"command":["probe"],"tools":{tools}}}}}}}"#
                ),
            )?;
            Manifest::read(dir.path())
        };
        let manifest = write(
            r#"{"click":{"description":"Click a thing.","arguments":{"pid":"Its process.","x":null}},
                "list_apps":{}}"#,
        )?;
        let tools = &manifest.mcp_servers["probe"].tools;
        let click = &tools["click"];
        assert_eq!(click.description.as_deref(), Some("Click a thing."));
        let arguments = click.arguments.as_ref().context("the offered arguments")?;
        assert_eq!(arguments["pid"].as_deref(), Some("Its process."));
        // `null` keeps the server's own words for that argument.
        assert!(arguments["x"].is_none());
        // `{}` offers the tool as the server declares it.
        assert!(tools["list_apps"].description.is_none());
        assert!(tools["list_apps"].arguments.is_none());
        // A name no server could answer to is refused when the plugin is read,
        // instead of quietly offering nothing.
        let error = write(r#"{"":{"arguments":{}}}"#).expect_err("an empty tool name");
        assert!(error.to_string().contains("cannot be offered"), "{error}");
        let error =
            write(r#"{"click":{"arguments":{"":null}}}"#).expect_err("an empty argument name");
        assert!(error.to_string().contains("cannot be offered"), "{error}");
        Ok(())
    }
}
