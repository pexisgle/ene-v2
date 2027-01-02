//! The person's own settings: the mode, the policy note the decision model
//! reads, the explicit rules, and how far each MCP server is trusted.

use std::collections::BTreeMap;

use ene_domain::settings::{SettingChoice, SettingField, SettingType};
use ene_domain::types::LocalizedText;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::BEFORE_TOOL_TIMEOUT_MS;
use crate::inspect::shape::{Shape, path_under};
use crate::policy::decision::ToolClass;

pub(crate) const DEFAULT_DECISION_TIMEOUT_MS: u64 = 10_000;

const MIN_DECISION_TIMEOUT_MS: u64 = 500;

const MAX_DECISION_TIMEOUT_MS: u64 = BEFORE_TOOL_TIMEOUT_MS as u64 - 1_000;

#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub(crate) mode: Mode,
    pub(crate) policy_note: String,
    pub(crate) decision_timeout_ms: u64,
    rules: Vec<Rule>,
    presets: BTreeMap<String, Preset>,
    classes: BTreeMap<String, ToolClass>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            policy_note: String::new(),
            decision_timeout_ms: DEFAULT_DECISION_TIMEOUT_MS,
            rules: Vec::new(),
            presets: BTreeMap::new(),
            classes: BTreeMap::new(),
        }
    }
}

impl Settings {
    pub(crate) fn from_map(values: &Map<String, Value>) -> Self {
        let mut settings = Self::default();
        if let Some(mode) = read(values, "mode") {
            settings.mode = mode;
        }
        if let Some(note) = read(values, "policy_note") {
            settings.policy_note = note;
        }
        if let Some(timeout) = read::<u64>(values, "decision_timeout_ms") {
            settings.decision_timeout_ms =
                timeout.clamp(MIN_DECISION_TIMEOUT_MS, MAX_DECISION_TIMEOUT_MS);
        }
        settings.rules = items(values.get("rules"), "rule");
        settings.presets = items::<StoredPreset>(values.get("mcp_presets"), "MCP preset")
            .into_iter()
            .map(|preset| (preset.server, preset.preset))
            .collect();
        settings.classes = items::<StoredClass>(values.get("mcp_tools"), "MCP tool class")
            .into_iter()
            .map(|class| (class_key(&class.server, &class.tool), class.class))
            .collect();
        settings
    }

    pub(crate) fn matched(&self, shape: &Shape) -> Matched<'_> {
        let mut matched = Matched::default();
        for rule in &self.rules {
            if !rule.matches(shape) {
                continue;
            }
            match rule.effect {
                Effect::Allow => matched.allow.push(rule),
                Effect::Ask => matched.ask = matched.ask.or(Some(rule)),
                Effect::Deny => matched.deny = matched.deny.or(Some(rule)),
            }
        }
        matched
    }

    /// The preset of the MCP server this call reaches, when the person set one.
    /// Only a call whose tool name carries the server reads a preset: a server
    /// an argument merely mentions is no reason to trust the call.
    pub(crate) fn preset(&self, shape: &Shape) -> Option<Preset> {
        if !shape.names_its_server() {
            return None;
        }
        self.presets.get(&shape.server).copied()
    }

    pub(crate) fn class_override(&self, shape: &Shape) -> Option<ToolClass> {
        let key = class_key(
            &shape.server,
            crate::inspect::shape::bare_tool(&shape.server, &shape.tool),
        );
        self.classes.get(&key).copied()
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Auto,
    Cautious,
    AllowAll,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Preset {
    Auto,
    AllowAll,
    Cautious,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Effect {
    Allow,
    Ask,
    Deny,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct Rule {
    pub(crate) effect: Effect,
    #[serde(default)]
    pub(crate) tool: String,
    #[serde(default)]
    pub(crate) pattern: String,
    #[serde(default)]
    pub(crate) scope: String,
}

impl Rule {
    pub(crate) fn label(&self) -> String {
        let tool = self.tool.trim();
        let pattern = self.pattern.trim();
        match (tool.is_empty(), pattern.is_empty()) {
            (false, false) => format!("{tool} on {pattern}"),
            (false, true) => tool.to_owned(),
            (true, false) => pattern.to_owned(),
            (true, true) => "*".to_owned(),
        }
    }

    /// Whether this rule speaks about the call. Each field reads its own
    /// dimension of the call, so a command pattern never stands for a tool name
    /// and a folder scope never stands for a command:
    ///
    /// - `tool` matches the tool name,
    /// - `pattern` matches the command, the app or the MCP server (a path when
    ///   the call names none of them),
    /// - `scope` matches a path below it, or the MCP server.
    pub(crate) fn matches(&self, shape: &Shape) -> bool {
        let tool = self.tool.trim();
        if !tool.is_empty() && !pattern_matches(tool, &shape.tool) {
            return false;
        }
        let pattern = self.pattern.trim();
        if !pattern.is_empty() && !pattern_matches(pattern, shape.pattern_target()) {
            return false;
        }
        let scope = self.scope.trim();
        if scope.is_empty() {
            return true;
        }
        shape
            .paths
            .iter()
            .any(|path| path_under(path, scope) || pattern_matches(scope, path))
            || (!shape.server.is_empty() && pattern_matches(scope, &shape.server))
    }

    pub(crate) fn names_the_tool(&self, tool: &str) -> bool {
        let named = self.tool.trim();
        !named.contains('*') && named.eq_ignore_ascii_case(tool)
    }

    pub(crate) fn carries(&self, text: &str) -> bool {
        let text = text.trim();
        !text.is_empty() && self.pattern.to_lowercase().contains(&text.to_lowercase())
    }

    pub(crate) fn names_the_text(&self, text: &str) -> bool {
        let pattern = self.pattern.trim();
        !pattern.is_empty() && !pattern.contains('*') && pattern == text.trim()
    }
}

/// The explicit rules that matched. One `ask` or `deny` settles the call, while
/// every `allow` counts: a broad one never hides the one that names a send.
#[derive(Default)]
pub(crate) struct Matched<'a> {
    pub(crate) allow: Vec<&'a Rule>,
    pub(crate) ask: Option<&'a Rule>,
    pub(crate) deny: Option<&'a Rule>,
}

#[derive(Debug, Deserialize)]
struct StoredPreset {
    server: String,
    preset: Preset,
}

#[derive(Debug, Deserialize)]
struct StoredClass {
    server: String,
    tool: String,
    class: ToolClass,
}

fn class_key(server: &str, tool: &str) -> String {
    format!("{}/{tool}", server.trim().to_lowercase())
}

fn read<T: DeserializeOwned>(values: &Map<String, Value>, key: &str) -> Option<T> {
    let value = values.get(key)?;
    match serde_json::from_value(value.clone()) {
        Ok(item) => Some(item),
        Err(error) => {
            tracing::warn!(%error, key, "an unreadable approval setting was ignored");
            None
        }
    }
}

fn items<T: DeserializeOwned>(value: Option<&Value>, what: &str) -> Vec<T> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match serde_json::from_value(item.clone()) {
            Ok(read) => Some(read),
            Err(error) => {
                tracing::warn!(%error, what, "an unreadable approval setting was ignored");
                None
            }
        })
        .collect()
}

