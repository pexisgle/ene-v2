//! Stage 1 of the Auto-First approval: the fast static rules.
//!
//! Everything here answers without a model call, so the common case costs no
//! time ([work](docs/design/work.md) 3-2, [principles](docs/principles.md) 2-5):
//!
//! - The person's own `rules`, matched on the tool name, the command prefix,
//!   the path or the MCP server, strictest effect first
//!   (`deny` > `ask` > `allow`).
//! - The `mcp_presets` of the MCP servers that were trusted as a whole.
//! - The calls that are never let straight through, even inside a scope the
//!   person already allowed: sending outside, deleting broadly, pressing
//!   send or pay in a UI, and any change nobody asked for
//!   ([the list](docs/design/work.md#自動モードで即通過させないもの)).
//! - The broad scopes an answer grants (folder, command prefix, app, MCP
//!   server), kept for the work session or saved until the person withdraws
//!   them.
//!
//! A call this stage cannot pass goes to the decision model
//! ([`crate::decision`]).

use std::collections::{BTreeMap, BTreeSet};

use ene_domain::safety::{
    Answerer, ApprovalAnswer, FrozenCall, InteractionChoice, InteractionChoiceStyle,
    ToolApprovalContext,
};
use ene_domain::settings::{SettingChoice, SettingField, SettingType};
use ene_domain::types::{LocalizedText, WorkOrigin};
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{AskRequest, BeforeToolInput, BeforeToolVerdict};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::decision::{ToolClass, decide};
use crate::{ApprovalPlugin, BEFORE_TOOL_TIMEOUT_MS, localized};

/// The KV prefix a grant that outlives a work session is saved under.
pub(crate) const GRANT_PREFIX: &str = "grants/";

/// The default time the decision model is given, inside the hook's own limit.
const DEFAULT_DECISION_TIMEOUT_MS: u64 = 10_000;

/// The shortest time a decision model is given.
const MIN_DECISION_TIMEOUT_MS: u64 = 500;

/// The longest time a decision model is given: the hook's own limit, less a
/// second for saving a grant and answering the kernel.
const MAX_DECISION_TIMEOUT_MS: u64 = BEFORE_TOOL_TIMEOUT_MS as u64 - 1_000;

/// The broad scope an answer allows, so later calls in it cost no model call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum GrantKind {
    /// A folder: a file operation on a path inside it.
    Dir,
    /// A command prefix, e.g. `git`.
    Command,
    /// One application a screen operation drives.
    App,
    /// One MCP server's tools.
    Server,
}

impl GrantKind {
    /// The name this kind is saved under.
    fn key(self) -> &'static str {
        match self {
            Self::Dir => "dir",
            Self::Command => "command",
            Self::App => "app",
            Self::Server => "server",
        }
    }

    /// The kind a saved grant's key names, when it names one this build knows.
    fn parse(text: &str) -> Option<Self> {
        match text {
            "dir" => Some(Self::Dir),
            "command" => Some(Self::Command),
            "app" => Some(Self::App),
            "server" => Some(Self::Server),
            _ => None,
        }
    }
}

/// The scopes the person allowed, for one work session or for good.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Scopes {
    dirs: BTreeSet<String>,
    commands: BTreeSet<String>,
    apps: BTreeSet<String>,
    servers: BTreeSet<String>,
}

impl Scopes {
    /// Adds one scope. Returns whether it was new.
    fn insert(&mut self, kind: GrantKind, value: &str) -> bool {
        let set = match kind {
            GrantKind::Dir => &mut self.dirs,
            GrantKind::Command => &mut self.commands,
            GrantKind::App => &mut self.apps,
            GrantKind::Server => &mut self.servers,
        };
        set.insert(value.to_owned())
    }

    /// Whether one allowed scope covers this call.
    fn allows(&self, shape: &CallShape) -> bool {
        self.dirs.iter().any(|dir| path_under(&shape.path, dir))
            || self
                .commands
                .iter()
                .any(|prefix| pattern_matches(prefix, &shape.command))
            || self
                .apps
                .iter()
                .any(|app| app.eq_ignore_ascii_case(&shape.app))
            || self
                .servers
                .iter()
                .any(|server| server.eq_ignore_ascii_case(&shape.server))
    }
}

/// Every scope the person allowed, by work session plus the ones that last.
#[derive(Debug, Default)]
pub(crate) struct Grants {
    sessions: BTreeMap<String, Scopes>,
    permanent: Scopes,
}

impl Grants {
    /// Adds one scope, to one work session or to every future call.
    fn insert(&mut self, session: &str, kind: GrantKind, value: &str, permanent: bool) -> bool {
        if permanent {
            return self.permanent.insert(kind, value);
        }
        self.sessions
            .entry(session.to_owned())
            .or_default()
            .insert(kind, value)
    }

    /// Whether a scope the person allowed covers this call.
    fn allows(&self, session: &str, shape: &CallShape) -> bool {
        self.permanent.allows(shape)
            || self
                .sessions
                .get(session)
                .is_some_and(|scopes| scopes.allows(shape))
    }
}

/// One scope an answer grants, and how long it lasts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NewGrant {
    pub(crate) session: String,
    pub(crate) kind: GrantKind,
    pub(crate) value: String,
    pub(crate) permanent: bool,
}

/// What the static stage decided about one call.
#[derive(Debug)]
pub(crate) enum Tail {
    /// The verdict is final: no model call is made.
    Final(BeforeToolVerdict),
    /// The call goes to the Auto decision model, whose fallback answer needs
    /// to know whether the call reaches outside.
    Decide { external: bool },
}

/// The static stages' answer to one call, with the grants it saves first.
#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) settings: Settings,
    pub(crate) grants: Vec<NewGrant>,
    pub(crate) tail: Tail,
}

/// The quality of harm one call carries, from a scope the person allowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Escalation {
    external_send: bool,
    broad_delete: bool,
    ui_submit: bool,
    proactive: bool,
}

