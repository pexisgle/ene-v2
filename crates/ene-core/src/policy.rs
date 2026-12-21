//! Approval rules: modes, allow/ask/deny rules and the answers a person may
//! give in conversation. The host binds an approval to the exact
//! [`PermissionIntent`] the tool declares for its call.
pub mod assessment;

use anyhow::{Result, ensure};
use globset::GlobBuilder;
use serde::Serialize;
use serde_json::{Map, Value};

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

/// What a call can change, declared by the tool that offers it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    /// The call changes nothing, so no rule needs to match it.
    ReadOnly,
    /// The call may change something, so the mode decides.
    #[default]
    Write,
}

/// One thing a call acts on, declared by the tool that offers it.
///
/// Nothing is inferred from argument names: a rule pattern only ever sees what
/// a tool declares here.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    /// A path inside the tool's own scope, normalized when it is declared.
    Path(String),
    /// One command as its argv, which a pattern sees joined by single spaces.
    Command(Vec<String>),
    /// A URL or host the call reaches.
    Url(String),
}

impl Subject {
    /// The text a rule pattern is matched against, and the line the approval
    /// card shows for the subject: a command reads as its argv joined by
    /// single spaces.
    pub fn text(&self) -> String {
        match self {
            Self::Path(path) | Self::Url(path) => path.clone(),
            Self::Command(argv) => argv.join(" "),
        }
    }
}

/// One call a companion wants to make, as it will be executed, together with
/// what the tool offering it declares about it.
///
/// Equality is the call's identity, not its presentation: two intents that
/// differ only in their title or receiver label are the same call, so display
/// text can never make an approval verify differently.
#[derive(Clone, Debug, Serialize)]
pub struct PermissionIntent {
    receiver: String,
    operation: String,
    arguments: Map<String, Value>,
    risk: Risk,
    subjects: Vec<Subject>,
    device: Option<(String, u64)>,
    /// The card's title, in the words of the tool that offers the call.
    /// Presentation only: never matched, ruled on or verified, and left out
    /// of the policy model's payload.
    #[serde(skip)]
    title: String,
    /// The receiver as a person knows it. Presentation only, like `title`.
    #[serde(skip)]
    receiver_label: String,
}

impl PartialEq for PermissionIntent {
    /// The exact call, without its presentation text: a card's title or
    /// receiver label neither makes verification fail nor pass differently.
    fn eq(&self, other: &Self) -> bool {
        self.receiver == other.receiver
            && self.operation == other.operation
            && self.arguments == other.arguments
            && self.risk == other.risk
            && self.subjects == other.subjects
            && self.device == other.device
    }
}

impl PermissionIntent {
    pub fn new(
        receiver: impl Into<String>,
        operation: impl Into<String>,
        arguments: Map<String, Value>,
    ) -> Result<Self> {
        let intent = Self {
            receiver: receiver.into(),
            operation: operation.into(),
            arguments,
            risk: Risk::Write,
            subjects: Vec::new(),
            device: None,
            title: String::new(),
            receiver_label: String::new(),
        };
        ensure!(
            !intent.receiver.is_empty() && !intent.operation.is_empty(),
            "incomplete operation identity"
        );
        ensure!(
            serde_json::to_vec(&intent.arguments)?.len() <= 64 * 1024,
            "operation arguments exceed limit"
        );
        Ok(intent)
    }

    /// Declares what the call can change.
    #[must_use]
    pub const fn risk(mut self, risk: Risk) -> Self {
        self.risk = risk;
        self
    }

    /// Declares one thing the call acts on. A path is normalized here, so a
    /// rule sees the same text the tool meant.
    #[must_use]
    pub fn subject(mut self, subject: Subject) -> Self {
        self.subjects.push(match subject {
            Subject::Path(path) => Subject::Path(normalized_path(&path)),
            other => other,
        });
        self
    }

    /// Binds the call to one activation of a device.
    #[must_use]
    pub fn on_device(mut self, device: impl Into<String>, generation: u64) -> Self {
        self.device = Some((device.into(), generation));
        self
    }