/// Whether a name or an argument pattern matches a text: `*` matches any run of
/// characters, and a bare name also names a word of it (`git` names `git push`,
/// `workspace` names `workspace.read`).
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
    text.get(pattern.len()..)
        .unwrap_or_default()
        .chars()
        .next()
        .is_some_and(|character| {
            character.is_whitespace() || matches!(character, '/' | '\\' | '.' | '-' | '_')
        })
}

/// Whether a `*` pattern matches a whole text, delegated to the `glob` crate
/// with its default options (`case_sensitive: true`,
/// `require_literal_separator: false`, so `*` also crosses `/` and `\\`).
/// A pattern the crate cannot compile — an unbalanced `[` in a literal path
/// or command, a `**` that is not a whole path component — falls back to an
/// exact comparison, so a literal never panics the matcher.
fn glob(pattern: &str, text: &str) -> bool {
    match glob::Pattern::new(pattern) {
        Ok(compiled) => compiled.matches_with(text, glob::MatchOptions::new()),
        Err(_) => pattern == text,
    }
}

pub(crate) fn setting_fields() -> Vec<SettingField> {
    vec![
        field("mode", SettingType::Choice, "承認モード", "Approval mode")
            .with_description(text(
                "普段は自動。慎重にすると変更のたびに確認し、全承認では明示したルール以外を通します。",
                "Auto by default; cautious asks on every change, allow all lets everything but an explicit rule through.",
            ))
            .with_choices(vec![
                described("auto", "自動（Auto-First）", "Auto (Auto-First)",
                    "静的ルール → Auto 判断 → 確認の 3 段で、確認を最小限にします。",
                    "Static rules, then a decision model, then a confirmation."),
                described("cautious", "慎重", "Cautious",
                    "変更・コマンド・外部送信のたびに本人へ確認します。",
                    "Ask the person before every change, command or send."),
                described("allow_all", "全承認", "Allow all",
                    "明示した deny / ask ルール以外をすべて通します。",
                    "Let everything but an explicit deny or ask rule through."),
            ])
            .with_default(Value::from("auto")),
        field("policy_note", SettingType::Text, "判断ポリシー", "Policy note")
            .with_description(text(
                "Auto 判断に読ませる自然言語の方針（例：仕事のファイルは自由に触ってよい）。",
                "A natural-language policy the decision model reads.",
            ))
            .with_default(Value::from("")),
        field("decision_timeout_ms", SettingType::Number, "判定の待ち時間 (ms)", "Decision timeout (ms)")
            .with_description(text(
                "判定モデルを待つ時間。フックの制限時間より短く抑えます。",
                "How long the decision model is waited for, always inside the hook's limit.",
            ))
            .with_default(Value::from(DEFAULT_DECISION_TIMEOUT_MS)),
        field("rules", SettingType::List, "ルール", "Rules")
            .with_description(text(
                "ツール名・コマンド・パス・MCP サーバーに当てる個別ルール。",
                "Explicit rules matched on the tool, command, path or MCP server.",
            ))
            .with_item_fields(vec![
                field("effect", SettingType::Choice, "効果", "Effect").with_choices(choosing(&[
                    ("allow", "許可", "Allow"),
                    ("ask", "確認", "Ask"),
                    ("deny", "禁止", "Deny"),
                ])),
                field("tool", SettingType::Text, "ツール", "Tool"),
                field("pattern", SettingType::Text, "パターン", "Pattern"),
                field("scope", SettingType::Text, "スコープ", "Scope"),
            ]),
        field("mcp_presets", SettingType::List, "MCP プリセット", "MCP presets")
            .with_description(text(
                "MCP サーバーごとの信頼度。",
                "How far each MCP server is trusted.",
            ))
            .with_item_fields(vec![
                field("server", SettingType::Text, "サーバー", "Server"),
                field("preset", SettingType::Choice, "プリセット", "Preset").with_choices(choosing(&[
                    ("auto", "おまかせ", "Auto"),
                    ("allow_all", "すべて許可", "Allow all"),
                    ("cautious", "慎重", "Cautious"),
                ])),
            ]),
        field("mcp_tools", SettingType::List, "MCP ツールの区分", "MCP tool classes")
            .with_description(text(
                "サーバーのツールごとの危険度。アノテーションと自動分類より優先します。",
                "The class of one server's tool, overriding the annotations and the classification.",
            ))
            .with_item_fields(vec![
                field("server", SettingType::Text, "サーバー", "Server"),
                field("tool", SettingType::Text, "ツール", "Tool"),
                field("class", SettingType::Choice, "区分", "Class").with_choices(choosing(&[
                    ("read_only", "読み取り", "Read only"),
                    ("mutating", "通常の変更", "Mutating"),
                    ("external", "外部送信・破壊", "External"),
                ])),
            ]),
    ]
}

