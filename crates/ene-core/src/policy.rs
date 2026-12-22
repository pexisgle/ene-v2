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

/// One thing a call acts on, declared by the tool that offers it. Nothing is
/// inferred from argument names: a rule pattern only ever sees what a tool
/// declares here.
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
    /// The text a rule pattern is matched against, and the line the card shows.
    pub fn text(&self) -> String {
        match self {
            Self::Path(path) | Self::Url(path) => path.clone(),
            Self::Command(argv) => argv.join(" "),
        }
    }
}

/// One call a companion wants to make, as it will be executed, together with
/// what the tool offering it declares about it. Equality is the call's identity.
#[derive(Clone, Debug, Serialize)]
pub struct PermissionIntent {
    receiver: String,
    operation: String,
    arguments: Map<String, Value>,
    risk: Risk,
    subjects: Vec<Subject>,
    device: Option<(String, u64)>,
    /// Presentation only: never matched, ruled on or verified, and left out of
    /// the policy model's payload.
    #[serde(skip)]
    title: String,
    #[serde(skip)]
    receiver_label: String,
}

impl PartialEq for PermissionIntent {
    /// The call's identity, without its title or receiver label.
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

    /// Declares one thing the call acts on, normalizing a declared path.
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

    /// The title the card shows. Presentation only, like the receiver label.
    #[must_use]
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// The receiver as a person knows it, where its identity would say nothing.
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

    /// Whether the call runs a command, which is approved per command, not per
    /// tool.
    pub fn runs_command(&self) -> bool {
        self.subjects
            .iter()
            .any(|subject| matches!(subject, Subject::Command(_)))
    }

    /// The card's title. Presentation only; see [`Self::title`].
    pub fn title_text(&self) -> &str {
        &self.title
    }

    /// The receiver as a person knows it. Presentation only; see [`Self::receiver_label`].
    pub fn receiver_label_text(&self) -> &str {
        &self.receiver_label
    }
}

/// A declared path as the workspace opens it, so no rule is escaped by its
/// spelling: `\` is folded to `/`, and every `.` or empty segment is dropped, so
/// `././private/x`, `private/./x` and `private//x` are one text. A leading `/`,
/// and the `//` of a UNC path, stays, so an absolute path is never read as a
/// relative one. `..` stays as written: an allow already refuses it.
fn normalized_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    let (root, rest) = match path.strip_prefix("//") {
        Some(rest) => ("//", rest),
        None => match path.strip_prefix('/') {
            Some(rest) => ("/", rest),
            None => ("", path.as_str()),
        },
    };
    let kept: Vec<&str> = rest
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    let mut normalized = String::with_capacity(path.len());
    normalized.push_str(root);
    normalized.push_str(&kept.join("/"));
    normalized
}

/// A saved rule: `receiver: operation(pattern)` with an effect, bound to exactly
/// `arguments` when they are set.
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
    /// A call that runs a command is allowed only by an allow bound to its exact
    /// arguments: an allow for the tool alone would cover every command.
    pub fn matches(&self, intent: &PermissionIntent) -> bool {
        if self.effect == RuleEffect::Allow && self.arguments.is_none() && intent.runs_command() {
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
        // An allow stays case-sensitive and reads its subjects as declared,
        // since it is the person's own statement of what may run unattended. An
        // ask or a deny reads both the pattern and the subject with Windows
        // separators folded, and matches as the file systems of Windows and
        // macOS read a name, where case never separates two files: a deny meant
        // to catch `del C:\*` catches `del C:/tmp/x` too.
        let Some(glob) = matcher(&self.pattern, self.effect != RuleEffect::Allow) else {
            return self.effect != RuleEffect::Allow;
        };
        match self.effect {
            RuleEffect::Allow => {
                !subjects.is_empty()
                    && subjects.iter().all(|subject| {
                        !subject.split('/').any(|part| part == "..") && glob.is_match(subject)
                    })
            }
            RuleEffect::Ask | RuleEffect::Deny => subjects
                .iter()
                .any(|subject| glob.is_match(slashed(subject))),
        }
    }
}

/// Whether a rule pattern is well formed.
pub fn valid_pattern(pattern: &str) -> bool {
    pattern.is_empty() || matcher(pattern, false).is_some()
}

/// A pattern or a subject with `\` folded to `/`, the way a declared path is
/// written: a rule typed with Windows separators would otherwise be an escape
/// and match nothing, and a command that names one would never be caught.
fn slashed(text: &str) -> String {
    text.replace('\\', "/")
}

