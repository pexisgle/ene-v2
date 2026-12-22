//! `plugin.json`: what a host plugin adds and the commands that serve it.
use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// What the plugin asks the person to fill in, as `${user_config.<key>}`
    /// placeholders in its MCP servers refer to it.
    #[serde(default)]
    pub user_config: BTreeMap<String, Setting>,
    #[serde(default)]
    pub providers: Vec<Provider>,
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, Server>,
    #[serde(default)]
    pub agents: Vec<Agent>,
    #[serde(default)]
    pub hooks: BTreeMap<HookEvent, Vec<Command>>,
}

/// One setting the plugin declares, after the `user_config` block of MCPB
/// bundles.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Setting {
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// Whether the value is kept in the credential store and never sent back.
    #[serde(default)]
    pub sensitive: bool,
    /// Whether the plugin's servers need a value to start.
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default: Option<String>,
    /// The values to pick from; free text when empty.
    #[serde(default)]
    pub choices: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Modality {
    Llm,
    Embedding,
    Tts,
    Stt,
}

/// A model provider: either a known API at an endpoint, or a command that
/// answers the provider methods over JSON-RPC.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Provider {
    pub id: String,
    pub name: String,
    pub kinds: Vec<Modality>,
    /// A built-in adapter (`openai`, `anthropic`, `gemini`, `voicevox`).
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default)]
    pub command: Option<Command>,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub signup_url: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// Whether the command answers `synthesize/open` with a session that takes
    /// the utterance's text as it arrives, instead of one call per sentence.
    #[serde(default)]
    pub streaming_tts: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Server {
    pub command: Command,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Agent {
    pub id: String,
    pub name: String,
    pub command: Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HookEvent {
    Perception,
    BeforeSpeech,
    BeforeTool,
    AfterTool,
    Activated,
    ConversationFinished,
}

/// An executable and its arguments, or one per OS (`windows`, `linux`, `macos`).
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum Command {
    Plain(Vec<String>),
    PerOs(BTreeMap<String, Vec<String>>),
}

impl Command {
    /// The words this OS runs.
    fn words(&self) -> Result<&[String]> {
        match self {
            Self::Plain(words) => Ok(words),
            Self::PerOs(by_os) => by_os
                .get(std::env::consts::OS)
                .map(Vec::as_slice)
                .context("the plugin has no command for this OS"),
        }
    }

    /// Every word of the command, whichever OS it is for.
    fn every_word(&self) -> Vec<&str> {
        match self {
            Self::Plain(words) => words.iter().map(String::as_str).collect(),
            Self::PerOs(by_os) => by_os.values().flatten().map(String::as_str).collect(),
        }
    }

    /// The executable and arguments for this OS. A program named by a relative
    /// path (`./tool`, `bin/tool`) is resolved in the plugin's folder; a bare
    /// name is looked for beside the host executable first and on PATH after.
    pub(crate) fn resolve(&self, dir: &Path) -> Result<(String, Vec<String>)> {
        let (program, args) = self
            .words()?
            .split_first()
            .context("empty plugin command")?;
        Ok((
            program_path(program, dir, super::exe_dir().as_deref())?,
            args.to_vec(),
        ))
    }
}

/// Where a command's program is: a program named by a relative path lives in
/// the plugin's folder, and a bare name is the host's own copy beside its
/// executable when one ships there - `ene-web-search.exe` next to
/// `ene-host.exe` - and PATH's otherwise.
fn program_path(program: &str, dir: &Path, beside: Option<&Path>) -> Result<String> {
    let relative = Path::new(program);
    ensure!(
        !relative
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir)),
        "plugin command leaves the plugin folder"
    );
    if relative.components().count() > 1 && relative.is_relative() {
        return Ok(dir.join(relative).to_string_lossy().into_owned());
    }
    if relative.is_relative()
        && let Some(found) = beside.and_then(|beside| shipped(beside, program))
    {
        return Ok(found.to_string_lossy().into_owned());
    }
    Ok(program.to_owned())
}

/// `program` as a file beside the host executable, where Windows needs
/// `program.exe`.
fn shipped(beside: &Path, program: &str) -> Option<PathBuf> {
    [format!("{program}.exe"), program.to_owned()]
        .into_iter()
        .map(|name| beside.join(name))
        .find(|path| path.is_file())
}