fn text(ja: &str, en: &str) -> LocalizedText {
    LocalizedText::ja_en(ja, en)
}

fn field(key: &str, kind: SettingType, ja: &str, en: &str) -> SettingField {
    SettingField::new(key, kind, text(ja, en))
}

fn choosing(values: &[(&str, &str, &str)]) -> Vec<SettingChoice> {
    values
        .iter()
        .map(|(value, ja, en)| SettingChoice {
            value: (*value).to_owned(),
            label: text(ja, en),
            description: None,
        })
        .collect()
}

fn described(value: &str, ja: &str, en: &str, ja_note: &str, en_note: &str) -> SettingChoice {
    SettingChoice {
        value: value.to_owned(),
        label: text(ja, en),
        description: Some(text(ja_note, en_note)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_decision_time_stays_inside_the_hook() {
        for (asked, given) in [
            (60_000, MAX_DECISION_TIMEOUT_MS),
            (1, MIN_DECISION_TIMEOUT_MS),
            (5_000, 5_000),
        ] {
            let values = json!({ "decision_timeout_ms": asked });
            let settings = Settings::from_map(&values.as_object().cloned().unwrap_or_default());
            assert_eq!(settings.decision_timeout_ms, given, "asked {asked}");
        }
        assert!(MAX_DECISION_TIMEOUT_MS < u64::from(BEFORE_TOOL_TIMEOUT_MS));
    }

    #[test]
    fn patterns_match_wildcards_and_bare_prefixes() {
        // `*` matches any run of characters, across separators too.
        assert!(pattern_matches("git *", "git push"));
        assert!(pattern_matches("git*", "git"));
        assert!(pattern_matches("*", "anything at all"));
        assert!(pattern_matches("workspace.*", "workspace.read"));
        assert!(pattern_matches("C:\\Users\\*", "C:\\Users\\ene\\note.txt"));
        assert!(!pattern_matches("git *", "ls"));
        assert!(!pattern_matches("workspace.*", "other.read"));
        // A bare name also names a word of the text, on a word boundary.
        assert!(pattern_matches("git", "git push"));
        assert!(pattern_matches("git", "git"));
        assert!(pattern_matches("workspace", "workspace.read"));
        assert!(pattern_matches("workspace", "workspace/read"));
        assert!(!pattern_matches("git", "github"));
        assert!(!pattern_matches("git", "legit"));
        // An empty pattern matches everything, an empty text nothing.
        assert!(pattern_matches("", "anything"));
        assert!(!pattern_matches("git", ""));
    }

    #[test]
    fn an_invalid_pattern_falls_back_to_an_exact_comparison() {
        // An unbalanced `[` cannot compile, so the pattern stays a literal.
        assert!(pattern_matches("foo[bar", "foo[bar"));
        assert!(!pattern_matches("foo[bar", "foo[barbaz"));
        assert!(!pattern_matches("foo[bar*", "foo[barbaz"));
        // A `**` that is not a whole path component cannot compile either.
        assert!(pattern_matches("foo**bar", "foo**bar"));
        assert!(!pattern_matches("foo**bar", "fooxbar"));
    }
}
