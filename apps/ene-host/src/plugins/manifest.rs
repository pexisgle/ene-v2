//! `plugin.json`: what a host plugin adds and the commands that serve it.
use crate::model::adapters::adapter_of;
use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// What the plugin asks the person to fill in, as `${user_config.<key>}`
    /// placeholders in its MCP servers.
    pub user_config: BTreeMap<String, Setting>,
    pub providers: Vec<Provider>,
    pub mcp_servers: BTreeMap<String, Server>,
    pub agents: Vec<Agent>,
    pub hooks: BTreeMap<HookEvent, Vec<Command>>,
}

/// One setting the plugin declares, after the `user_config` block of MCPB bundles.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Setting {
    pub title: String,
    pub description: String,
    /// Whether the value is kept in the credential store and never sent back.
    pub sensitive: bool,
    /// Whether the plugin's servers need a value to start.
    pub required: bool,
    pub default: Option<String>,
    /// The values to pick from; free text when empty.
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

/// A model provider: a known API at an endpoint, or a command answering it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Provider {
    pub id: String,
    pub name: String,
    pub kinds: Vec<Modality>,
    /// A built-in adapter (`openai`, `anthropic`, `gemini`, `voicevox`).
    pub api: Option<String>,
    pub command: Option<Command>,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub signup_url: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// Whether the command takes an utterance as a session of clauses.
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

    /// The executable and arguments for this OS.
    pub(crate) fn resolve(&self, dir: &Path) -> Result<(String, Vec<String>)> {
        let words = self.words()?;
        let (program, args) = words.split_first().context("empty plugin command")?;
        let program = program_path(program, dir, super::exe_dir().as_deref())?;
        Ok((program, args.to_vec()))
    }
}

/// Whether `text` is a name the host can keep: at most 64 bytes of lowercase
/// letters, digits and `extra`.
fn slug(text: &str, extra: u8) -> bool {
    let kept = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == extra;
    !text.is_empty() && text.len() <= 64 && text.bytes().all(kept)
}

/// Where a command's program is: a relative path in the plugin's folder, a bare
/// name's copy beside the host executable, or PATH. It may not leave the folder.
fn program_path(program: &str, dir: &Path, beside: Option<&Path>) -> Result<String> {
    let path = Path::new(program);
    let leaves = |part| part == std::path::Component::ParentDir;
    let inside = !path.components().any(leaves);
    ensure!(inside, "the plugin command leaves its folder");
    if !path.is_relative() {
        return Ok(program.to_owned());
    }
    if path.components().count() > 1 {
        return Ok(dir.join(path).to_string_lossy().into_owned());
    }
    // Windows needs `program.exe` for the copy the host ships.
    let shipped = [program.to_owned(), format!("{program}.exe")];
    let shipped = shipped.iter().map(|name| beside.map(|dir| dir.join(name)));
    let shipped = shipped.flatten().find(|path| path.is_file());
    let found = shipped.map(|path| path.to_string_lossy().into_owned());
    Ok(found.unwrap_or_else(|| program.to_owned()))
}

impl Manifest {
    /// Reads the manifest, together with the bytes it was read from, so a change
    /// to anything in the file can be told apart.
    pub(crate) fn read_with_bytes(dir: &Path) -> Result<(Self, Vec<u8>)> {
        let bytes = std::fs::read(dir.join("plugin.json"))?;
        let manifest: Self = serde_json::from_slice(&bytes)?;
        let kept = slug(&manifest.id, b'-');
        ensure!(kept, "plugin ids use lowercase letters, digits and hyphens");
        ensure!(!manifest.name.is_empty(), "a plugin needs a name");
        manifest.check()?;
        Ok((manifest, bytes))
    }