/// A server with its settings filled in, ready to launch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Launch {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl Manifest {
    pub(crate) fn read(dir: &Path) -> Result<Self> {
        Ok(Self::read_with_bytes(dir)?.0)
    }

    /// Reads the manifest, together with the bytes it was read from, so a
    /// change to anything in the file can be told apart.
    pub(crate) fn read_with_bytes(dir: &Path) -> Result<(Self, Vec<u8>)> {
        let bytes = std::fs::read(dir.join("plugin.json"))?;
        let manifest: Self = serde_json::from_slice(&bytes)?;
        ensure!(
            !manifest.id.is_empty()
                && manifest.id.len() <= 64
                && manifest
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "plugin ids use lowercase letters, digits and hyphens"
        );
        manifest.check_settings()?;
        for provider in &manifest.providers {
            ensure!(
                provider.api.is_some() != provider.command.is_some(),
                "provider {} needs either api or command",
                provider.id
            );
            if let Some(api) = &provider.api {
                ensure!(
                    crate::model::adapters::adapter_of(api).is_some(),
                    "provider {} names an unknown api",
                    provider.id
                );
            }
        }
        Ok((manifest, bytes))
    }

    /// Checks the `user_config` block: keys the host can keep, a default that
    /// is one of its choices, no choices for a secret, and no secret anywhere
    /// but a server's `env`, where only the child reads it.
    fn check_settings(&self) -> Result<()> {
        for (key, setting) in &self.user_config {
            ensure!(
                !key.is_empty()
                    && key.len() <= 64
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "setting keys use lowercase letters, digits and underscores"
            );
            ensure!(
                setting
                    .default
                    .iter()
                    .all(|default| setting.choices.is_empty() || setting.choices.contains(default)),
                "the default of setting {key} is not one of its choices"
            );
            ensure!(
                !setting.sensitive || setting.choices.is_empty(),
                "the sensitive setting {key} cannot list choices"
            );
            // A secret's value only ever comes from the keychain, so a default
            // would never reach a server.
            ensure!(
                !setting.sensitive || setting.default.is_none(),
                "the sensitive setting {key} cannot have a default"
            );
        }
        for (name, server) in &self.mcp_servers {
            for word in server.command.every_word() {
                for key in named(word) {
                    let setting = self
                        .user_config
                        .get(key)
                        .context(format!("server {name} names the undeclared setting {key}"))?;
                    ensure!(
                        !setting.sensitive,
                        "server {name} puts the secret {key} on its command line"
                    );
                }
            }
            for (variable, value) in &server.env {
                for key in named(value) {
                    ensure!(
                        self.user_config.contains_key(key),
                        "server {name} names the undeclared setting {key} in {variable}"
                    );
                }
            }
        }
        Ok(())
    }

    /// The server `name` as it launches: `dir` resolves a program named by a
    /// relative path, and each `${user_config.<key>}` `values` holds becomes
    /// its value. One it does not hold, a secret's, is left for the keychain.
    pub(crate) fn launch(
        &self,
        name: &str,
        dir: &Path,
        values: &BTreeMap<String, String>,
    ) -> Result<Launch> {
        let server = self
            .mcp_servers
            .get(name)
            .context("the plugin no longer offers this server")?;
        let words = server
            .command
            .words()?
            .iter()
            .map(|word| substitute(word, values))
            .collect();
        let (command, args) = Command::Plain(words).resolve(dir)?;
        Ok(Launch {
            command,
            args,
            env: server
                .env
                .iter()
                .map(|(variable, value)| (variable.clone(), substitute(value, values)))
                .collect(),
        })
    }

    pub(crate) fn capabilities(&self) -> Vec<String> {
        [
            ("provider", !self.providers.is_empty()),
            ("mcp", !self.mcp_servers.is_empty()),
            ("agent", !self.agents.is_empty()),
            ("hook", !self.hooks.is_empty()),
        ]
        .into_iter()
        .filter(|(_, present)| *present)
        .map(|(name, _)| name.to_owned())
        .collect()
    }

    pub(crate) fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|provider| provider.id == id)
    }
}

/// Walks `text` and hands every `${user_config.<key>}` to `each`, which answers
/// its replacement or `None` to keep the placeholder as it is.
fn scan<'a>(text: &'a str, mut each: impl FnMut(&'a str) -> Option<String>) -> String {
    const OPEN: &str = "${user_config.";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        let Some(close) = after.find('}') else {
            break;
        };
        let end = start + OPEN.len() + close;
        out.push_str(&rest[..start]);
        match each(&after[..close]) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..=end]),
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The `user_config` keys `text` names through `${user_config.<key>}`.
pub(super) fn named(text: &str) -> Vec<&str> {
    let mut keys = Vec::new();
    drop(scan(text, |key| {
        keys.push(key);
        None
    }));
    keys
}

/// Replaces each `${user_config.<key>}` whose key `values` holds; one it does
/// not hold is left as it is.
pub(super) fn substitute(text: &str, values: &BTreeMap<String, String>) -> String {
    scan(text, |key| values.get(key).cloned())
}

