//! The person's own settings: the mode, the policy note the decision model
//! reads, the explicit rules, and how far each MCP server is trusted.
//!
//! A bad entry is dropped and logged instead of losing the whole settings
//! screen, so one unreadable rule never turns the gate off.
//! ([work](docs/design/work.md) 3-2, [plugins](docs/design/plugins.md) 3-6)

use std::collections::BTreeMap;

use ene_domain::settings::{SettingChoice, SettingField, SettingType};
use ene_domain::types::LocalizedText;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::BEFORE_TOOL_TIMEOUT_MS;
use crate::decision::ToolClass;
use crate::shape::{Shape, path_under};

/// The default time the decision model is given, inside the hook's own limit.
pub(crate) const DEFAULT_DECISION_TIMEOUT_MS: u64 = 10_000;

/// The shortest time a decision model is given.
const MIN_DECISION_TIMEOUT_MS: u64 = 500;

/// The longest time a decision model is given: the hook's own limit, less a
/// second for saving a grant and answering the kernel.
const MAX_DECISION_TIMEOUT_MS: u64 = BEFORE_TOOL_TIMEOUT_MS as u64 - 1_000;

/// How the plugin judges a call: the mode, the policy note, the person's rules,
/// the MCP presets and the classes the person set by hand.
#[derive(Clone, Debug, PartialEq, Eq)]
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
            mode: Mode::Auto,
            policy_note: String::new(),
            decision_timeout_ms: DEFAULT_DECISION_TIMEOUT_MS,
            rules: Vec::new(),
            presets: BTreeMap::new(),
            classes: BTreeMap::new(),
        }
    }
}

impl Settings {
    /// The settings as the host handed them.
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
        settings.classes = classes_from(values.get("mcp_tools"));
        settings
    }

    /// The rules that speak about this call.
    pub(crate) fn matched(&self, shape: &Shape) -> Matched<'_> {
        let mut matched = Matched::default();
        for rule in &self.rules {
            if rule.matches(shape) {
                matched.record(rule);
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

    /// The class the person set by hand for one MCP tool, which overrides both
    /// the annotations and the classification.
    pub(crate) fn class_override(&self, shape: &Shape) -> Option<ToolClass> {
        let key = class_key(
            &shape.server,
            crate::shape::bare_tool(&shape.server, &shape.tool),
        );
        self.classes.get(&key).copied()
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
    /// The mode a setting names.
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
    /// The default: reads pass, changes are screened, sends and irreversible
    /// deletes are asked about.
    Auto,
    /// The whole server is trusted.
    AllowAll,
    /// Every change and send asks first.
    Cautious,
}

impl Preset {
    /// The preset a setting names.
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "auto" => Some(Self::Auto),
            "allow_all" => Some(Self::AllowAll),
            "cautious" => Some(Self::Cautious),
            _ => None,
        }
    }
}

/// What an explicit rule says about a matching call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Effect {
    Allow,
    Ask,
    Deny,
}

impl Effect {
    /// The effect a setting names.
    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "allow" => Some(Self::Allow),
            "ask" => Some(Self::Ask),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

/// One explicit rule the person saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rule {
    pub(crate) effect: Effect,
    pub(crate) tool: String,
    pub(crate) pattern: String,
    pub(crate) scope: String,
}

impl Rule {
    /// What the rule says in a reason line.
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

    /// Whether the rule's `tool` names this tool exactly, with no wildcard.
    pub(crate) fn names_the_tool(&self, tool: &str) -> bool {
        let named = self.tool.trim();
        !named.contains('*') && named.eq_ignore_ascii_case(tool)
    }

    /// Whether the rule's `pattern` carries this text, as a UI rule must carry
    /// the label of the control it presses.
    pub(crate) fn carries(&self, text: &str) -> bool {
        let text = text.trim();
        !text.is_empty() && self.pattern.to_lowercase().contains(&text.to_lowercase())
    }