impl Escalation {
    /// Whether any reason sent this call past the fast path.
    pub(crate) fn any(self) -> bool {
        self.external_send || self.broad_delete || self.ui_submit || self.proactive
    }

    /// Whether the call reaches outside the machine or cannot be undone, which
    /// is what sends a confirmation to the person rather than the companion.
    pub(crate) fn external(self) -> bool {
        self.external_send || self.broad_delete || self.ui_submit
    }
}

/// One explicit rule the person saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rule {
    effect: Effect,
    tool: String,
    pattern: String,
    scope: String,
}

/// What an explicit rule says about a matching call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Effect {
    Allow,
    Ask,
    Deny,
}

impl Effect {
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "allow" => Some(Self::Allow),
            "ask" => Some(Self::Ask),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

/// The rule layer as the person typed it, before validation.
#[derive(Debug, Deserialize)]
struct RawRule {
    effect: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    pattern: String,
    #[serde(default)]
    scope: String,
}

/// One MCP server preset as the person typed it.
#[derive(Debug, Deserialize)]
struct RawPreset {
    server: String,
    preset: String,
}

impl Rule {
    /// What the rule says in a reason line.
    fn label(&self) -> String {
        let tool = self.tool.trim();
        let pattern = self.pattern.trim();
        match (tool.is_empty(), pattern.is_empty()) {
            (false, false) => format!("{tool} on {pattern}"),
            (false, true) => tool.to_owned(),
            (true, false) => pattern.to_owned(),
            (true, true) => "*".to_owned(),
        }
    }

    /// Whether this rule speaks about the call: its tool, then its pattern and
    /// its scope each have to match something the call names.
    fn matches(&self, shape: &CallShape) -> bool {
        shape.names().any(|name| pattern_matches(&self.tool, name))
            && shape
                .names()
                .any(|name| pattern_matches(&self.pattern, name))
            && shape.names().any(|name| pattern_matches(&self.scope, name))
    }
}

/// The strictest explicit rule that matched, per effect.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Matched<'a> {
    allow: Option<&'a Rule>,
    ask: Option<&'a Rule>,
    deny: Option<&'a Rule>,
}

impl<'a> Matched<'a> {
    fn record(&mut self, rule: &'a Rule) {
        let slot = match rule.effect {
            Effect::Allow => &mut self.allow,
            Effect::Ask => &mut self.ask,
            Effect::Deny => &mut self.deny,
        };
        slot.get_or_insert(rule);
    }
}

/// How the plugin judges a call: the mode, the policy note the decision model
/// reads, and the person's rules and MCP presets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    pub(crate) mode: Mode,
    pub(crate) policy_note: String,
    pub(crate) decision_timeout_ms: u64,
    rules: Vec<Rule>,
    presets: BTreeMap<String, Preset>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::Auto,
            policy_note: String::new(),
            decision_timeout_ms: DEFAULT_DECISION_TIMEOUT_MS,
            rules: Vec::new(),
            presets: BTreeMap::new(),
        }
    }
}

/// The three modes the person picks from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Auto-First: static rules, then the decision model, then a confirmation.
    #[default]
    Auto,
    /// Every change and command asks the person first.
    Cautious,
    /// Everything but an explicit `deny` or `ask` rule passes.
    AllowAll,
}

impl Mode {
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "auto" => Some(Self::Auto),
            "cautious" => Some(Self::Cautious),
            "allow_all" => Some(Self::AllowAll),
            _ => None,
        }
    }
}

/// How much one MCP server is trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Preset {
    /// The default: reads pass, changes are screened, and sends and
    /// irreversible deletes are asked about.
    Auto,
    /// The whole server is trusted.
    AllowAll,
    /// Every change and send asks first.
    Cautious,
}

impl Preset {
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "auto" => Some(Self::Auto),
            "allow_all" => Some(Self::AllowAll),
            "cautious" => Some(Self::Cautious),
            _ => None,
        }
    }
}

impl Settings {
    /// The settings as the host handed them, with a bad entry dropped and
    /// logged instead of losing the whole settings screen.
    pub(crate) fn from_map(values: &Map<String, Value>) -> Self {
        let mut settings = Self::default();
        if let Some(mode) = values.get("mode").and_then(Value::as_str) {
            match Mode::parse(mode) {
                Some(mode) => settings.mode = mode,
                None => tracing::warn!(mode, "an unknown approval mode was ignored"),
            }
        }
        if let Some(note) = values.get("policy_note").and_then(Value::as_str) {
            settings.policy_note = note.to_owned();
        }
        if let Some(timeout) = values.get("decision_timeout_ms").and_then(Value::as_u64) {
            settings.decision_timeout_ms =
                timeout.clamp(MIN_DECISION_TIMEOUT_MS, MAX_DECISION_TIMEOUT_MS);
        }
        settings.rules = rules_from(values.get("rules"));
        settings.presets = presets_from(values.get("mcp_presets"));
        settings
    }

    /// The strictest rule of each effect that speaks about this call.
    fn matched(&self, shape: &CallShape) -> Matched<'_> {
        let mut matched = Matched::default();
        for rule in &self.rules {
            if rule.matches(shape) {
                matched.record(rule);
            }
        }
        matched
    }

    /// The preset of the MCP server this call reaches, when the person set one.
    fn preset(&self, shape: &CallShape) -> Option<Preset> {
        self.presets.get(&shape.server).copied()
    }
}

/// The rules the person saved, each one dropped when it cannot be read.
fn rules_from(value: Option<&Value>) -> Vec<Rule> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut rules = Vec::with_capacity(items.len());
    for item in items {
        match serde_json::from_value::<RawRule>(item.clone()) {
            Ok(raw) => match Effect::parse(&raw.effect) {
                Some(effect) => rules.push(Rule {
                    effect,
                    tool: raw.tool,
                    pattern: raw.pattern,
                    scope: raw.scope,
                }),
                None => tracing::warn!(effect = raw.effect, "an unknown rule effect was ignored"),
            },
            Err(error) => tracing::warn!(%error, "an unreadable approval rule was ignored"),
        }
    }
    rules
}