    /// The title the approval card shows, in the words of the tool that offers
    /// the call. Presentation only: it takes no part in matching, rules, run
    /// grants, `always_arguments` or the approval binding.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// The receiver as a person knows it, where its machine identity would
    /// mean nothing to them. Presentation only, like [`Self::title`].
    #[must_use]
    pub fn receiver_label(mut self, label: impl Into<String>) -> Self {
        self.receiver_label = label.into();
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
        matches!(self.risk, Risk::ReadOnly)
    }

    pub fn subjects(&self) -> &[Subject] {
        &self.subjects
    }

    pub const fn device(&self) -> Option<&(String, u64)> {
        self.device.as_ref()
    }

    /// The card's title. Presentation only; see the [`Self::title`] builder.
    ///
    /// Named `title_text` because a builder and a getter cannot share a name.
    pub fn title_text(&self) -> &str {
        &self.title
    }

    /// The receiver as a person knows it. Presentation only; see the
    /// [`Self::receiver_label`] builder.
    pub fn receiver_label_text(&self) -> &str {
        &self.receiver_label
    }
}

/// A declared path with `\` folded to `/` and a leading `./` stripped.
fn normalized_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    path.strip_prefix("./").unwrap_or(&path).to_owned()
}

/// A saved rule: `receiver: operation(pattern)` with an effect, and, when
/// `arguments` is set, only for a call with exactly those arguments.
#[derive(Clone, Debug, Serialize)]
pub struct Rule {
    /// Empty covers every receiver.
    pub receiver: String,
    pub operation: String,
    pub pattern: String,
    pub arguments: Option<Map<String, Value>>,
    pub effect: RuleEffect,
}

impl Rule {
    /// A rule read back from storage. An allow whose bound arguments do not
    /// parse is dropped rather than read as allowing any arguments.
    pub fn saved(
        receiver: impl Into<String>,
        operation: impl Into<String>,
        pattern: impl Into<String>,
        arguments_json: &str,
        effect: RuleEffect,
    ) -> Option<Self> {
        let arguments = serde_json::from_str::<Map<String, Value>>(arguments_json).ok();
        let unreadable = !arguments_json.is_empty() && arguments.is_none();
        (!unreadable || effect != RuleEffect::Allow).then(|| Self {
            receiver: receiver.into(),
            operation: operation.into(),
            pattern: pattern.into(),
            arguments,
            effect,
        })
    }