    /// Checks what the host would otherwise meet later: a `user_config` block it
    /// can keep, and a provider that names either an API or a command.
    fn check(&self) -> Result<()> {
        for (key, setting) in &self.user_config {
            ensure!(slug(key, b'_'), "setting keys are lowercase, digits and _");
            ensure!(!setting.title.is_empty(), "setting {key} needs a title");
            let chosen = |default| setting.choices.is_empty() || setting.choices.contains(default);
            let allowed = setting.default.iter().all(chosen);
            ensure!(allowed, "{key} has a foreign default");
            // A secret's value only ever comes from the keychain, so neither
            // fixed choices nor a default could reach a server.
            let fixes = setting.choices.is_empty() && setting.default.is_none();
            ensure!(
                !setting.sensitive || fixes,
                "the secret {key} fixes a value"
            );
        }
        for (name, server) in &self.mcp_servers {
            let words = server.command.every_word().into_iter().flat_map(named);
            let env = server.env.values().flat_map(|value| named(value));
            let named_here = words.map(|key| (key, false));
            for (key, may_be_secret) in named_here.chain(env.map(|key| (key, true))) {
                let setting = self.user_config.get(key);
                let setting = setting.context(format!("server {name} names {key} undeclared"))?;
                let leaked = !may_be_secret && setting.sensitive;
                ensure!(!leaked, "secret {key} is on the command line of {name}");
            }
        }
        for provider in &self.providers {
            ensure!(
                provider.api.is_some() != provider.command.is_some(),
                "provider {} needs either an api or a command",
                provider.id
            );
            let known = provider
                .api
                .as_deref()
                .is_none_or(|api| adapter_of(api).is_some());
            ensure!(known, "provider {} names an unknown api", provider.id);
        }
        Ok(())
    }

    /// The server `name` as it launches, as executable, arguments and env: `dir`
    /// resolves a relative program, and each `${user_config.<key>}` `values`
    /// holds becomes its value. A secret's is left for the keychain.
    pub(crate) fn launch(
        &self,
        name: &str,
        dir: &Path,
        values: &BTreeMap<String, String>,
    ) -> Result<(String, Vec<String>, BTreeMap<String, String>)> {
        let server = self.mcp_servers.get(name).context("no such server")?;
        let words = server.command.words()?;
        let words = words.iter().map(|word| substitute(word, values));
        let (command, args) = Command::Plain(words.collect()).resolve(dir)?;
        let env = server.env.iter();
        let env = env.map(|(variable, value)| (variable.clone(), substitute(value, values)));
        Ok((command, args, env.collect()))
    }

    /// What the plugin adds: `provider`, `mcp`, `agent`, `hook`.
    pub(crate) fn capabilities(&self) -> Vec<String> {
        [
            ("provider", !self.providers.is_empty()),
            ("mcp", !self.mcp_servers.is_empty()),
            ("agent", !self.agents.is_empty()),
            ("hook", !self.hooks.is_empty()),
        ]
        .into_iter()
        .filter(|(_, added)| *added)
        .map(|(name, _)| name.to_owned())
        .collect()
    }

    pub(crate) fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|provider| provider.id == id)
    }
}

/// What every `${user_config.<key>}` placeholder in a manifest starts with.
const OPEN: &str = "${user_config.";

/// The `user_config` keys `text` names through `${user_config.<key>}`.
pub(super) fn named(text: &str) -> Vec<&str> {
    text.split(OPEN)
        .skip(1)
        .map_while(|rest| rest.split_once('}'))
        .map(|(key, _)| key)
        .collect()
}

