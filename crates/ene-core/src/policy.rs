//! Approval rules: modes, allow/ask/deny rules and the answers a person may
//! give in conversation. The host binds an approval to the exact [`Action`].
pub mod assessment;

use anyhow::{Result, ensure};
use globset::GlobBuilder;
use serde::Serialize;
use serde_json::{Map, Value};

/// Argument keys whose values a rule pattern is matched against.
const TARGET_KEYS: &[&str] = &[
    "path",
    "file",
    "file_path",
    "directory",
    "dir",
    "command",
    "cmd",
    "script",
    "url",
    "uri",
    "endpoint",
];

/// Ordered by precedence when several rules match.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleEffect {
    Allow,
    Ask,
    Deny,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Mode {
    /// Ask before anything that is not read-only.
    #[default]
    Standard,
    /// Let the policy model decide, asking only when it refuses.
    Auto,
    /// Run without asking.
    Full,
}

/// One call a companion wants to make, as it will be executed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Action {
    receiver: String,
    operation: String,
    arguments: Map<String, Value>,
    read_only: bool,
    device: Option<(String, u64)>,
}

impl Action {
    pub fn new(
        receiver: impl Into<String>,
        operation: impl Into<String>,
        arguments: Map<String, Value>,
    ) -> Result<Self> {
        let action = Self {
            receiver: receiver.into(),
            operation: operation.into(),
            arguments,
            read_only: false,
            device: None,
        };
        ensure!(
            !action.receiver.is_empty() && !action.operation.is_empty(),
            "incomplete operation identity"
        );
        ensure!(
            serde_json::to_vec(&action.arguments)?.len() <= 64 * 1024,
            "operation arguments exceed limit"
        );
        Ok(action)
    }

    /// Marks a call that changes nothing, which needs no approval.
    #[must_use]
    pub const fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Binds the call to one activation of a device.
    #[must_use]
    pub fn on_device(mut self, device: impl Into<String>, generation: u64) -> Self {
        self.device = Some((device.into(), generation));
        self
    }

    pub fn receiver(&self) -> &str {
        &self.receiver
    }

    pub fn operation(&self) -> &str {
        &self.operation
    }

    pub const fn arguments(&self) -> &Map<String, Value> {
        &self.arguments
    }

    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub const fn device(&self) -> Option<&(String, u64)> {
        self.device.as_ref()
    }