    /// Whether this rule covers `intent`. An allow pattern must cover every
    /// subject and never one that climbs out with `..`; an ask or deny pattern
    /// needs only one, so a call cannot hide a subject from it.
    ///
    /// A call that runs a command is allowed only by an allow bound to its
    /// exact arguments, the way [`always_arguments`] binds one: an allow for
    /// the tool alone would cover every command it may ever run.
    pub fn matches(&self, intent: &PermissionIntent) -> bool {
        if self.effect == RuleEffect::Allow
            && self.arguments.is_none()
            && always_arguments(intent).is_some()
        {
            return false;
        }
        if !operation_matches(&self.operation, &intent.operation)
            || !(self.receiver.is_empty() || self.receiver == intent.receiver)
            || self
                .arguments
                .as_ref()
                .is_some_and(|arguments| *arguments != intent.arguments)
        {
            return false;
        }
        if self.pattern.is_empty() {
            return true;
        }
        let subjects: Vec<String> = intent.subjects.iter().map(Subject::text).collect();
        let Ok(glob) = GlobBuilder::new(&self.pattern).build() else {
            return self.effect != RuleEffect::Allow;
        };
        let glob = glob.compile_matcher();
        match self.effect {
            RuleEffect::Allow => {
                !subjects.is_empty()
                    && subjects.iter().all(|subject| {
                        !subject.split('/').any(|part| part == "..") && glob.is_match(subject)
                    })
            }
            RuleEffect::Ask | RuleEffect::Deny => {
                subjects.iter().any(|subject| glob.is_match(subject))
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

/// The arguments an "always allow" of `intent` is bound to: all of them for a
/// call that declares a command, none (any arguments) otherwise.
///
/// A command is approved per command, as Claude Code's Bash rules and Codex's
/// exec policy do; every other tool, an MCP tool included, per tool.
pub fn always_arguments(intent: &PermissionIntent) -> Option<&Map<String, Value>> {
    intent
        .subjects
        .iter()
        .any(|subject| matches!(subject, Subject::Command(_)))
        .then_some(&intent.arguments)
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

/// The strongest effect among the rules that cover `intent`.
pub fn ruled(intent: &PermissionIntent, rules: &[Rule]) -> Option<RuleEffect> {
    rules
        .iter()
        .filter(|rule| rule.matches(intent))
        .map(|rule| rule.effect)
        .max()
}

pub fn evaluate(intent: &PermissionIntent, rules: &[Rule], mode: Mode) -> Gate {
    match ruled(intent, rules) {
        Some(RuleEffect::Deny) => Gate::Deny,
        Some(RuleEffect::Ask) => Gate::Ask,
        Some(RuleEffect::Allow) => Gate::Allow,
        None if intent.is_read_only() || mode == Mode::Full => Gate::Allow,
        None if mode == Mode::Auto => Gate::Assess,
        None => Gate::Ask,
    }
}

/// "Allow for this run": the same companion, run, receiver and operation on
/// the same device, until a receiver changes or the device says hello again.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunGrant {
    pub companion: String,
    pub run: String,
    pub receiver: String,
    pub operation: String,
    pub device: String,
    pub revision: u64,
}

impl RunGrant {
    /// The grant an "allow for this run" of `intent` records.
    pub fn of(
        companion: impl Into<String>,
        run: impl Into<String>,
        revision: u64,
        intent: &PermissionIntent,
    ) -> Self {
        Self {
            companion: companion.into(),
            run: run.into(),
            receiver: intent.receiver.clone(),
            operation: intent.operation.clone(),
            device: intent
                .device
                .as_ref()
                .map_or_else(String::new, |(device, _)| device.clone()),
            revision,
        }
    }
}

/// Whether the card for `intent` may offer "allow for this run": an ask rule
/// still wins, a call outside a run has nothing to cover, and a command is
/// approved per command rather than for the rest of the run.
pub fn offers_run_grant(intent: &PermissionIntent, rules: &[Rule], run: &str) -> bool {
    !run.is_empty()
        && ruled(intent, rules) != Some(RuleEffect::Ask)
        && always_arguments(intent).is_none()
}

/// Whether `grant` covers `intent`: the run's grant repeats one call, not the
/// run, so a call whose whole allowance is its own command is never covered.
pub fn run_grant_covers(
    grants: &[RunGrant],
    grant: &RunGrant,
    intent: &PermissionIntent,
    rules: &[Rule],
) -> bool {
    always_arguments(intent).is_none()
        && ruled(intent, rules) != Some(RuleEffect::Ask)
        && grants.contains(grant)
}

/// Whether withdrawing `prefix` covers `receiver`: `mcp/<id>` covers `mcp/<id>`
/// and `mcp/<id>.<tool server>`.
pub fn receiver_covered(prefix: &str, receiver: &str) -> bool {
    receiver == prefix
        || receiver
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'))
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

    fn intent(operation: &str, arguments: Value) -> Result<PermissionIntent> {
        let Value::Object(arguments) = arguments else {
            anyhow::bail!("object required");
        };
        PermissionIntent::new("workspace/local", operation, arguments)
    }

    fn rule(operation: &str, pattern: &str, effect: RuleEffect) -> Rule {
        Rule {
            receiver: String::new(),
            operation: operation.into(),
            pattern: pattern.into(),
            arguments: None,
            effect,
        }
    }

    #[test]
    fn an_allow_covers_only_its_receiver_and_a_command_only_its_arguments() -> Result<()> {
        let mcp = |receiver: &str| PermissionIntent::new(receiver, "create_issue", Map::new());
        let issue = mcp("mcp/a")?;
        assert_eq!(always_arguments(&issue), None);
        let allow_a = Rule {
            receiver: "mcp/a".into(),
            ..rule("create_issue", "", RuleEffect::Allow)
        };
        assert_eq!(
            evaluate(&issue, std::slice::from_ref(&allow_a), Mode::Standard),
            Gate::Allow
        );
        assert_eq!(
            evaluate(&mcp("mcp/b")?, &[allow_a], Mode::Standard),
            Gate::Ask
        );
        let ls = intent("work.run", json!({"command": "ls"}))?
            .subject(Subject::Command(vec!["ls".into()]));
        let allow_ls = Rule {
            receiver: "workspace/local".into(),
            arguments: always_arguments(&ls).cloned(),
            ..rule("work.run", "", RuleEffect::Allow)
        };
        assert_eq!(
            evaluate(&ls, std::slice::from_ref(&allow_ls), Mode::Standard),
            Gate::Allow
        );
        let rm =
            intent("work.run", json!({"command": "rm -rf ."}))?.subject(Subject::Command(vec![
                "rm".into(),
                "-rf".into(),
                ".".into(),
            ]));
        assert_eq!(evaluate(&rm, &[allow_ls], Mode::Standard), Gate::Ask);
        Ok(())
    }

    #[test]
    fn an_argument_named_command_binds_nothing_without_a_declared_command() -> Result<()> {
        let guessed = intent("work.run", json!({"command": "ls"}))?;
        assert_eq!(
            always_arguments(&guessed),
            None,
            "a tool declares its commands; no argument name does"
        );
        let declared = intent("work.run", json!({"command": "ls"}))?
            .subject(Subject::Command(vec!["ls".into()]));
        assert_eq!(always_arguments(&declared), Some(declared.arguments()));
        Ok(())
    }

    /// An allow that names no arguments covers the tool, not every command it
    /// may ever run: a call that declares a command is allowed only by an
    /// allow bound to its exact arguments.
    #[test]
    fn an_allow_without_arguments_covers_no_command() -> Result<()> {
        let ls = intent("work.run", json!({"command": "ls"}))?
            .subject(Subject::Command(vec!["ls".into()]));
        let bare = rule("work.run", "", RuleEffect::Allow);
        assert!(
            !bare.matches(&ls),
            "an allow for the tool alone would cover every command"
        );
        assert_eq!(
            evaluate(&ls, std::slice::from_ref(&bare), Mode::Standard),
            Gate::Ask
        );
        // The same operation without a declared command is still covered.
        let guessed = intent("work.run", json!({"command": "ls"}))?;
        assert!(bare.matches(&guessed));
        assert_eq!(
            evaluate(&guessed, std::slice::from_ref(&bare), Mode::Standard),
            Gate::Allow
        );
        // Bound to the exact arguments, the allow covers exactly that command.
        let bound = Rule {
            arguments: always_arguments(&ls).cloned(),
            ..bare.clone()
        };
        assert!(bound.matches(&ls));
        assert_eq!(
            evaluate(&ls, std::slice::from_ref(&bound), Mode::Standard),
            Gate::Allow
        );
        let rm =
            intent("work.run", json!({"command": "rm -rf ."}))?.subject(Subject::Command(vec![
                "rm".into(),
                "-rf".into(),
                ".".into(),
            ]));
        assert!(!bound.matches(&rm));
        // An ask or a deny still holds every command of the tool.
        let deny = rule("work.run", "", RuleEffect::Deny);
        assert!(deny.matches(&ls));
        assert_eq!(
            evaluate(&ls, std::slice::from_ref(&deny), Mode::Standard),
            Gate::Deny
        );
        let ask = rule("work.run", "", RuleEffect::Ask);
        assert!(ask.matches(&ls));
        assert_eq!(
            evaluate(&ls, std::slice::from_ref(&ask), Mode::Standard),
            Gate::Ask
        );
        Ok(())
    }

    #[test]
    fn patterns_ignore_arguments_the_tool_does_not_declare() -> Result<()> {
        let undeclared = intent("work.write", json!({"path": "secret/.env"}))?;
        let deny = rule("work.*", "*.env", RuleEffect::Deny);
        assert!(
            !deny.matches(&undeclared),
            "an undeclared argument is no subject"
        );
        assert_eq!(
            evaluate(&undeclared, std::slice::from_ref(&deny), Mode::Standard),
            Gate::Ask
        );
        assert_eq!(
            evaluate(
                &undeclared,
                &[rule("work.*", "src/**", RuleEffect::Allow)],
                Mode::Standard
            ),
            Gate::Ask,
            "an allow pattern needs a subject to cover"
        );
        assert_eq!(
            evaluate(
                &undeclared,
                &[rule("work.*", "", RuleEffect::Allow)],
                Mode::Standard
            ),
            Gate::Allow
        );
        let declared = intent("work.write", json!({"path": "secret/.env"}))?
            .subject(Subject::Path("secret/.env".into()));
        assert_eq!(evaluate(&declared, &[deny], Mode::Full), Gate::Deny);
        Ok(())
    }

    #[test]
    fn modes_decide_only_where_no_rule_matches() -> Result<()> {
        let write =
            intent("work.write", json!({"path": "a.md"}))?.subject(Subject::Path("a.md".into()));
        let read = intent("work.read", json!({"path": "a.md"}))?
            .subject(Subject::Path("a.md".into()))
            .risk(Risk::ReadOnly);
        assert!(read.is_read_only() && !write.is_read_only());
        assert_eq!(evaluate(&write, &[], Mode::Standard), Gate::Ask);
        assert_eq!(evaluate(&write, &[], Mode::Auto), Gate::Assess);
        assert_eq!(evaluate(&write, &[], Mode::Full), Gate::Allow);
        assert_eq!(evaluate(&read, &[], Mode::Standard), Gate::Allow);
        let deny = [rule("work.*", "", RuleEffect::Deny)];
        let ask = [rule("work.read", "", RuleEffect::Ask)];
        assert_eq!(evaluate(&write, &deny, Mode::Full), Gate::Deny);
        assert_eq!(evaluate(&read, &ask, Mode::Full), Gate::Ask);
        Ok(())
    }

    #[test]
    fn deny_beats_ask_beats_allow() -> Result<()> {
        let write = intent("work.write", json!({"path": "src/main.rs"}))?
            .subject(Subject::Path("src/main.rs".into()));
        let allow = rule("work.write", "", RuleEffect::Allow);
        let ask = rule("work.*", "", RuleEffect::Ask);
        let deny = rule("work.write", "src/*", RuleEffect::Deny);
        assert_eq!(
            evaluate(&write, std::slice::from_ref(&allow), Mode::Standard),
            Gate::Allow
        );
        assert_eq!(
            evaluate(&write, &[allow, ask.clone()], Mode::Standard),
            Gate::Ask
        );
        assert_eq!(
            evaluate(
                &write,
                &[rule("work.write", "", RuleEffect::Allow), ask, deny],
                Mode::Standard
            ),
            Gate::Deny
        );
        Ok(())
    }

    #[test]
    fn allow_patterns_cover_every_subject_and_never_climb_out() -> Result<()> {
        let allow = [rule("work.*", "src/**", RuleEffect::Allow)];
        let inside = intent("work.write", json!({"path": "./src\\lib.rs"}))?
            .subject(Subject::Path("./src\\lib.rs".into()));
        let escape = intent("work.write", json!({"path": "src/../.env"}))?
            .subject(Subject::Path("src/../.env".into()));
        let mixed = intent("work.move", json!({"from": "src/a", "to": "b"}))?
            .subject(Subject::Path("src/a".into()))
            .subject(Subject::Path("b".into()));
        let none = intent("work.write", json!({"text": "hi"}))?;
        assert_eq!(
            evaluate(&inside, &allow, Mode::Standard),
            Gate::Allow,
            "a declared path is normalized when it is declared"
        );
        for call in [escape, mixed, none] {
            assert_eq!(evaluate(&call, &allow, Mode::Standard), Gate::Ask);
        }
        Ok(())
    }

    #[test]
    fn deny_patterns_catch_any_subject() -> Result<()> {
        let deny = [rule("work.*", "*.env", RuleEffect::Deny)];
        let mixed = intent("work.move", json!({"from": "a", "to": ".env"}))?
            .subject(Subject::Path("a".into()))
            .subject(Subject::Path(".env".into()));
        let command = intent("work.bash", json!({"argv": ["cat", ".env"]}))?
            .subject(Subject::Command(vec!["cat".into(), ".env".into()]));
        assert_eq!(evaluate(&mixed, &deny, Mode::Full), Gate::Deny);
        assert_eq!(
            evaluate(&command, &deny, Mode::Full),
            Gate::Deny,
            "a command reads as its argv"
        );
        let broken = [rule("work.*", "[", RuleEffect::Deny)];
        assert_eq!(evaluate(&command, &broken, Mode::Full), Gate::Deny);
        assert!(!valid_pattern("["));
        Ok(())
    }

    #[test]
    fn an_invalid_pattern_never_allows_but_always_asks_or_denies() -> Result<()> {
        let write =
            intent("work.write", json!({"path": "a.md"}))?.subject(Subject::Path("a.md".into()));
        assert_eq!(
            evaluate(
                &write,
                &[rule("work.*", "[", RuleEffect::Allow)],
                Mode::Standard
            ),
            Gate::Ask
        );
        assert_eq!(
            evaluate(&write, &[rule("work.*", "[", RuleEffect::Ask)], Mode::Full),
            Gate::Ask
        );
        Ok(())
    }

    #[test]
    fn operation_names_match_exactly_or_by_prefix() -> Result<()> {
        let call = intent("mcp.github.create_issue", json!({}))?;
        for (pattern, expected) in [
            ("mcp.github.*", Gate::Allow),
            ("mcp.*", Gate::Allow),
            ("mcp.github.create_issue", Gate::Allow),
            ("mcp.github", Gate::Ask),
            ("", Gate::Ask),
        ] {
            let rules = [rule(pattern, "", RuleEffect::Allow)];
            assert_eq!(
                evaluate(&call, &rules, Mode::Standard),
                expected,
                "{pattern}"
            );
        }
        Ok(())
    }

    #[test]
    fn saved_rules_and_the_mode_reach_the_gate() -> Result<()> {
        let write = intent("work.write", json!({"path": "notes.md"}))?
            .subject(Subject::Path("notes.md".into()));
        let allow = [Rule::saved("", "work.*", "", "", RuleEffect::Allow)
            .ok_or_else(|| anyhow::anyhow!("an allow is kept"))?];
        let ask = [Rule::saved("", "work.*", "", "", RuleEffect::Ask)
            .ok_or_else(|| anyhow::anyhow!("an ask is kept"))?];
        let deny = [Rule::saved("", "work.*", "", "", RuleEffect::Deny)
            .ok_or_else(|| anyhow::anyhow!("a deny is kept"))?];
        assert_eq!(evaluate(&write, &[], Mode::Standard), Gate::Ask);
        assert_eq!(evaluate(&write, &[], Mode::Auto), Gate::Assess);
        assert_eq!(evaluate(&write, &allow, Mode::Standard), Gate::Allow);
        assert_eq!(evaluate(&write, &ask, Mode::Auto), Gate::Ask);
        assert_eq!(evaluate(&write, &deny, Mode::Full), Gate::Deny);
        Ok(())
    }

    #[test]
    fn saved_rules_drop_an_allow_whose_arguments_do_not_parse() -> Result<()> {
        let plain = Rule::saved("mcp/a", "create_issue", "", "", RuleEffect::Allow)
            .ok_or_else(|| anyhow::anyhow!("an allow is kept"))?;
        assert_eq!(plain.arguments, None, "no bound arguments to read");
        let broken = Rule::saved("mcp/a", "create_issue", "", "not json", RuleEffect::Allow);
        assert!(
            broken.is_none(),
            "an unreadable allow would allow any arguments"
        );
        for effect in [RuleEffect::Ask, RuleEffect::Deny] {
            let kept = Rule::saved("mcp/a", "create_issue", "", "not json", effect)
                .ok_or_else(|| anyhow::anyhow!("{effect:?} is kept"))?;
            assert_eq!(kept.arguments, None, "{effect:?} keeps asking or denying");
        }
        let bound = Rule::saved(
            "mcp/a",
            "create_issue",
            "",
            r#"{"command":"ls"}"#,
            RuleEffect::Allow,
        )
        .ok_or_else(|| anyhow::anyhow!("an allow is kept"))?;
        assert_eq!(
            bound.arguments,
            json!({"command": "ls"}).as_object().cloned()
        );
        Ok(())
    }

    #[test]
    fn a_run_grant_covers_only_its_run_and_operation() -> Result<()> {
        let click = PermissionIntent::new("mcp/server-a", "click", Map::new())?;
        let other = PermissionIntent::new("mcp/server-a", "type", Map::new())?;
        let grant = RunGrant::of("ene", "run", 7, &click);
        assert_eq!(
            grant,
            RunGrant {
                companion: "ene".into(),
                run: "run".into(),
                receiver: "mcp/server-a".into(),
                operation: "click".into(),
                device: String::new(),
                revision: 7,
            }
        );
        let grants = [grant.clone()];
        assert!(run_grant_covers(&grants, &grant, &click, &[]));
        let other_grant = RunGrant::of("ene", "run", 7, &other);
        assert!(
            !run_grant_covers(&grants, &other_grant, &other, &[]),
            "another operation of the run is not covered"
        );
        let elsewhere = RunGrant::of("ene", "other", 7, &click);
        assert!(
            !run_grant_covers(&grants, &elsewhere, &click, &[]),
            "another run is not covered"
        );
        let ask = [rule("click", "", RuleEffect::Ask)];
        assert!(!run_grant_covers(&grants, &grant, &click, &ask));
        let command = PermissionIntent::new("mcp/server-a", "click", Map::new())?
            .subject(Subject::Command(vec!["rm -rf /".into()]));
        assert!(
            !run_grant_covers(&grants, &grant, &command, &[]),
            "a run's grant repeats one call, not the run"
        );
        Ok(())
    }

    #[test]
    fn a_card_offers_a_run_grant_only_where_it_would_cover() -> Result<()> {
        let click = PermissionIntent::new("mcp/server-a", "click", Map::new())?;
        assert!(offers_run_grant(&click, &[], "run"));
        assert!(!offers_run_grant(&click, &[], ""), "no run to cover");
        let ask = [rule("click", "", RuleEffect::Ask)];
        assert!(!offers_run_grant(&click, &ask, "run"));
        let command = PermissionIntent::new("mcp/server-a", "shell.run", Map::new())?
            .subject(Subject::Command(vec!["ls".into()]));
        assert!(!offers_run_grant(&command, &[], "run"));
        Ok(())
    }

    #[test]
    fn a_withdrawn_prefix_covers_its_receiver_and_its_servers() {
        assert!(receiver_covered("mcp/a", "mcp/a"));
        assert!(receiver_covered("mcp/a", "mcp/a.files"));
        assert!(!receiver_covered("mcp/a", "mcp/ab"));
        assert!(!receiver_covered("mcp/a", "other/mcp/a"));
    }

    #[test]
    fn presentation_text_changes_no_decision() -> Result<()> {
        let plain =
            intent("work.write", json!({"path": "a.md"}))?.subject(Subject::Path("a.md".into()));
        let dressed = intent("work.write", json!({"path": "a.md"}))?
            .subject(Subject::Path("a.md".into()))
            .title("ファイルを編集")
            .receiver_label("ホストの作業フォルダー");
        assert_eq!(plain, dressed, "display text is not the call's identity");
        assert_eq!(plain.title_text(), "");
        assert_eq!(dressed.title_text(), "ファイルを編集");
        assert_eq!(dressed.receiver_label_text(), "ホストの作業フォルダー");
        for mode in [Mode::Standard, Mode::Auto, Mode::Full] {
            assert_eq!(
                evaluate(&plain, &[], mode),
                evaluate(&dressed, &[], mode),
                "{mode:?}"
            );
        }
        let deny = [rule("work.*", "*.md", RuleEffect::Deny)];
        assert_eq!(
            evaluate(&plain, &deny, Mode::Full),
            evaluate(&dressed, &deny, Mode::Full)
        );
        assert_eq!(always_arguments(&plain), always_arguments(&dressed));
        assert_eq!(
            RunGrant::of("ene", "run", 7, &plain),
            RunGrant::of("ene", "run", 7, &dressed)
        );
        assert_eq!(
            offers_run_grant(&plain, &[], "run"),
            offers_run_grant(&dressed, &[], "run")
        );
        // The policy model never sees display text.
        assert_eq!(
            assessment::payload(&plain, "request", "policy")?,
            assessment::payload(&dressed, "request", "policy")?
        );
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