/// The MCP presets the person saved, each one dropped when it cannot be read.
fn presets_from(value: Option<&Value>) -> BTreeMap<String, Preset> {
    let Some(items) = value.and_then(Value::as_array) else {
        return BTreeMap::new();
    };
    let mut presets = BTreeMap::new();
    for item in items {
        let Ok(raw) = serde_json::from_value::<RawPreset>(item.clone()) else {
            tracing::warn!("an unreadable MCP preset was ignored");
            continue;
        };
        match Preset::parse(&raw.preset) {
            Some(preset) => {
                presets.insert(raw.server, preset);
            }
            None => tracing::warn!(preset = raw.preset, "an unknown MCP preset was ignored"),
        }
    }
    presets
}

/// What the call looks like to a rule and a scope: its tool, and the command,
/// path, app or MCP server its arguments name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CallShape {
    pub(crate) tool: String,
    pub(crate) command: String,
    pub(crate) path: String,
    pub(crate) app: String,
    pub(crate) server: String,
    pub(crate) arguments_text: String,
    pub(crate) read_only: bool,
}

impl CallShape {
    /// Reads one frozen call's arguments into the shape a rule matches on.
    pub(crate) fn of(call: &FrozenCall) -> Self {
        let arguments = call.arguments();
        let tool = call.tool_name().to_owned();
        let command = first_string(arguments, COMMAND_KEYS).unwrap_or_default();
        let path = first_string(arguments, PATH_KEYS).unwrap_or_default();
        let app = first_string(arguments, APP_KEYS).unwrap_or_default();
        let server = mcp_server_of(&tool)
            .or_else(|| first_string(arguments, SERVER_KEYS))
            .unwrap_or_default();
        let read_only = looks_read_only(&tool, &command);
        Self {
            tool,
            command,
            path,
            app,
            server,
            arguments_text: arguments.to_string(),
            read_only,
        }
    }

    /// Everything this call can be matched by, in the order a rule reads it.
    fn names(&self) -> impl Iterator<Item = &str> {
        [
            self.tool.as_str(),
            self.command.as_str(),
            self.path.as_str(),
            self.app.as_str(),
            self.server.as_str(),
        ]
        .into_iter()
        .filter(|name| !name.is_empty())
    }

    /// The broadest scope an answer on this call can allow at once, most
    /// specific first: the command, then the folder, then the app, then the
    /// MCP server.
    fn broadest(&self) -> Option<(GrantKind, String)> {
        [
            (GrantKind::Command, self.value_for(GrantKind::Command)),
            (GrantKind::Dir, self.value_for(GrantKind::Dir)),
            (GrantKind::App, self.value_for(GrantKind::App)),
            (GrantKind::Server, self.value_for(GrantKind::Server)),
        ]
        .into_iter()
        .find_map(|(kind, value)| value.map(|value| (kind, value)))
    }

    /// The scope one kind of grant stands for on this call.
    fn value_for(&self, kind: GrantKind) -> Option<String> {
        let value = match kind {
            GrantKind::Dir => parent_of(&self.path)?,
            GrantKind::Command => first_word(&self.command)?,
            GrantKind::App => self.app.trim().to_owned(),
            GrantKind::Server => self.server.trim().to_owned(),
        };
        (!value.is_empty()).then_some(value)
    }
}

/// The argument names a command may arrive under.
const COMMAND_KEYS: [&str; 5] = ["command", "cmd", "script", "shell", "line"];

/// The argument names a file operation may arrive under.
const PATH_KEYS: [&str; 10] = [
    "path",
    "file",
    "file_path",
    "filename",
    "dir",
    "directory",
    "folder",
    "target",
    "destination",
    "src",
];

/// The argument names a screen operation's application may arrive under.
const APP_KEYS: [&str; 5] = ["app", "application", "app_name", "window", "program"];

/// The argument names an MCP server may arrive under.
const SERVER_KEYS: [&str; 3] = ["server", "mcp_server", "server_name"];

/// The words that make a tool read only.
const READ_WORDS: [&str; 17] = [
    "read",
    "list",
    "search",
    "get",
    "status",
    "screenshot",
    "inspect",
    "show",
    "describe",
    "query",
    "find",
    "view",
    "stat",
    "ping",
    "head",
    "lookup",
    "fetch",
];

/// The words that make a tool change something, however else it is named.
const WRITE_WORDS: [&str; 34] = [
    "write", "delete", "remove", "create", "update", "set", "run", "exec", "execute", "send",
    "post", "put", "upload", "move", "copy", "edit", "patch", "install", "spawn", "kill", "stop",
    "start", "submit", "pay", "purchase", "trash", "rename", "append", "save", "commit", "push",
    "clean", "apply", "mkdir",
];

/// The words a screen operation's tool is named with.
const UI_WORDS: [&str; 8] = [
    "computer", "click", "mouse", "keyboard", "screen", "window", "element", "button",
];

/// The words a screen operation presses when it sends, posts, pays or buys.
const UI_SUBMIT_WORDS: [&str; 6] = ["submit", "send", "post", "pay", "purchase", "checkout"];

/// The first value of the first argument name present.
fn first_string<const N: usize>(arguments: &Value, keys: [&str; N]) -> Option<String> {
    keys.iter()
        .find_map(|key| arguments.get(key).and_then(Value::as_str))
        .map(str::to_owned)
}

/// The first whitespace-separated word of a command line.
fn first_word(command: &str) -> Option<String> {
    command.split_whitespace().next().map(str::to_owned)
}

/// The folder a path sits in.
fn parent_of(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rfind(['/', '\\']) {
        Some(0) => Some(trimmed[..1].to_owned()),
        Some(at) => Some(trimmed[..at].to_owned()),
        None => None,
    }
}