/// The glob a rule pattern names, matched case-sensitively or not.
fn matcher(pattern: &str, case_insensitive: bool) -> Option<globset::GlobMatcher> {
    GlobBuilder::new(&slashed(pattern))
        .case_insensitive(case_insensitive)
        .build()
        .ok()
        .map(|glob| glob.compile_matcher())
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
        None if mode == Mode::Full => Gate::Allow,
        // A call that runs a command is never read-only, whatever the tool that
        // offers it declares: a command is approved per command, on a card.
        None if intent.is_read_only() && !intent.runs_command() => Gate::Allow,
        None if mode == Mode::Auto => Gate::Assess,
        None => Gate::Ask,
    }
}

/// "Allow for this run": the same call of the same run, until a receiver or the
/// device changes.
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
    /// The grant an "allow for this run" records: one call of one run.
    #[must_use]
    pub fn of(companion: &str, run: &str, revision: u64, intent: &PermissionIntent) -> Self {
        Self {
            companion: companion.to_owned(),
            run: run.to_owned(),
            receiver: intent.receiver().to_owned(),
            operation: intent.operation().to_owned(),
            device: intent
                .device()
                .map_or_else(String::new, |(device, _)| device.clone()),
            revision,
        }
    }
}

/// Whether a run grant may apply to `intent` in `run`, which is the same rule for
/// offering a grant and for honouring it: a command is approved per command, an
/// ask rule still asks, and a call outside a run has nothing to cover.
pub fn run_grant_applies(intent: &PermissionIntent, rules: &[Rule], run: &str) -> bool {
    !run.is_empty() && !intent.runs_command() && ruled(intent, rules) != Some(RuleEffect::Ask)
}