    /// Whether the rule's pattern is this whole text and nothing else, with no
    /// wildcard: the one rule that settles a command nothing else can read.
    pub(crate) fn names_the_text(&self, text: &str) -> bool {
        let pattern = self.pattern.trim();
        !pattern.is_empty() && !pattern.contains('*') && pattern == text.trim()
    }
}

/// The explicit rules that matched. One `ask` or `deny` settles the call, while
/// every `allow` counts: a broad one never hides the one that names a send.
#[derive(Clone, Debug, Default)]
pub(crate) struct Matched<'a> {
    pub(crate) allow: Vec<&'a Rule>,
    pub(crate) ask: Option<&'a Rule>,
    pub(crate) deny: Option<&'a Rule>,
}

impl<'a> Matched<'a> {
    /// Keeps one rule that matched.
    fn record(&mut self, rule: &'a Rule) {
        match rule.effect {
            Effect::Allow => self.allow.push(rule),
            Effect::Ask => {
                self.ask.get_or_insert(rule);
            }
            Effect::Deny => {
                self.deny.get_or_insert(rule);
            }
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

/// One hand-set MCP tool class as the person typed it.
#[derive(Debug, Deserialize)]
struct RawClass {
    server: String,
    tool: String,
    class: String,
}

/// The key one hand-set class is kept under.
fn class_key(server: &str, tool: &str) -> String {
    format!("{}/{tool}", server.trim().to_lowercase())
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

/// The classes the person set by hand, each one dropped when it cannot be read.
fn classes_from(value: Option<&Value>) -> BTreeMap<String, ToolClass> {
    let Some(items) = value.and_then(Value::as_array) else {
        return BTreeMap::new();
    };
    let mut classes = BTreeMap::new();
    for item in items {
        let Ok(raw) = serde_json::from_value::<RawClass>(item.clone()) else {
            tracing::warn!("an unreadable MCP tool class was ignored");
            continue;
        };
        match ToolClass::parse(&raw.class) {
            Some(class) => {
                classes.insert(class_key(&raw.server, &raw.tool), class);
            }
            None => tracing::warn!(class = raw.class, "an unknown MCP tool class was ignored"),
        }
    }
    classes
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

/// The settings screen's declaration of what this plugin accepts.
pub(crate) fn setting_fields() -> Vec<SettingField> {
    vec![
        field("mode", SettingType::Choice, "承認モード", "Approval mode")
            .with_description(text(
                "普段は自動。慎重にすると変更のたびに確認し、全承認では明示したルール以外を通します。",
                "Auto by default; cautious asks on every change, allow all lets everything but an explicit rule through.",
            ))
            .with_choices(vec![
                described(
                    "auto",
                    "自動（Auto-First）",
                    "Auto (Auto-First)",
                    "静的ルール → Auto 判断 → 確認の 3 段で、確認を最小限にします。",
                    "Static rules, then a decision model, then a confirmation.",
                ),
                described(
                    "cautious",
                    "慎重",
                    "Cautious",
                    "変更・コマンド・外部送信のたびに本人へ確認します。",
                    "Ask the person before every change, command or send.",
                ),
                described(
                    "allow_all",
                    "全承認",
                    "Allow all",
                    "明示した deny / ask ルール以外をすべて通します。",
                    "Let everything but an explicit deny or ask rule through.",
                ),
            ])
            .with_default(Value::from("auto")),
        field(
            "policy_note",
            SettingType::Text,
            "判断ポリシー",
            "Policy note",
        )
        .with_description(text(
            "Auto 判断に読ませる自然言語の方針（例：仕事のファイルは自由に触ってよい）。",
            "A natural-language policy the decision model reads.",
        ))
        .with_default(Value::from("")),
        field(
            "decision_timeout_ms",
            SettingType::Number,
            "判定の待ち時間 (ms)",
            "Decision timeout (ms)",
        )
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
        field(
            "mcp_presets",
            SettingType::List,
            "MCP プリセット",
            "MCP presets",
        )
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
        field(
            "mcp_tools",
            SettingType::List,
            "MCP ツールの区分",
            "MCP tool classes",
        )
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

/// One text in Japanese and English.
fn text(ja: &str, en: &str) -> LocalizedText {
    LocalizedText::ja_en(ja, en)
}

/// One declared setting of `kind`, with its label in both locales.
fn field(key: &str, kind: SettingType, ja: &str, en: &str) -> SettingField {
    SettingField::new(key, kind, text(ja, en))
}

/// The choices a `choice` setting offers, with no description of their own.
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

/// One choice of a setting, explained under its label.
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

    fn settings_of(value: &Value) -> Settings {
        Settings::from_map(&value.as_object().cloned().unwrap_or_default())
    }

    #[test]
    fn a_wildcard_names_a_word_or_a_range() {
        assert!(pattern_matches("", "anything"));
        assert!(pattern_matches("git *", "git push origin main"));
        assert!(pattern_matches("git", "git push"));
        assert!(!pattern_matches("git", "gitu"));
        assert!(pattern_matches("workspace.write", "workspace.write"));
        assert!(pattern_matches("*publish", "cargo publish"));
        assert!(!pattern_matches("cargo publish", "cargo build"));
        assert!(pattern_matches("mcp_github__*", "mcp_github__create_issue"));
    }

    #[test]
    fn an_unreadable_rule_is_dropped_not_fatal() {
        let settings = settings_of(&serde_json::json!({
            "mode": "cautious",
            "rules": [
                {"effect": "deny", "tool": "shell", "pattern": "git push *"},
                {"effect": "sometimes", "tool": "x"},
                "not a rule"
            ],
            "mcp_presets": [{"server": "github", "preset": "allow_all"}],
            "mcp_tools": [
                {"server": "Mail", "tool": "send", "class": "external"},
                {"server": "Mail", "tool": "send", "class": "sometimes"}
            ]
        }));
        assert_eq!(settings.mode, Mode::Cautious);
        assert_eq!(settings.rules.len(), 1);
        assert_eq!(settings.presets.get("github"), Some(&Preset::AllowAll));
        assert_eq!(
            settings.classes.get("mail/send"),
            Some(&ToolClass::External),
            "the server is matched however it was written"
        );
    }

    #[test]
    fn a_broken_mode_falls_back_to_auto() {
        assert_eq!(
            settings_of(&serde_json::json!({"mode": "sometimes"})).mode,
            Mode::Auto
        );
    }

    #[test]
    fn the_settings_bound_the_decision_time() {
        assert!(
            MIN_DECISION_TIMEOUT_MS < u64::from(BEFORE_TOOL_TIMEOUT_MS),
            "the model never outlives the hook"
        );
        let too_long = settings_of(&serde_json::json!({"decision_timeout_ms": 60_000}));
        assert_eq!(too_long.decision_timeout_ms, MAX_DECISION_TIMEOUT_MS);
        let too_short = settings_of(&serde_json::json!({"decision_timeout_ms": 1}));
        assert_eq!(too_short.decision_timeout_ms, MIN_DECISION_TIMEOUT_MS);
        assert_eq!(
            Settings::default().decision_timeout_ms,
            DEFAULT_DECISION_TIMEOUT_MS
        );
    }

    #[test]
    fn every_declared_setting_carries_its_default() {
        let fields = setting_fields();
        let keys: Vec<&str> = fields.iter().map(|field| field.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "mode",
                "policy_note",
                "decision_timeout_ms",
                "rules",
                "mcp_presets",
                "mcp_tools"
            ]
        );
        assert_eq!(fields[0].default_value, Some(Value::from("auto")));
        assert_eq!(fields[2].default_value, Some(Value::from(10_000)));
        let rule_fields: Vec<&str> = fields[3]
            .item_fields
            .iter()
            .map(|field| field.key.as_str())
            .collect();
        assert_eq!(rule_fields, vec!["effect", "tool", "pattern", "scope"]);
        let class_fields: Vec<&str> = fields[5]
            .item_fields
            .iter()
            .map(|field| field.key.as_str())
            .collect();
        assert_eq!(class_fields, vec!["server", "tool", "class"]);
        assert_eq!(fields[5].kind, SettingType::List);
    }
}