/// Whether `path` sits in `dir` or below it, however the separators and the
/// case were written.
fn path_under(path: &str, dir: &str) -> bool {
    let path = path.trim().replace('\\', "/").to_lowercase();
    let dir = dir.trim().replace('\\', "/").to_lowercase();
    let dir = dir.trim_end_matches('/');
    if path.is_empty() || dir.is_empty() {
        return false;
    }
    path == dir || path.starts_with(&format!("{dir}/"))
}

/// The MCP server a `mcp_<server>__<tool>` tool name reaches.
fn mcp_server_of(tool: &str) -> Option<String> {
    let rest = tool.strip_prefix("mcp_")?;
    let (server, _) = rest.split_once("__")?;
    (!server.is_empty()).then(|| server.to_owned())
}

/// Whether a name or an argument pattern matches a text: `*` matches any run
/// of characters, and a bare name also names a word of it (`git` names
/// `git push`, `workspace` names `workspace.read`).
pub(crate) fn pattern_matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return true;
    }
    if text.is_empty() {
        return false;
    }
    if glob(pattern, text) {
        return true;
    }
    if pattern.contains('*') || !text.starts_with(pattern) {
        return false;
    }
    let rest = text.get(pattern.len()..).unwrap_or_default();
    rest.chars()
        .next()
        .is_some_and(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '.' | '-' | '_'))
}