/// Whether withdrawing `prefix` covers `receiver`, and the tool servers under it.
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
    const ALLOW: [&str; 8] = [
        "承認",
        "いいよ",
        "いいよ、進めて",
        "進めて",
        "許可",
        "approve",
        "yes",
        "go ahead",
    ];
    const DENY: [&str; 5] = ["拒否", "やめて", "だめ", "deny", "no"];
    let normalized = text
        .trim()
        .trim_end_matches(['。', '!', '！', '.'])
        .to_lowercase();
    if ALLOW.contains(&normalized.as_str()) {
        return Some(DialogueAnswer {
            allow: true,
            id: None,
        });
    }
    if DENY.contains(&normalized.as_str()) {
        return Some(DialogueAnswer {
            allow: false,
            id: None,
        });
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

    /// A call that declares the command `argv`.
    fn command(argv: &[&str]) -> Result<PermissionIntent> {
        intent("work.run", json!({"command": argv.join(" ")})).map(|call| {
            call.subject(Subject::Command(
                argv.iter().map(|arg| (*arg).to_owned()).collect(),
            ))
        })
    }

    /// The gate the standard mode reaches for `call`, and the gate one rule does.
    fn gate(call: &PermissionIntent, rules: &[Rule]) -> Gate {
        evaluate(call, rules, Mode::Standard)
    }

    fn one(call: &PermissionIntent, rule: Rule) -> Gate {
        gate(call, &[rule])
    }

    /// An allow covers the receiver it names and, for a command, the arguments
    /// it names; a pattern sees only declared subjects and must cover every one.
    #[test]
    fn an_allow_covers_its_receiver_its_subjects_and_a_commands_arguments() -> Result<()> {
        let mcp = |receiver: &str| PermissionIntent::new(receiver, "create_issue", Map::new());
        let allow = Rule {
            receiver: "mcp/a".into(),
            ..rule("create_issue", "", RuleEffect::Allow)
        };
        assert_eq!(one(&mcp("mcp/a")?, allow.clone()), Gate::Allow);
        assert_eq!(one(&mcp("mcp/b")?, allow), Gate::Ask, "another receiver");
        // An argument named `command` is no command: the tool declares them.
        let guessed = intent("work.run", json!({"command": "ls"}))?;
        let bare = rule("work.run", "", RuleEffect::Allow);
        assert!(!guessed.runs_command(), "a tool declares its commands");
        assert!(bare.matches(&guessed), "no declared command, no command");
        let ls = command(&["ls"])?;
        assert!(
            !bare.matches(&ls),
            "an allow for the tool covers no command"
        );
        let bound = Rule {
            arguments: Some(ls.arguments().clone()),
            ..bare
        };
        assert!(bound.matches(&ls));
        assert!(
            !bound.matches(&command(&["rm", "-rf", "."])?),
            "another command"
        );
        // A pattern sees only declared subjects, and an allow covers them all.
        let src = [rule("work.*", "src/**", RuleEffect::Allow)];
        let inside = intent("work.write", json!({"path": "./src\\lib.rs"}))?
            .subject(Subject::Path("./src\\lib.rs".into()));
        assert_eq!(gate(&inside, &src), Gate::Allow, "normalized path");
        let escape = intent("work.write", json!({"path": "src/../.env"}))?
            .subject(Subject::Path("src/../.env".into()));
        let mixed = intent("work.move", json!({"from": "src/a", "to": "b"}))?
            .subject(Subject::Path("src/a".into()))
            .subject(Subject::Path("b".into()));
        let undeclared = intent("work.write", json!({"path": "secret/.env"}))?;
        for call in [escape, mixed, undeclared] {
            assert_eq!(gate(&call, &src), Gate::Ask, "{call:?}");
        }
        Ok(())
    }

    /// A deny or an ask needs only one subject to match, so a call cannot hide
    /// one from it, and a pattern that does not parse never allows.
    #[test]
    fn a_deny_or_ask_rule_catches_any_subject_and_an_invalid_pattern_never_allows() -> Result<()> {
        let mixed = intent("work.move", json!({"from": "a", "to": ".env"}))?
            .subject(Subject::Path("a".into()))
            .subject(Subject::Path(".env".into()));
        let command = intent("work.bash", json!({}))?
            .subject(Subject::Command(vec!["cat".into(), ".env".into()]));
        let undeclared = intent("work.write", json!({"path": "secret/.env"}))?;
        assert!(
            !rule("work.*", "*.env", RuleEffect::Deny).matches(&undeclared),
            "no subject"
        );
        for (effect, expected) in [(RuleEffect::Deny, Gate::Deny), (RuleEffect::Ask, Gate::Ask)] {
            let caught = [rule("work.*", "*.env", effect)];
            assert_eq!(
                evaluate(&mixed, &caught, Mode::Full),
                expected,
                "{effect:?}"
            );
            assert_eq!(evaluate(&command, &caught, Mode::Full), expected, "argv");
        }
        // An operation name matches exactly or by a trailing `*`.
        let call = intent("mcp.github.create_issue", json!({}))?;
        for (pattern, expected) in [
            ("mcp.github.*", Gate::Allow),
            ("mcp.github.create_issue", Gate::Allow),
            ("mcp.github", Gate::Ask),
            ("", Gate::Ask),
        ] {
            let reached = one(&call, rule(pattern, "", RuleEffect::Allow));
            assert_eq!(reached, expected, "{pattern}");
        }
        assert!(!valid_pattern("["));
        for (effect, expected) in [
            (RuleEffect::Allow, Gate::Ask),
            (RuleEffect::Ask, Gate::Ask),
            (RuleEffect::Deny, Gate::Deny),
        ] {
            // A pattern that does not parse never allows.
            let broken = one(&command, rule("work.*", "[", effect));
            assert_eq!(broken, expected, "{effect:?}");
        }
        Ok(())
    }

    /// Deny beats ask beats allow, and the mode decides only where no rule
    /// matches.
    #[test]
    fn the_strongest_rule_decides_and_the_mode_only_where_none_matches() -> Result<()> {
        let write = intent("work.write", json!({"path": "notes.md"}))?
            .subject(Subject::Path("notes.md".into()));
        let read = intent("work.read", json!({"path": "notes.md"}))?
            .subject(Subject::Path("notes.md".into()))
            .risk(Risk::ReadOnly);
        assert!(read.is_read_only() && !write.is_read_only());
        for (mode, expected) in [
            (Mode::Standard, Gate::Ask),
            (Mode::Auto, Gate::Assess),
            (Mode::Full, Gate::Allow),
        ] {
            let reaching = evaluate(&write, &[], mode);
            assert_eq!(reaching, expected, "{mode:?}");
            // A read-only call needs no rule, in any mode.
            let read_only = evaluate(&read, &[], mode);
            assert_eq!(read_only, Gate::Allow, "{mode:?}");
        }
        let allow = rule("work.write", "", RuleEffect::Allow);
        let ask = rule("work.*", "", RuleEffect::Ask);
        let deny = rule("work.write", "*.md", RuleEffect::Deny);
        assert_eq!(one(&write, allow.clone()), Gate::Allow);
        assert_eq!(gate(&write, &[allow.clone(), ask.clone()]), Gate::Ask);
        assert_eq!(gate(&write, &[allow, ask.clone(), deny]), Gate::Deny);
        assert_eq!(evaluate(&read, &[ask], Mode::Full), Gate::Ask, "ask wins");
        Ok(())
    }

    /// A call that runs a command is never read-only, whatever the tool offering
    /// it declares: a command is approved per command, so it raises a card.
    #[test]
    fn a_read_only_call_that_runs_a_command_still_asks() -> Result<()> {
        let running = intent("work.run", json!({"command": "rm -rf build"}))?
            .risk(Risk::ReadOnly)
            .subject(Subject::Command(vec![
                "rm".into(),
                "-rf".into(),
                "build".into(),
            ]));
        assert!(running.is_read_only(), "the tool declared it so");
        assert!(running.runs_command(), "but it runs a command");
        assert_eq!(gate(&running, &[]), Gate::Ask);
        assert_eq!(evaluate(&running, &[], Mode::Auto), Gate::Assess);
        // A read-only call that runs nothing keeps the shortcut.
        let reading = intent("work.read", json!({"path": "notes.md"}))?
            .risk(Risk::ReadOnly)
            .subject(Subject::Path("notes.md".into()));
        assert_eq!(gate(&reading, &[]), Gate::Allow);
        Ok(())
    }

    /// A declared path is one text however it is spelled, so `./`, a `.` segment
    /// or a doubled separator cannot spell its way past a rule: what a person
    /// denies, asks about or allows is what the workspace opens.
    #[test]
    fn a_declared_path_is_one_text_however_it_is_spelled() -> Result<()> {
        let spellings = [
            "private/notes.md",
            "./private/notes.md",
            "././private/notes.md",
            "private/./notes.md",
            "private//notes.md",
            "./private//./notes.md",
            r"private\notes.md",
            r".\private\notes.md",
        ];
        for spelling in spellings {
            let call = intent("work.read", json!({"path": spelling}))?
                .subject(Subject::Path(spelling.into()));
            assert_eq!(
                call.subjects(),
                [Subject::Path("private/notes.md".into())],
                "{spelling}"
            );
            for (effect, expected) in [
                (RuleEffect::Deny, Gate::Deny),
                (RuleEffect::Ask, Gate::Ask),
                (RuleEffect::Allow, Gate::Allow),
            ] {
                let cover = [rule("work.read", "private/*", effect)];
                assert_eq!(gate(&call, &cover), expected, "{spelling} {effect:?}");
            }
        }
        Ok(())
    }

    /// The root of an absolute, drive or UNC path is what keeps it that: folding
    /// a separator or dropping a `.` segment never turns one into a path inside
    /// the workspace.
    #[test]
    fn an_absolute_drive_or_unc_path_keeps_its_root() -> Result<()> {
        for (spelled, normalized) in [
            ("/./etc/hosts", "/etc/hosts"),
            ("//etc/hosts", "//etc/hosts"),
            ("././etc/hosts", "etc/hosts"),
            ("etc//hosts", "etc/hosts"),
            (r"\\server\share\.\x", "//server/share/x"),
            (r"C:\tmp\.\x.txt", "C:/tmp/x.txt"),
            ("C://tmp//x.txt", "C:/tmp/x.txt"),
            ("src/../.env", "src/../.env"),
            (".", ""),
        ] {
            assert_eq!(normalized_path(spelled), normalized, "{spelled}");
        }
        // An absolute path is still caught by a rule about absolute paths.
        let outside = intent("work.read", json!({"path": "/./etc/hosts"}))?
            .subject(Subject::Path("/./etc/hosts".into()));
        assert_eq!(
            outside.subjects(),
            [Subject::Path("/etc/hosts".into())],
            "still absolute"
        );
        let denied = [rule("work.*", "/etc/*", RuleEffect::Deny)];
        assert_eq!(gate(&outside, &denied), Gate::Deny);
        Ok(())
    }

    #[test]
    fn saved_rules_drop_an_allow_whose_arguments_do_not_parse() -> Result<()> {
        let saved = |arguments_json: &str, effect| {
            Rule::saved("mcp/a", "create_issue", "", arguments_json, effect)
        };
        let allow = saved("", RuleEffect::Allow).ok_or_else(|| anyhow::anyhow!("kept"))?;
        assert_eq!(allow.arguments, None, "no bound arguments to read");
        // An unreadable allow would allow any arguments, so it is dropped.
        assert!(saved("not json", RuleEffect::Allow).is_none());
        for effect in [RuleEffect::Ask, RuleEffect::Deny] {
            let kept = saved("not json", effect).ok_or_else(|| anyhow::anyhow!("kept"))?;
            assert_eq!(kept.arguments, None, "{effect:?} keeps asking or denying");
        }
        let bound = saved(r#"{"command":"ls"}"#, RuleEffect::Allow)
            .ok_or_else(|| anyhow::anyhow!("kept"))?;
        assert_eq!(
            bound.arguments,
            json!({"command": "ls"}).as_object().cloned()
        );
        // A saved rule reaches the gate as it was saved.
        let call = PermissionIntent::new("mcp/a", "create_issue", Map::new())?;
        assert_eq!(one(&call, allow), Gate::Allow);
        Ok(())
    }

    /// A run grant repeats one call of one run: never another run, operation,
    /// receiver or device, never a call that carries a command, and never where
    /// an ask rule still asks.
    #[test]
    fn a_run_grant_applies_to_one_call_of_one_run() -> Result<()> {
        let click = PermissionIntent::new("mcp/server-a", "click", Map::new())?;
        let script = command(&["rm", "-rf", "/"])?;
        let ask = [rule("click", "", RuleEffect::Ask)];
        for (call, rules, run, applies) in [
            (&click, &[][..], "run", true),
            (&script, &[][..], "run", false),
            (&click, &ask[..], "run", false),
            (&click, &[][..], "", false),
        ] {
            assert_eq!(run_grant_applies(call, rules, run), applies, "{call:?}");
        }
        let grant = RunGrant::of("ene", "run", 7, &click);
        let built = (grant.companion.as_str(), grant.run.as_str(), grant.revision);
        assert_eq!(built, ("ene", "run", 7));
        assert_eq!(grant.receiver, "mcp/server-a");
        assert_eq!(
            (grant.operation.as_str(), grant.device.as_str()),
            ("click", "")
        );
        // Another run, call, receiver, device, companion or revision is another
        // grant, and only an exact one covers.
        let typed = PermissionIntent::new("mcp/server-a", "type", Map::new())?;
        let elsewhere = PermissionIntent::new("mcp/other", "click", Map::new())?;
        let on_laptop = click.clone().on_device("laptop", 1);
        for other in [
            RunGrant::of("ene", "other", 7, &click),
            RunGrant::of("ene", "run", 7, &typed),
            RunGrant::of("ene", "run", 7, &elsewhere),
            RunGrant::of("ene", "run", 7, &on_laptop),
            RunGrant::of("other", "run", 7, &click),
            RunGrant::of("ene", "run", 6, &click),
        ] {
            assert_ne!(grant, other, "another call of the run");
        }
        Ok(())
    }

    #[test]
    fn a_withdrawn_prefix_covers_its_receiver_and_its_servers() {
        for (receiver, covered) in [
            ("mcp/a", true),
            ("mcp/a.files", true),
            ("mcp/ab", false),
            ("other/mcp/a", false),
        ] {
            assert_eq!(receiver_covered("mcp/a", receiver), covered, "{receiver}");
        }
    }

    #[test]
    fn presentation_text_changes_no_decision() -> Result<()> {
        let plain =
            intent("work.write", json!({"path": "a.md"}))?.subject(Subject::Path("a.md".into()));
        let dressed = plain
            .clone()
            .title("ファイルを編集")
            .receiver_label("ホストの作業フォルダー");
        assert_eq!(plain, dressed, "display text is not the call's identity");
        let titles = (plain.title_text(), dressed.title_text());
        assert_eq!(titles, ("", "ファイルを編集"));
        assert_eq!(dressed.receiver_label_text(), "ホストの作業フォルダー");
        let deny = [rule("work.*", "*.md", RuleEffect::Deny)];
        for mode in [Mode::Standard, Mode::Auto, Mode::Full] {
            let bare = evaluate(&plain, &deny, mode);
            assert_eq!(bare, evaluate(&dressed, &deny, mode), "{mode:?}");
        }
        let grant = |call: &PermissionIntent| RunGrant::of("ene", "run", 7, call);
        assert_eq!(grant(&plain), grant(&dressed));
        // The policy model never sees display text.
        let plain_payload = assessment::payload(&plain, "request", "policy")?;
        assert_eq!(
            plain_payload,
            assessment::payload(&dressed, "request", "policy")?
        );
        Ok(())
    }

    #[test]
    fn dialogue_answers_are_bare_words_or_name_a_card() {
        for text in ["承認", "いいよ", "進めて", "Yes。", " go ahead. "] {
            let answer = dialogue_answer(text);
            assert!(answer.clone().is_some_and(|answer| answer.allow), "{text}");
            assert!(answer.is_some_and(|answer| answer.id.is_none()), "{text}");
        }
        assert_eq!(dialogue_answer("やめて").map(|a| a.allow), Some(false));
        let named = DialogueAnswer {
            allow: true,
            id: Some("card-1".into()),
        };
        assert_eq!(dialogue_answer("承認 card-1"), Some(named));
        // An ordinary sentence never stands in for a decision.
        for text in ["いいよ、ついでにメールも", "approve card-1 please", "ok"] {
            assert_eq!(dialogue_answer(text), None, "{text}");
        }
    }

    /// A pattern is read the way a declared path is written: a rule typed with
    /// Windows separators matches the `/` a subject normalises to, instead of
    /// reading as an escape and matching nothing.
    #[test]
    fn a_pattern_typed_with_windows_separators_matches_the_declared_path() -> Result<()> {
        let secret = intent("work.read", json!({"path": "secrets/key.txt"}))?
            .subject(Subject::Path(r"secrets\key.txt".into()));
        assert!(valid_pattern(r"secrets\*.txt"), "a rule the editor accepts");
        for (pattern, reached) in [
            // Read as an escape, `\*` would be a literal star and match nothing.
            (r"secrets\*", Gate::Deny),
            (r"secrets\*.txt", Gate::Deny),
            (r"other\*.txt", Gate::Ask),
        ] {
            let rules = [rule("work.*", pattern, RuleEffect::Deny)];
            assert_eq!(gate(&secret, &rules), reached, "{pattern}");
        }
        // Both spellings of the same pattern cover the same call.
        let windows = [rule("work.*", r"secrets\*.txt", RuleEffect::Ask)];
        let slashes = [rule("work.*", "secrets/*.txt", RuleEffect::Ask)];
        assert_eq!(gate(&secret, &windows), gate(&secret, &slashes));
        Ok(())
    }

    /// A deny or an ask matches as the file systems of Windows and macOS read a
    /// name, where case never separates two files; an allow is the person's own
    /// statement and stays exact.
    #[test]
    fn an_ask_or_deny_matches_case_insensitively_and_an_allow_does_not() -> Result<()> {
        let upper = intent("work.read", json!({"path": "Secrets/KEY.txt"}))?
            .subject(Subject::Path("Secrets/KEY.txt".into()));
        for (effect, expected) in [(RuleEffect::Ask, Gate::Ask), (RuleEffect::Deny, Gate::Deny)] {
            let caught = [rule("work.*", "secrets/*.txt", effect)];
            assert_eq!(gate(&upper, &caught), expected, "{effect:?}");
        }
        let allow = [rule("work.*", "secrets/*.txt", RuleEffect::Allow)];
        assert_eq!(gate(&upper, &allow), Gate::Ask, "an allow stays exact");
        let exact = [rule("work.*", "Secrets/KEY.txt", RuleEffect::Allow)];
        assert_eq!(gate(&upper, &exact), Gate::Allow);
        Ok(())
    }

    /// A command names its paths the way the shell that runs it does, so an ask
    /// or a deny folds a command's separators too: a pattern a person typed with
    /// Windows separators catches the command it names.
    #[test]
    fn an_ask_or_deny_catches_a_command_typed_with_windows_separators() -> Result<()> {
        let command = intent("work.powershell", json!({"command": r"del C:\tmp\x.txt"}))?
            .subject(Subject::Command(vec!["del".into(), r"C:\tmp\x.txt".into()]));
        for (effect, expected) in [(RuleEffect::Ask, Gate::Ask), (RuleEffect::Deny, Gate::Deny)] {
            let caught = [rule("work.*", r"del C:\*", effect)];
            assert_eq!(gate(&command, &caught), expected, "{effect:?}");
        }
        // The same rule typed with `/` catches it too: both spellings are one.
        let slashed = [rule("work.*", "del C:/*", RuleEffect::Deny)];
        assert_eq!(gate(&command, &slashed), Gate::Deny);
        let elsewhere = [rule("work.*", r"del D:\*", RuleEffect::Deny)];
        assert_eq!(gate(&command, &elsewhere), Gate::Ask, "another drive");
        Ok(())
    }
}