/// Replaces each `${user_config.<key>}` whose key `values` holds; one it does
/// not hold, and one that is never closed, stay as they are.
pub(super) fn substitute(text: &str, values: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(OPEN) {
        let Some((key, tail)) = after.split_once('}') else {
            break;
        };
        let value = values
            .get(key)
            .map_or_else(|| format!("{OPEN}{key}}}"), String::clone);
        out.push_str(before);
        out.push_str(&value);
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// A plugin folder: `<state>/plugins/<id>`.
pub(crate) fn folder(state: &Path, id: &str) -> PathBuf {
    state.join("plugins").join(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the manifest `text` from a folder of its own.
    fn read(text: &str) -> Result<Manifest> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("plugin.json"), text)?;
        Ok(Manifest::read_with_bytes(dir.path())?.0)
    }

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        let pair = |(key, value): &(&str, &str)| ((*key).to_owned(), (*value).to_owned());
        pairs.iter().map(pair).collect()
    }

    /// A command resolves in the plugin's folder, beside the host or on PATH, and
    /// may not leave the plugin's folder.
    #[test]
    fn commands_resolve_in_the_plugin_folder_beside_the_host_or_on_path() -> Result<()> {
        let dir = Path::new("/plugins/acme");
        let beside = tempfile::tempdir()?;
        std::fs::write(beside.path().join("ene-web-search"), "")?;
        let beside = beside.path();
        let local = Command::Plain(vec!["./tts".into(), "--fast".into()]);
        let tts = dir.join("./tts").to_string_lossy().into_owned();
        assert_eq!(local.resolve(dir)?, (tts, vec!["--fast".to_owned()]));
        assert_eq!(Command::Plain(vec!["uvx".into()]).resolve(dir)?.0, "uvx");
        assert_eq!(
            program_path("ene-web-search", dir, Some(beside))?,
            beside.join("ene-web-search").to_string_lossy()
        );
        let here = std::env::consts::OS.to_owned();
        let per_os = Command::PerOs(BTreeMap::from([(here, vec!["bin/tool".to_owned()])]));
        let tool = dir.join("bin/tool").to_string_lossy().into_owned();
        assert_eq!(per_os.resolve(dir)?.0, tool);
        let escaping = Command::Plain(vec!["../escape".into()]);
        assert!(escaping.resolve(dir).is_err());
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
            // A name, an id, and a key the host cannot keep.
            r#"{"id":"acme"}"#,
            r#"{"id":"Acme","name":"Acme"}"#,
            r#"{"id":"acme","name":"Acme","user_config":{"Bad-Key":{"title":"x"}}}"#,
            // A default outside the choices.
            r#"{"id":"acme","name":"Acme","user_config":{"key":{"title":"x","choices":["a"],"default":"b"}}}"#,
            // A secret with choices, and one with a default: neither reaches the
            // person or the server.
            r#"{"id":"acme","name":"Acme","user_config":{"key":{"title":"x","sensitive":true,"choices":["a"]}}}"#,
            r#"{"id":"acme","name":"Acme","user_config":{"key":{"title":"x","sensitive":true,"default":"a"}}}"#,
            // A secret on a command line, and a key no setting declares.
            r#"{"id":"acme","name":"Acme","user_config":{"k":{"title":"x","sensitive":true}},
                "mcp_servers":{"s":{"command":["./search","${user_config.k}"]}}}"#,
            r#"{"id":"acme","name":"Acme","mcp_servers":{"s":{"command":["./search"],
                "env":{"K":"${user_config.gone}"}}}}"#,
            // A provider that names both, or an api the host does not serve.
            r#"{"id":"acme","name":"Acme","providers":[{"id":"p","name":"P","kinds":["llm"],
                "api":"openai","command":["./p"]}]}"#,
            r#"{"id":"acme","name":"Acme","providers":[{"id":"p","name":"P","kinds":["llm"],
                "api":"nonesuch"}]}"#,
        ] {
            assert!(read(text).is_err(), "{text} is refused");
        }
        Ok(())
    }

    /// A server launches with the values the person saved, and keeps a secret's
    /// placeholder for the keychain.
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
        let streaming = manifest.provider("tts").is_some_and(|p| p.streaming_tts);
        assert!(!streaming);
        let dir = Path::new("/plugins/acme");
        let saved = values(&[("provider", "brave"), ("optional", "")]);
        let (command, args, env) = manifest.launch("search", dir, &saved)?;
        assert_eq!(command, dir.join("./search").to_string_lossy().into_owned());
        assert_eq!(args, ["--provider", "brave"]);
        // The keychain fills a secret in when the server starts.
        assert_eq!(env["KEY"], "${user_config.api_key}");
        assert_eq!(env["EMPTY"], "x");
        // A value the host does not hold leaves its placeholder, as does text
        // that names no setting and one that is never closed.
        let unset = manifest.launch("search", dir, &values(&[]))?;
        assert_eq!(unset.1, ["--provider", "${user_config.provider}"]);
        let open = "${HOME} ${user_config.open";
        assert_eq!(substitute(open, &values(&[("open", "x")])), open);
        assert_eq!(named("${user_config.a}${user_config.b}"), ["a", "b"]);
        Ok(())
    }
}