/// A plugin folder: `<state>/plugins/<id>`.
pub(crate) fn folder(state: &Path, id: &str) -> PathBuf {
    state.join("plugins").join(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn read(text: &str) -> Result<Manifest> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("plugin.json"), text)?;
        Manifest::read(dir.path())
    }

    /// A command resolves in the plugin's folder, beside the host or on PATH,
    /// and may not leave the plugin's folder.
    #[test]
    fn commands_resolve_in_the_plugin_folder_beside_the_host_or_on_path() -> Result<()> {
        let dir = Path::new("/plugins/acme");
        let beside = tempfile::tempdir()?;
        std::fs::write(beside.path().join("ene-web-search"), "")?;
        let local = Command::Plain(vec!["./tts".into(), "--fast".into()]);
        assert_eq!(
            local.resolve(dir)?,
            (
                dir.join("./tts").to_string_lossy().into_owned(),
                vec!["--fast".to_owned()]
            )
        );
        assert_eq!(Command::Plain(vec!["uvx".into()]).resolve(dir)?.0, "uvx");
        assert_eq!(
            program_path("ene-web-search", dir, Some(beside.path()))?,
            beside.path().join("ene-web-search").to_string_lossy()
        );
        let per_os = Command::PerOs(BTreeMap::from([(
            std::env::consts::OS.to_owned(),
            vec!["bin/tool".to_owned()],
        )]));
        assert_eq!(
            per_os.resolve(dir)?.0,
            dir.join("bin/tool").to_string_lossy()
        );
        assert!(
            Command::Plain(vec!["../escape".into()])
                .resolve(dir)
                .is_err()
        );
        Ok(())
    }

    /// Every shape of manifest the host refuses.
    #[test]
    fn what_the_host_cannot_keep_is_refused() -> Result<()> {
        let good = read(
            r#"{"id":"acme","name":"Acme","user_config":{
                "provider":{"title":"Provider","choices":["a","b"],"default":"a"},
                "endpoint":{"title":"Endpoint"},
                "api_key":{"title":"Key","sensitive":true,"required":true}}}"#,
        )?;
        assert_eq!(good.user_config.len(), 3);
        for text in [
            // A key it cannot keep.
            r#"{"id":"acme","name":"Acme","user_config":{"Bad-Key":{"title":"x"}}}"#,
            // A default outside the choices.
            r#"{"id":"acme","name":"Acme","user_config":{"key":{"title":"x","choices":["a"],"default":"b"}}}"#,
            // A secret with fixed choices, and one with a default: neither
            // reaches the person or the server.
            r#"{"id":"acme","name":"Acme","user_config":{"key":{"title":"x","sensitive":true,"choices":["a"]}}}"#,
            r#"{"id":"acme","name":"Acme","user_config":{"key":{"title":"x","sensitive":true,"default":"a"}}}"#,
            // A secret on a command line, and a key no setting declares.
            r#"{"id":"acme","name":"Acme","user_config":{"k":{"title":"x","sensitive":true}},
                "mcp_servers":{"s":{"command":["./search","${user_config.k}"]}}}"#,
            r#"{"id":"acme","name":"Acme","mcp_servers":{"s":{"command":["./search"],
                "env":{"K":"${user_config.gone}"}}}}"#,
        ] {
            assert!(read(text).is_err(), "{text} is refused");
        }
        Ok(())
    }

    #[test]
    fn a_server_launches_with_its_settings_and_leaves_a_secret_to_the_keychain() -> Result<()> {
        let manifest = read(
            r#"{"id":"acme","name":"Acme","user_config":{
                "provider":{"title":"Provider","default":"mwmbl"},
                "api_key":{"title":"Key","sensitive":true},
                "optional":{"title":"Optional"}},
                "providers":[{"id":"tts","name":"TTS","kinds":["tts"],"command":["./tts"]}],
                "mcp_servers":{"search":{
                    "command":["./search","--provider","${user_config.provider}"],
                    "env":{"KEY":"${user_config.api_key}","EMPTY":"x${user_config.optional}"}}}}"#,
        )?;
        // A provider only streams speech when it says so.
        assert!(
            !manifest
                .provider("tts")
                .is_some_and(|provider| provider.streaming_tts)
        );
        let dir = Path::new("/plugins/acme");
        let launch = manifest.launch(
            "search",
            dir,
            &values(&[("provider", "brave"), ("optional", "")]),
        )?;
        assert_eq!(
            launch.command,
            dir.join("./search").to_string_lossy().into_owned()
        );
        assert_eq!(launch.args, ["--provider", "brave"]);
        assert_eq!(
            launch.env["KEY"], "${user_config.api_key}",
            "the keychain fills a secret in when the server starts"
        );
        assert_eq!(launch.env["EMPTY"], "x");
        // A value the host does not hold leaves its placeholder.
        assert_eq!(
            manifest.launch("search", dir, &values(&[]))?.args,
            ["--provider", "${user_config.provider}"]
        );
        Ok(())
    }

    #[test]
    fn a_placeholder_becomes_its_saved_value_and_an_unknown_one_stays() {
        let values = values(&[("saved", "one"), ("empty", "")]);
        assert_eq!(
            substitute(
                "[${user_config.saved}|${user_config.empty}|${user_config.secret}]",
                &values
            ),
            "[one||${user_config.secret}]"
        );
        // Text that names no setting, and a placeholder that is never closed,
        // are left as they are.
        assert_eq!(
            substitute("plain ${HOME} ${user_config.open", &values),
            "plain ${HOME} ${user_config.open"
        );
        assert_eq!(named("${user_config.a}${user_config.b}"), ["a", "b"]);
    }
}