    /// Paths, commands and URLs in the arguments, with `\` folded to `/`.
    fn targets(&self) -> Vec<String> {
        fn collect(key: Option<&str>, value: &Value, out: &mut Vec<String>) {
            match value {
                Value::Object(entries) => {
                    for (name, value) in entries {
                        collect(Some(name), value, out);
                    }
                }
                Value::Array(values) => values.iter().for_each(|value| collect(key, value, out)),
                Value::String(text)
                    if !text.is_empty()
                        && key.is_some_and(|key| {
                            TARGET_KEYS
                                .iter()
                                .any(|known| known.eq_ignore_ascii_case(key))
                        }) =>
                {
                    let text = text.replace('\\', "/");
                    out.push(text.strip_prefix("./").unwrap_or(&text).to_owned());
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for (key, value) in &self.arguments {
            collect(Some(key), value, &mut out);
        }
        out
    }
}

/// A saved rule: `receiver: operation(pattern)` with an effect, and, when
/// `arguments` is set, only for a call with exactly those arguments.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Rule<'a> {
    /// Empty covers every receiver.
    pub receiver: &'a str,
    pub operation: &'a str,
    pub pattern: &'a str,
    pub arguments: Option<&'a Map<String, Value>>,
    pub effect: RuleEffect,
}

/// Argument keys that make a call a command, which "always allow" covers only
/// with the very same arguments.
const COMMAND_KEYS: &[&str] = &["command", "cmd", "script"];

/// The arguments an "always allow" of `action` is bound to: all of them for a
/// command, none (any arguments) otherwise.
pub fn always_arguments(action: &Action) -> Option<&Map<String, Value>> {
    COMMAND_KEYS
        .iter()
        .any(|key| action.arguments.contains_key(*key))
        .then_some(&action.arguments)
}

impl Rule<'_> {
    /// Whether this rule covers `action`. An allow pattern must cover every
    /// target and never one that climbs out with `..`; an ask or deny pattern
    /// needs only one, so a call cannot hide a target from it.
    pub fn matches(&self, action: &Action) -> bool {
        if !operation_matches(self.operation, &action.operation)
            || !(self.receiver.is_empty() || self.receiver == action.receiver)
            || self
                .arguments
                .is_some_and(|arguments| *arguments != action.arguments)
        {
            return false;
        }
        if self.pattern.is_empty() {
            return true;
        }
        let targets = action.targets();
        let Ok(glob) = GlobBuilder::new(self.pattern).build() else {
            return self.effect != RuleEffect::Allow;
        };
        let glob = glob.compile_matcher();
        match self.effect {
            RuleEffect::Allow => {
                !targets.is_empty()
                    && targets.iter().all(|target| {
                        !target.split('/').any(|part| part == "..") && glob.is_match(target)
                    })
            }
            RuleEffect::Ask | RuleEffect::Deny => {
                targets.iter().any(|target| glob.is_match(target))
            }
        }
    }
}

/// Whether a rule pattern is well formed.
pub fn valid_pattern(pattern: &str) -> bool {
    pattern.is_empty() || GlobBuilder::new(pattern).build().is_ok()
}

fn operation_matches(pattern: &str, operation: &str) -> bool {
    match pattern.trim().strip_suffix('*') {
        Some(prefix) => operation.starts_with(prefix),
        None => !pattern.is_empty() && pattern == operation,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Gate {
    Allow,
    /// Ask the policy model, then a person if it refuses.
    Assess,
    /// Ask a person.
    Ask,
    Deny,
}

/// The strongest effect among the rules that cover `action`.
pub fn ruled(action: &Action, rules: &[Rule<'_>]) -> Option<RuleEffect> {
    rules
        .iter()
        .filter(|rule| rule.matches(action))
        .map(|rule| rule.effect)
        .max()
}

pub fn gate(action: &Action, rules: &[Rule<'_>], mode: Mode) -> Gate {
    match ruled(action, rules) {
        Some(RuleEffect::Deny) => Gate::Deny,
        Some(RuleEffect::Ask) => Gate::Ask,
        Some(RuleEffect::Allow) => Gate::Allow,
        None if action.read_only || mode == Mode::Full => Gate::Allow,
        None if mode == Mode::Auto => Gate::Assess,
        None => Gate::Ask,
    }
}

/// A person's answer to a pending approval, typed or spoken.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DialogueAnswer {
    pub allow: bool,
    /// The card the answer names; `None` answers the only pending card.
    pub id: Option<String>,
}

/// Reads a direct message as an approval answer. Only a bare word or
/// `承認 <id>` / `拒否 <id>` counts, so an ordinary sentence never stands in for
/// a permission decision.
pub fn dialogue_answer(text: &str) -> Option<DialogueAnswer> {
    let normalized = text
        .trim()
        .trim_end_matches(['。', '!', '！', '.'])
        .to_lowercase();
    let bare = |allow| Some(DialogueAnswer { allow, id: None });
    match normalized.as_str() {
        "承認"
        | "いいよ"
        | "いいよ、進めて"
        | "進めて"
        | "許可"
        | "approve"
        | "yes"
        | "go ahead" => {
            return bare(true);
        }
        "拒否" | "やめて" | "だめ" | "deny" | "no" => return bare(false),
        _ => {}
    }
    let (prefix, id) = normalized.split_once(' ')?;
    let allow = match prefix {
        "approve" | "承認" | "許可" => true,
        "deny" | "拒否" => false,
        _ => return None,
    };
    (!id.is_empty() && !id.contains(char::is_whitespace)).then(|| DialogueAnswer {
        allow,
        id: Some(id.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn action(operation: &str, arguments: Value) -> Result<Action> {
        let Value::Object(arguments) = arguments else {
            anyhow::bail!("object required");
        };
        Action::new("workspace/local", operation, arguments)
    }

    fn rule<'a>(operation: &'a str, pattern: &'a str, effect: RuleEffect) -> Rule<'a> {
        Rule {
            receiver: "",
            operation,
            pattern,
            arguments: None,
            effect,
        }
    }

    #[test]
    fn an_allow_covers_only_its_receiver_and_a_command_only_its_arguments() -> Result<()> {
        let mcp = |receiver: &str, arguments: Value| -> Result<Action> {
            let Value::Object(arguments) = arguments else {
                anyhow::bail!("object required");
            };
            Action::new(receiver, "create_issue", arguments)
        };
        let issue = mcp("mcp/a", json!({"title": "x"}))?;
        assert_eq!(always_arguments(&issue), None);
        let allow_a = Rule {
            receiver: "mcp/a",
            ..rule("create_issue", "", RuleEffect::Allow)
        };
        assert_eq!(gate(&issue, &[allow_a], Mode::Standard), Gate::Allow);
        let elsewhere = mcp("mcp/b", json!({"title": "x"}))?;
        assert_eq!(gate(&elsewhere, &[allow_a], Mode::Standard), Gate::Ask);
        let ls = action("work.run", json!({"command": "ls"}))?;
        let bound = always_arguments(&ls).cloned();
        let allow_ls = Rule {
            receiver: "workspace/local",
            arguments: bound.as_ref(),
            ..rule("work.run", "", RuleEffect::Allow)
        };
        assert_eq!(gate(&ls, &[allow_ls], Mode::Standard), Gate::Allow);
        let rm = action("work.run", json!({"command": "rm -rf ."}))?;
        assert_eq!(gate(&rm, &[allow_ls], Mode::Standard), Gate::Ask);
        Ok(())
    }

    #[test]
    fn modes_decide_only_where_no_rule_matches() -> Result<()> {
        let write = action("work.write", json!({"path": "a.md"}))?;
        let read = action("work.read", json!({"path": "a.md"}))?.read_only(true);
        assert_eq!(gate(&write, &[], Mode::Standard), Gate::Ask);
        assert_eq!(gate(&write, &[], Mode::Auto), Gate::Assess);
        assert_eq!(gate(&write, &[], Mode::Full), Gate::Allow);
        assert_eq!(gate(&read, &[], Mode::Standard), Gate::Allow);
        let deny = [rule("work.*", "", RuleEffect::Deny)];
        let ask = [rule("work.read", "", RuleEffect::Ask)];
        assert_eq!(gate(&write, &deny, Mode::Full), Gate::Deny);
        assert_eq!(gate(&read, &ask, Mode::Full), Gate::Ask);
        Ok(())
    }

    #[test]
    fn deny_beats_ask_beats_allow() -> Result<()> {
        let write = action("work.write", json!({"path": "src/main.rs"}))?;
        let allow = rule("work.write", "", RuleEffect::Allow);
        let ask = rule("work.*", "", RuleEffect::Ask);
        let deny = rule("work.write", "src/*", RuleEffect::Deny);
        assert_eq!(gate(&write, &[allow], Mode::Standard), Gate::Allow);
        assert_eq!(gate(&write, &[allow, ask], Mode::Standard), Gate::Ask);
        assert_eq!(
            gate(&write, &[allow, ask, deny], Mode::Standard),
            Gate::Deny
        );
        Ok(())
    }

    #[test]
    fn allow_patterns_cover_every_target_and_never_climb_out() -> Result<()> {
        let allow = [rule("work.*", "src/**", RuleEffect::Allow)];
        let inside = action("work.write", json!({"path": "./src\\lib.rs"}))?;
        let escape = action("work.write", json!({"path": "src/../.env"}))?;
        let mixed = action(
            "work.move",
            json!({"from": {"path": "src/a"}, "to": {"path": "b"}}),
        )?;
        let none = action("work.write", json!({"text": "hi"}))?;
        assert_eq!(gate(&inside, &allow, Mode::Standard), Gate::Allow);
        for call in [escape, mixed, none] {
            assert_eq!(gate(&call, &allow, Mode::Standard), Gate::Ask);
        }
        Ok(())
    }

    #[test]
    fn deny_patterns_catch_any_target() -> Result<()> {
        let deny = [rule("work.*", "*.env", RuleEffect::Deny)];
        let mixed = action(
            "work.move",
            json!({"from": {"path": "a"}, "to": {"path": ".env"}}),
        )?;
        let command = action("work.bash", json!({"command": "cat .env"}))?;
        assert_eq!(gate(&mixed, &deny, Mode::Full), Gate::Deny);
        assert_eq!(gate(&command, &deny, Mode::Full), Gate::Deny);
        let broken = [rule("work.*", "[", RuleEffect::Deny)];
        assert_eq!(gate(&command, &broken, Mode::Full), Gate::Deny);
        assert!(!valid_pattern("["));
        Ok(())
    }

    #[test]
    fn operation_names_match_exactly_or_by_prefix() -> Result<()> {
        let call = action("mcp.github.create_issue", json!({}))?;
        for (pattern, expected) in [
            ("mcp.github.*", Gate::Allow),
            ("mcp.*", Gate::Allow),
            ("mcp.github.create_issue", Gate::Allow),
            ("mcp.github", Gate::Ask),
            ("", Gate::Ask),
        ] {
            let rules = [rule(pattern, "", RuleEffect::Allow)];
            assert_eq!(gate(&call, &rules, Mode::Standard), expected, "{pattern}");
        }
        Ok(())
    }

    #[test]
    fn dialogue_answers_are_bare_words_or_name_a_card() {
        for text in ["承認", "いいよ", "進めて", "Yes。", " go ahead. "] {
            assert_eq!(
                dialogue_answer(text),
                Some(DialogueAnswer {
                    allow: true,
                    id: None
                }),
                "{text}"
            );
        }
        assert_eq!(
            dialogue_answer("やめて").map(|answer| answer.allow),
            Some(false)
        );
        assert_eq!(
            dialogue_answer("承認 card-1"),
            Some(DialogueAnswer {
                allow: true,
                id: Some("card-1".into())
            })
        );
        for text in ["いいよ、ついでにメールも", "approve card-1 please", "ok"] {
            assert_eq!(dialogue_answer(text), None, "{text}");
        }
    }
}