/// The classic wildcard match, `*` matching any run of characters.
fn glob(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<usize> = None;
    let mut mark = 0;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            mark = t;
        } else if let Some(at) = star {
            p = at + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// The words a tool name is made of, split on separators and camel case.
fn words_of(tool: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    for character in tool.chars() {
        if character.is_ascii_alphanumeric() {
            if character.is_ascii_uppercase() && !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            word.push(character.to_ascii_lowercase());
        } else if !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Whether the call only reads: a reading verb and no changing one, and no
/// command line, which may do anything.
fn looks_read_only(tool: &str, command: &str) -> bool {
    if !command.trim().is_empty() {
        return false;
    }
    let words = words_of(tool);
    if words
        .iter()
        .any(|word| WRITE_WORDS.contains(&word.as_str()))
    {
        return false;
    }
    words.iter().any(|word| READ_WORDS.contains(&word.as_str()))
}

/// Whether the tool drives a screen, so pressing send in it sends something.
fn looks_like_ui(tool: &str) -> bool {
    words_of(tool)
        .iter()
        .any(|word| UI_WORDS.contains(&word.as_str()))
}

/// The escalation the call carries beyond the scope it is in.
pub(crate) fn escalation_of(shape: &CallShape, origin: WorkOrigin) -> Escalation {
    Escalation {
        external_send: sends_out(&shape.command),
        broad_delete: deletes_broadly(&shape.command),
        ui_submit: submits_from_ui(shape),
        proactive: origin == WorkOrigin::Proactive && !shape.read_only,
    }
}

/// Whether the command line sends something outside the machine.
fn sends_out(command: &str) -> bool {
    let lowered = command.to_lowercase();
    let tokens: Vec<&str> = lowered.split_whitespace().collect();
    if tokens.contains(&"--dry-run") {
        return false;
    }
    let Some((program, rest)) = tokens.split_first() else {
        return false;
    };
    match program.rsplit(['/', '\\']).next().unwrap_or(program) {
        "git" => rest.first() == Some(&"push"),
        "curl" => uploads_with_curl(rest),
        "scp" | "sendmail" | "mail" | "mutt" | "mailx" => true,
        "rsync" => rest.iter().any(|token| reaches_a_host(token)),
        "npm" | "yarn" | "pnpm" | "cargo" | "poetry" => rest.first() == Some(&"publish"),
        "gh" => is_gh_create(rest),
        _ => false,
    }
}

/// Whether a curl call uploads or writes over the network.
fn uploads_with_curl(rest: &[&str]) -> bool {
    for (index, token) in rest.iter().enumerate() {
        if matches!(*token, "-d" | "-f" | "-t")
            || token.starts_with("--data")
            || token.starts_with("--form")
            || token.starts_with("--upload-file")
        {
            return true;
        }
        if matches!(*token, "-x" | "--request")
            && rest
                .get(index + 1)
                .is_some_and(|method| matches!(*method, "post" | "put" | "patch" | "delete"))
        {
            return true;
        }
    }
    false
}

/// Whether one rsync argument names another machine (`host:path`).
fn reaches_a_host(token: &str) -> bool {
    let Some((host, _)) = token.split_once(':') else {
        return false;
    };
    host.len() > 1 && !host.contains(['/', '\\'])
}

/// Whether a `gh` call opens a pull request or an issue.
fn is_gh_create(rest: &[&str]) -> bool {
    let mut tokens = rest.iter();
    matches!(
        (tokens.next(), tokens.next()),
        (Some(&"pr") | Some(&"issue"), Some(&"create"))
    )
}

/// Whether the command line deletes a whole folder or a wildcard.
fn deletes_broadly(command: &str) -> bool {
    let lowered = command.to_lowercase();
    let tokens: Vec<&str> = lowered.split_whitespace().collect();
    let Some((program, rest)) = tokens.split_first() else {
        return false;
    };
    match program.rsplit(['/', '\\']).next().unwrap_or(program) {
        "rm" | "del" | "erase" => broad_rm(rest),
        "git" => is_git_wipe(rest),
        "remove-item" => rest.iter().any(|token| token.starts_with("-recurse")),
        "powershell" | "pwsh" => lowered.contains("remove-item") && lowered.contains("-recurse"),
        _ => false,
    }
}

/// Whether `rm` runs recursively and forcibly, or deletes a wildcard.
fn broad_rm(rest: &[&str]) -> bool {
    let mut recursive = false;
    let mut force = false;
    for token in rest {
        if !token.starts_with('-') {
            if token.contains('*') || token.contains('?') {
                return true;
            }
            continue;
        }
        if token.starts_with("--recursive") {
            recursive = true;
        } else if token.starts_with("--force") {
            force = true;
        } else {
            recursive |= token.contains('r');
            force |= token.contains('f');
        }
    }
    recursive && force
}

/// Whether a `git` call throws work away for good.
fn is_git_wipe(rest: &[&str]) -> bool {
    match rest.first() {
        Some(&"clean") => rest
            .iter()
            .any(|token| token.starts_with("-f") || *token == "--force"),
        Some(&"reset") => rest.contains(&"--hard"),
        _ => false,
    }
}

/// Whether the call presses send, post, pay or buy on a screen.
fn submits_from_ui(shape: &CallShape) -> bool {
    if !looks_like_ui(&shape.tool) {
        return false;
    }
    let text = shape.arguments_text.to_lowercase();
    UI_SUBMIT_WORDS.iter().any(|word| text.contains(word))
}

/// One button of a confirmation card.
fn choice(
    id: &str,
    label: LocalizedText,
    style: InteractionChoiceStyle,
    detail: Option<LocalizedText>,
) -> InteractionChoice {
    InteractionChoice {
        id: id.to_owned(),
        label,
        style,
        detail,
    }
}

/// The broad scope one answer may allow, and the detail line saying so.
fn broad_choice(shape: &CallShape) -> Option<(&'static str, LocalizedText)> {
    if let Some(folder) = shape.value_for(GrantKind::Dir) {
        return Some((
            "allow_dir",
            localized(
                &format!("この作業の間、{folder} の中をまとめて許可"),
                &format!("Allow everything in {folder} for this work"),
            ),
        ));
    }
    if let Some(command) = shape.value_for(GrantKind::Command) {
        return Some((
            "allow_cmd_prefix",
            localized(
                &format!("この作業の間、{command} で始まるコマンドをまとめて許可"),
                &format!("Allow commands starting with `{command}` for this work"),
            ),
        ));
    }
    if let Some(app) = shape.value_for(GrantKind::App) {
        return Some((
            "allow_app",
            localized(
                &format!("この作業の間、{app} の操作をまとめて許可"),
                &format!("Allow operating {app} for this work"),
            ),
        ));
    }
    shape.value_for(GrantKind::Server).map(|server| {
        (
            "allow_mcp_session",
            localized(
                &format!("この作業の間、MCP サーバー {server} の通常操作をまとめて許可"),
                &format!("Allow {server}'s ordinary calls for this work"),
            ),
        )
    })
}

/// The buttons a confirmation offers: once, a broad scope when one applies,
/// and no.
pub(crate) fn choices_for(shape: &CallShape) -> Vec<InteractionChoice> {
    let mut choices = vec![choice(
        "allow_once",
        localized("今回だけ許可", "Allow once"),
        InteractionChoiceStyle::Primary,
        None,
    )];
    if let Some((id, detail)) = broad_choice(shape) {
        let label = match id {
            "allow_dir" => localized("このフォルダーを許可", "Allow this folder"),
            "allow_cmd_prefix" => localized("このコマンドを許可", "Allow this command"),
            "allow_app" => localized("このアプリを許可", "Allow this app"),
            _ => localized("この MCP サーバーを許可", "Allow this MCP server"),
        };
        choices.push(choice(
            id,
            label,
            InteractionChoiceStyle::Secondary,
            Some(detail),
        ));
    }
    choices.push(choice(
        "deny",
        localized("今回は許可しない", "Do not allow this time"),
        InteractionChoiceStyle::Danger,
        None,
    ));
    choices
}

/// One confirmation of a given kind.
pub(crate) fn ask_with(
    shape: &CallShape,
    answerer: Answerer,
    reason: LocalizedText,
) -> BeforeToolVerdict {
    BeforeToolVerdict::Ask(AskRequest {
        reason,
        answerer,
        choices: choices_for(shape),
    })
}

/// The confirmation an escalated call asks the person for.
fn ask_user(shape: &CallShape, ja: &str, en: &str) -> BeforeToolVerdict {
    ask_with(shape, Answerer::User, localized(ja, en))
}

/// The refusal an explicit `deny` rule gives.
fn deny_by_rule(rule: &Rule) -> BeforeToolVerdict {
    BeforeToolVerdict::Deny {
        reason: format!("the approval rule `{}` denies this call", rule.label()),
    }
}

/// The confirmation an explicit `ask` rule asks the person for.
fn ask_by_rule(shape: &CallShape, rule: &Rule) -> BeforeToolVerdict {
    ask_user(
        shape,
        &format!("ルール `{}` により確認します。", rule.label()),
        &format!("The rule `{}` asks before this call runs.", rule.label()),
    )
}

/// The scope one chosen button stands for, when it is a broad one.
fn grant_for_choice(id: &str, shape: &CallShape) -> Option<(GrantKind, String, bool)> {
    let (kind, permanent) = match id {
        "allow_dir" => (GrantKind::Dir, false),
        "allow_cmd_prefix" => (GrantKind::Command, false),
        "allow_app" => (GrantKind::App, false),
        "allow_mcp_session" => (GrantKind::Server, false),
        "allow_always" => (shape.broadest()?.0, true),
        _ => return None,
    };
    let value = shape.value_for(kind)?;
    Some((kind, value, permanent))
}

/// What the answer to a confirmation settles, and the scopes it saves.
fn answered(
    settings: &Settings,
    context: &ToolApprovalContext,
    shape: &CallShape,
    answer: &ApprovalAnswer,
) -> (Vec<NewGrant>, BeforeToolVerdict) {
    let matched = settings.matched(shape);
    if let Some(rule) = matched.deny {
        return (Vec::new(), deny_by_rule(rule));
    }
    match answer.choice_id.as_deref() {
        Some("deny") => (
            Vec::new(),
            BeforeToolVerdict::Deny {
                reason: "the person denied this call".to_owned(),
            },
        ),
        Some(id) => {
            let grants = grant_for_choice(id, shape).map_or_default(|(kind, value, permanent)| {
                vec![NewGrant {
                    session: context.work_session_id.as_str().to_owned(),
                    kind,
                    value,
                    permanent,
                }]
            });
            (grants, BeforeToolVerdict::Allow)
        }
        None => (Vec::new(), BeforeToolVerdict::Allow),
    }
}

/// What the "allow everything" mode says: only explicit rules stop a call.
fn relaxed(shape: &CallShape, matched: &Matched<'_>) -> BeforeToolVerdict {
    if let Some(rule) = matched.deny {
        return deny_by_rule(rule);
    }
    match matched.ask {
        Some(rule) => ask_by_rule(shape, rule),
        None => BeforeToolVerdict::Allow,
    }
}

/// What the cautious mode says: reads pass, everything else asks the person.
fn cautious(
    input: &BeforeToolInput,
    shape: &CallShape,
    matched: &Matched<'_>,
) -> BeforeToolVerdict {
    if let Some(rule) = matched.deny {
        return deny_by_rule(rule);
    }
    let escalation = escalation_of(shape, input.context.origin);
    if shape.read_only && !escalation.any() {
        return BeforeToolVerdict::Allow;
    }
    ask_user(
        shape,
        "慎重モードでは、この操作の前に確認します。",
        "Cautious mode asks before this call runs.",
    )
}

/// The Auto-First stage: the person's rules, then the MCP presets, then the
/// calls that are never let through, then the scopes already allowed.
fn auto(
    plugin: &ApprovalPlugin,
    input: &BeforeToolInput,
    settings: &Settings,
    shape: &CallShape,
    matched: &Matched<'_>,
) -> Tail {
    if let Some(rule) = matched.deny {
        return Tail::Final(deny_by_rule(rule));
    }
    if let Some(rule) = matched.ask {
        return Tail::Final(ask_by_rule(shape, rule));
    }
    if matched.allow.is_some() {
        return Tail::Final(BeforeToolVerdict::Allow);
    }
    match settings.preset(shape) {
        Some(Preset::AllowAll) => return Tail::Final(BeforeToolVerdict::Allow),
        Some(Preset::Cautious) if !shape.read_only => {
            return Tail::Final(ask_user(
                shape,
                "この MCP サーバーは慎重に扱う設定です。",
                "This MCP server is set to ask first.",
            ));
        }
        Some(Preset::Auto | Preset::Cautious) | None => {}
    }
    let escalation = escalation_of(shape, input.context.origin);
    let external = escalation.external() || plugin.class_of(shape) == ToolClass::External;
    if escalation.any() || external {
        return Tail::Decide { external };
    }
    if shape.read_only || plugin.class_of(shape) == ToolClass::ReadOnly {
        return Tail::Final(BeforeToolVerdict::Allow);
    }
    if plugin.granted(input.context.work_session_id.as_str(), shape) {
        return Tail::Final(BeforeToolVerdict::Allow);
    }
    Tail::Decide { external }
}

/// The static stages' whole answer to one call.
fn plan(plugin: &ApprovalPlugin, input: &BeforeToolInput) -> Plan {
    let settings = plugin.settings();
    let shape = CallShape::of(&input.call);
    let (grants, tail) = match &input.context.answer {
        Some(answer) => {
            let (grants, verdict) = answered(&settings, &input.context, &shape, answer);
            (grants, Tail::Final(verdict))
        }
        None => {
            let matched = settings.matched(&shape);
            let tail = match settings.mode {
                Mode::AllowAll => Tail::Final(relaxed(&shape, &matched)),
                Mode::Cautious => Tail::Final(cautious(input, &shape, &matched)),
                Mode::Auto => auto(plugin, input, &settings, &shape, &matched),
            };
            (Vec::new(), tail)
        }
    };
    Plan {
        settings,
        grants,
        tail,
    }
}

/// The `before_tool` hook: settle the static stages, save whatever the answer
/// granted, and ask the decision model only when the fast stages could not.
pub(crate) async fn before_tool(
    plugin: &ApprovalPlugin,
    input: BeforeToolInput,
) -> anyhow::Result<BeforeToolVerdict> {
    let plan = plan(plugin, &input);
    for grant in &plan.grants {
        plugin.record_grant(grant).await;
    }
    match plan.tail {
        Tail::Final(verdict) => Ok(verdict),
        Tail::Decide { external } => Ok(decide(plugin, &input, &plan.settings, external).await),
    }
}

/// The settings screen's declaration of what this plugin accepts.
pub(crate) fn setting_fields() -> Vec<SettingField> {
    let mut mode = field("mode", "承認モード", "Approval mode", SettingType::Choice);
    mode.description = Some(localized(
        "普段は自動。慎重にすると変更のたびに確認し、全承認では明示したルール以外を通します。",
        "Auto by default; cautious asks on every change, allow all lets everything but an explicit rule through.",
    ));
    mode.choices = vec![
        SettingChoice {
            value: "auto".to_owned(),
            label: localized("自動（Auto-First）", "Auto (Auto-First)"),
            description: Some(localized(
                "静的ルール → Auto 判断 → 確認の 3 段で、確認を最小限にします。",
                "Static rules, then a decision model, then a confirmation.",
            )),
        },
        SettingChoice {
            value: "cautious".to_owned(),
            label: localized("慎重", "Cautious"),
            description: Some(localized(
                "変更・コマンド・外部送信のたびに本人へ確認します。",
                "Ask the person before every change, command or send.",
            )),
        },
        SettingChoice {
            value: "allow_all".to_owned(),
            label: localized("全承認", "Allow all"),
            description: Some(localized(
                "明示した deny / ask ルール以外をすべて通します。",
                "Let everything but an explicit deny or ask rule through.",
            )),
        },
    ];
    mode.default_value = Some(Value::from("auto"));

    let mut note = field(
        "policy_note",
        "判断ポリシー",
        "Policy note",
        SettingType::Text,
    );
    note.description = Some(localized(
        "Auto 判断に読ませる自然言語の方針（例：仕事のファイルは自由に触ってよい）。",
        "A natural-language policy the decision model reads.",
    ));
    note.default_value = Some(Value::from(""));

    let mut timeout = field(
        "decision_timeout_ms",
        "判定の待ち時間 (ms)",
        "Decision timeout (ms)",
        SettingType::Number,
    );
    timeout.description = Some(localized(
        "判定モデルを待つ時間。フックの制限時間より短く抑えます。",
        "How long the decision model is waited for, always inside the hook's limit.",
    ));
    timeout.default_value = Some(Value::from(DEFAULT_DECISION_TIMEOUT_MS));

    let mut rules = field("rules", "ルール", "Rules", SettingType::List);
    rules.description = Some(localized(
        "ツール名・コマンド・パス・MCP サーバーに当てる個別ルール。",
        "Explicit rules matched on the tool, command, path or MCP server.",
    ));
    rules.item_fields = vec![
        effect_field(),
        field("tool", "ツール", "Tool", SettingType::Text),
        field("pattern", "パターン", "Pattern", SettingType::Text),
        field("scope", "スコープ", "Scope", SettingType::Text),
    ];

    let mut presets = field(
        "mcp_presets",
        "MCP プリセット",
        "MCP presets",
        SettingType::List,
    );
    presets.description = Some(localized(
        "MCP サーバーごとの信頼度。",
        "How far each MCP server is trusted.",
    ));
    let mut preset = field("preset", "プリセット", "Preset", SettingType::Choice);
    preset.choices = vec![
        SettingChoice {
            value: "auto".to_owned(),
            label: localized("おまかせ", "Auto"),
            description: None,
        },
        SettingChoice {
            value: "allow_all".to_owned(),
            label: localized("すべて許可", "Allow all"),
            description: None,
        },
        SettingChoice {
            value: "cautious".to_owned(),
            label: localized("慎重", "Cautious"),
            description: None,
        },
    ];
    presets.item_fields = vec![
        field("server", "サーバー", "Server", SettingType::Text),
        preset,
    ];

    vec![mode, note, timeout, rules, presets]
}

/// The `effect` choice of one rule.
fn effect_field() -> SettingField {
    let mut effect = field("effect", "効果", "Effect", SettingType::Choice);
    effect.choices = vec![
        SettingChoice {
            value: "allow".to_owned(),
            label: localized("許可", "Allow"),
            description: None,
        },
        SettingChoice {
            value: "ask".to_owned(),
            label: localized("確認", "Ask"),
            description: None,
        },
        SettingChoice {
            value: "deny".to_owned(),
            label: localized("禁止", "Deny"),
            description: None,
        },
    ];
    effect
}

/// One declared setting, with nothing but its key, its label and its type.
fn field(key: &str, ja: &str, en: &str, kind: SettingType) -> SettingField {
    SettingField {
        key: key.to_owned(),
        label: localized(ja, en),
        description: None,
        kind,
        required: false,
        choices: Vec::new(),
        default_value: None,
        fields: Vec::new(),
        item_fields: Vec::new(),
    }
}

impl ApprovalPlugin {
    /// Whether a scope the person allowed covers this call.
    pub(crate) fn granted(&self, session: &str, shape: &CallShape) -> bool {
        self.grants.read().allows(session, shape)
    }

    /// Saves one scope: in memory at once, and in the plugin's KV too when it
    /// outlives the work session.
    pub(crate) async fn record_grant(&self, grant: &NewGrant) {
        let inserted =
            self.grants
                .write()
                .insert(&grant.session, grant.kind, &grant.value, grant.permanent);
        if !grant.permanent || !inserted {
            return;
        }
        let Some(context) = self.host() else {
            return;
        };
        let key = format!("{GRANT_PREFIX}{}/{}", grant.kind.key(), grant.value);
        let value = serde_json::json!({
            "kind": grant.kind.key(),
            "value": grant.value,
            "created_at": jiff::Timestamp::now().to_string(),
        });
        if let Err(error) = context.storage_set(&key, value, DataClass::Settings).await {
            tracing::warn!(%error, "an approval grant could not be saved");
        }
    }

    /// Loads the grants that outlive a work session.
    pub(crate) async fn load_grants(&self) {
        let Some(context) = self.host() else {
            return;
        };
        let keys = match context.storage_list(Some(GRANT_PREFIX)).await {
            Ok(keys) => keys,
            Err(error) => {
                tracing::warn!(%error, "the saved approval grants could not be listed");
                return;
            }
        };
        for key in keys {
            let Some(rest) = key.strip_prefix(GRANT_PREFIX) else {
                continue;
            };
            let Some((kind, value)) = rest.split_once('/') else {
                continue;
            };
            let Some(kind) = GrantKind::parse(kind) else {
                continue;
            };
            self.grants.write().insert("", kind, value, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wildcard_names_a_word_or_a_range() {
        assert!(pattern_matches("", "anything"));
        assert!(pattern_matches("git *", "git push origin main"));
        assert!(pattern_matches("git", "git push"));
        assert!(!pattern_matches("git", "gitu"));
        assert!(pattern_matches("workspace.write", "workspace.write"));
        assert!(pattern_matches("workspace", "workspace.write"));
        assert!(pattern_matches("*publish", "cargo publish"));
        assert!(!pattern_matches("cargo publish", "cargo build"));
        assert!(pattern_matches("mcp_github__*", "mcp_github__create_issue"));
    }

    #[test]
    fn a_folder_scope_covers_what_sits_below_it() {
        assert!(path_under("/home/u/ene/a.txt", "/home/u/ene"));
        assert!(path_under("/home/u/ene/deep/a.txt", "/home/u/ene/"));
        assert!(path_under("C:\\Users\\u\\ene\\a.txt", "c:\\users\\u\\ene"));
        assert!(!path_under("/home/u/elsewhere/a.txt", "/home/u/ene"));
        assert!(
            !path_under("/home/u/energy/a.txt", "/home/u/ene"),
            "a shared prefix is not a folder"
        );
    }

    #[test]
    fn a_folder_is_the_parent_a_file_sits_in() {
        assert_eq!(
            parent_of("/home/u/ene/a.txt").as_deref(),
            Some("/home/u/ene")
        );
        assert_eq!(parent_of("/a.txt").as_deref(), Some("/"));
        assert_eq!(parent_of("a.txt"), None);
        assert_eq!(parent_of("  "), None);
    }

    #[test]
    fn words_split_separators_and_camel_case() {
        assert_eq!(words_of("workspace.read"), vec!["workspace", "read"]);
        assert_eq!(
            words_of("mcp_github__list_issues"),
            vec!["mcp", "github", "list", "issues"]
        );
        assert_eq!(words_of("readFile"), vec!["read", "file"]);
    }

    #[test]
    fn a_reading_tool_passes_and_a_changing_one_does_not() {
        assert!(looks_read_only("workspace.read", ""));
        assert!(looks_read_only("search", ""));
        assert!(looks_read_only("status", ""));
        assert!(!looks_read_only("workspace.write", ""));
        assert!(!looks_read_only("shell", "ls -la"));
        assert!(
            !looks_read_only("memory.list_and_delete", ""),
            "one changing word is enough"
        );
    }

    #[test]
    fn the_sending_commands_are_recognized() {
        for command in [
            "git push origin main",
            "curl -d @file https://example.com",
            "curl --data-binary @x https://example.com",
            "curl -F file=@a.png https://example.com",
            "curl -T a.txt https://example.com",
            "curl -X POST https://example.com",
            "curl --request delete https://example.com/x",
            "scp a.txt host:/tmp",
            "rsync -av a.txt host:/tmp",
            "npm publish",
            "cargo publish",
            "gh pr create --fill",
            "gh issue create --title x",
            "sendmail -t < mail.txt",
            "mail -s hi someone",
            "/usr/bin/git push",
        ] {
            assert!(sends_out(command), "{command}");
        }
        for command in [
            "git status",
            "git push --dry-run",
            "curl https://example.com",
            "rsync -av a.txt /tmp/",
            "npm install",
            "cargo build",
            "gh pr list",
            "ls -la",
        ] {
            assert!(!sends_out(command), "{command}");
        }
    }

    #[test]
    fn the_broad_deletes_are_recognized() {
        for command in [
            "rm -rf build",
            "rm -fr build",
            "rm -r -f build",
            "rm *",
            "git clean -fdx",
            "git reset --hard origin/main",
            "remove-item -recurse -force .\\build",
            "powershell -c Remove-Item -Recurse ./build",
        ] {
            assert!(deletes_broadly(command), "{command}");
        }
        for command in [
            "rm a.txt",
            "rm -r build",
            "git clean -n",
            "git reset --soft HEAD~1",
        ] {
            assert!(!deletes_broadly(command), "{command}");
        }
    }

    #[test]
    fn pressing_send_in_a_screen_operation_is_recognized() {
        let call = FrozenCall::new(
            ene_domain::safety::CallTarget::Core,
            "computer.click".to_owned(),
            serde_json::json!({"app": "Mail", "label": "Send"}),
            ene_domain::safety::CallScope::DialogueTurn {
                turn_id: ene_domain::id::TurnId::new_uuid(),
            },
        );
        let shape = CallShape::of(&call);
        assert!(submits_from_ui(&shape));

        let reading = FrozenCall::new(
            ene_domain::safety::CallTarget::Core,
            "workspace.read".to_owned(),
            serde_json::json!({"path": "/home/u/ene/send.txt"}),
            ene_domain::safety::CallScope::DialogueTurn {
                turn_id: ene_domain::id::TurnId::new_uuid(),
            },
        );
        assert!(
            !submits_from_ui(&CallShape::of(&reading)),
            "a file tool is not a screen operation"
        );
    }

    #[test]
    fn a_rule_matches_whatever_the_call_names() {
        let call = FrozenCall::new(
            ene_domain::safety::CallTarget::Core,
            "shell".to_owned(),
            serde_json::json!({"command": "git push origin main", "path": "/home/u/ene/a.txt"}),
            ene_domain::safety::CallScope::DialogueTurn {
                turn_id: ene_domain::id::TurnId::new_uuid(),
            },
        );
        let shape = CallShape::of(&call);
        let rule = |tool: &str, pattern: &str| Rule {
            effect: Effect::Allow,
            tool: tool.to_owned(),
            pattern: pattern.to_owned(),
            scope: String::new(),
        };
        assert!(rule("git push *", "").matches(&shape));
        assert!(rule("shell", "git push *").matches(&shape));
        assert!(
            Rule {
                scope: "/home/u/ene".to_owned(),
                ..rule("shell", "")
            }
            .matches(&shape)
        );
        assert!(!rule("workspace.write", "").matches(&shape));
        assert!(!rule("shell", "npm *").matches(&shape));
    }

    #[test]
    fn the_settings_bound_the_decision_time() {
        let settings = Settings::from_map(
            &serde_json::json!({"decision_timeout_ms": 60_000})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        assert!(
            settings.decision_timeout_ms < u64::from(BEFORE_TOOL_TIMEOUT_MS),
            "the model never outlives the hook"
        );
        let settings = Settings::from_map(
            &serde_json::json!({"decision_timeout_ms": 1})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        assert_eq!(settings.decision_timeout_ms, MIN_DECISION_TIMEOUT_MS);
    }

    #[test]
    fn an_unreadable_rule_is_dropped_not_fatal() {
        let settings = Settings::from_map(
            &serde_json::json!({
                "mode": "cautious",
                "rules": [
                    {"effect": "deny", "tool": "shell", "pattern": "git push *"},
                    {"effect": "sometimes", "tool": "x"},
                    "not a rule"
                ],
                "mcp_presets": [{"server": "github", "preset": "allow_all"}]
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
        );
        assert_eq!(settings.mode, Mode::Cautious);
        assert_eq!(settings.rules.len(), 1);
        assert_eq!(settings.presets.get("github"), Some(&Preset::AllowAll));
    }
}
