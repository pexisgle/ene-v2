//! Approval rules and the answers a person may give in conversation. An
//! approval is bound to the exact [`PermissionIntent`] a tool declares.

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

/// What a call may do, from what its tool declares.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Risk {
    /// The call changes nothing, so no rule needs to match it.
    ReadOnly,
    /// The call may change something, so the mode decides.
    Change,
    /// The call runs a command, which is approved per command.
    Command,
}

/// What a call belongs to. Its approval and what a person allowed for it end
/// with it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Scope {
    /// The dialogue turn that answers one utterance, and nothing after it.
    Turn(String),
    /// One instruction of a work run.
    Run(String),
}

impl Scope {
    /// The id of the turn or the run, as the host keeps it.
    pub fn id(&self) -> &str {
        match self {
            Self::Turn(id) | Self::Run(id) => id,
        }
    }
}

/// One thing a call acts on, declared by the tool; a rule pattern never sees
/// anything inferred from argument names.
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

/// One call as it will be executed, with what its tool declares: two intents of
/// one call are equal, so the approval bound to one covers the other.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PermissionIntent {
    receiver: String,
    operation: String,
    arguments: Map<String, Value>,
    read_only: bool,
    subjects: Vec<Subject>,
    device: Option<(String, u64)>,
    /// Presentation only: never matched, and left out of the policy model's
    /// payload, since the receiver writes it.
    #[serde(skip)]
    title: String,
    #[serde(skip)]
    receiver_label: String,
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
            read_only: false,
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

    /// Declares that the call changes nothing, unless it also carries a command.
    #[must_use]
    pub const fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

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

    /// The card's title; presentation only.
    #[must_use]
    pub fn titled(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// The receiver as a person knows it, where its identity would say nothing.
    #[must_use]
    pub fn known_as(mut self, label: impl Into<String>) -> Self {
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

    /// A call that carries a command is a command, whatever its tool declared.
    pub fn risk(&self) -> Risk {
        let runs = |subject: &Subject| matches!(subject, Subject::Command(_));
        if self.subjects.iter().any(runs) {
            Risk::Command
        } else if self.read_only {
            Risk::ReadOnly
        } else {
            Risk::Change
        }
    }

    pub fn subjects(&self) -> &[Subject] {
        &self.subjects
    }

    pub const fn device(&self) -> Option<&(String, u64)> {
        self.device.as_ref()
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn receiver_label(&self) -> &str {
        &self.receiver_label
    }
}

/// A declared path as the workspace opens it, so no spelling escapes a rule:
/// `\` folds to `/` and `.` or empty segments drop, while a leading `/` or
/// UNC `//` stays and `..` stays as written (an allow already refuses it).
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

/// A saved rule: `receiver: operation(pattern)` with an effect, bound to
/// exactly `arguments` when they are set.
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
    /// A rule read back from storage; an allow whose arguments do not parse is
    /// dropped, not read as allowing any arguments.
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

    /// Whether this rule covers `intent`. An allow must cover every subject
    /// and never one that climbs out with `..`; an ask or deny needs only one,
    /// so a call cannot hide a subject from it. A call that runs a command is
    /// allowed only by an allow bound to its exact arguments: an allow for the
    /// tool alone would cover every command.
    pub fn matches(&self, intent: &PermissionIntent) -> bool {
        if self.effect == RuleEffect::Allow
            && self.arguments.is_none()
            && intent.risk() == Risk::Command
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
        // An allow stays case-sensitive, the person's own statement of what may
        // run unattended. An ask or deny folds Windows separators and matches
        // case-insensitively, as the file systems of Windows and macOS read a
        // name, so a deny meant to catch `del C:\*` catches `del C:/tmp/x` too.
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

/// A pattern or a subject with `\` folded to `/`: a rule typed with Windows
/// separators would otherwise read as an escape and match nothing.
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
        None if intent.risk() == Risk::ReadOnly => Gate::Allow,
        None if mode == Mode::Auto => Gate::Assess,
        None => Gate::Ask,
    }
}

/// "Allow for this scope": one call of one dialogue turn or work run, until a
/// receiver changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Grant {
    pub companion: String,
    pub scope: Scope,
    pub receiver: String,
    pub operation: String,
    /// The device activation the call was bound to, when it was one.
    pub device: Option<String>,
}

impl Grant {
    #[must_use]
    pub fn of(companion: &str, scope: &Scope, intent: &PermissionIntent) -> Self {
        Self {
            companion: companion.to_owned(),
            scope: scope.clone(),
            receiver: intent.receiver().to_owned(),
            operation: intent.operation().to_owned(),
            device: intent.device().map(|(device, _)| device.clone()),
        }
    }

    /// Whether the call belongs to this turn or run of `companion`.
    pub fn belongs_to(&self, companion: &str, scope: &Scope) -> bool {
        self.companion == companion && self.scope == *scope
    }
}

/// Whether a grant may cover `intent`: never a command (approved per command),
/// and never where an ask rule still asks.
pub fn grant_applies(intent: &PermissionIntent, rules: &[Rule]) -> bool {
    intent.risk() != Risk::Command && ruled(intent, rules) != Some(RuleEffect::Ask)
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

/// Reads a direct message as an approval answer: only a bare word or
/// `承認 <id>` / `拒否 <id>` counts, so an ordinary sentence never decides.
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

    fn intent(receiver: &str, operation: &str, arguments: Value) -> PermissionIntent {
        let Value::Object(arguments) = arguments else {
            panic!("object required");
        };
        PermissionIntent::new(receiver, operation, arguments).expect("valid intent")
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

    /// A call declaring each given path as a subject.
    fn path(declared: &[&str]) -> PermissionIntent {
        let mut call = intent("workspace/local", "work.read", json!({}));
        for spelling in declared {
            call = call.subject(Subject::Path((*spelling).into()));
        }
        call
    }

    /// A call declaring the command `argv`, with the arguments a rule binds to.
    fn cmd(argv: &[&str]) -> PermissionIntent {
        let command = Subject::Command(argv.iter().map(|arg| (*arg).to_owned()).collect());
        let arguments = json!({"command": argv.join(" ")});
        intent("workspace/local", "work.run", arguments).subject(command)
    }

    fn gate(call: &PermissionIntent, rules: &[Rule]) -> Gate {
        evaluate(call, rules, Mode::Standard)
    }

    fn one(call: &PermissionIntent, rule: &Rule) -> Gate {
        gate(call, std::slice::from_ref(rule))
    }

    /// An allow covers the receiver it names and every declared subject, and
    /// stays exact about case; a pattern sees only declared subjects.
    #[test]
    fn an_allow_covers_its_receiver_and_every_declared_subject() {
        for (call, pattern, expected) in [
            (path(&["private/notes.md"]), "private/*", Gate::Allow),
            (path(&["./private//notes.md"]), "private/*", Gate::Allow),
            (path(&[r".\private\notes.md"]), "private/*", Gate::Allow),
            (path(&["src/../.env"]), "src/**", Gate::Ask),
            (path(&["src/a", "b"]), "src/**", Gate::Ask),
            (path(&["src/a", "src/b"]), "src/**", Gate::Allow),
            (path(&[]), "src/**", Gate::Ask),
            (path(&["Secrets/KEY.txt"]), "secrets/*.txt", Gate::Ask),
            (path(&["Secrets/KEY.txt"]), "Secrets/KEY.txt", Gate::Allow),
        ] {
            let allow = [rule("work.*", pattern, RuleEffect::Allow)];
            assert_eq!(gate(&call, &allow), expected, "{pattern}");
        }
        let allow = Rule {
            receiver: "mcp/a".into(),
            ..rule("create_issue", "", RuleEffect::Allow)
        };
        let inside = intent("mcp/a", "create_issue", json!({}));
        let outside = intent("mcp/b", "create_issue", json!({}));
        assert_eq!(one(&inside, &allow), Gate::Allow);
        assert_eq!(one(&outside, &allow), Gate::Ask);
    }

    /// An ask or a deny needs only one subject to match, folds Windows
    /// separators and case as the file systems do, and keeps matching when its
    /// pattern does not parse. Deny rows run in the standard mode, ask rows in
    /// full, so a rule that stopped matching would change the gate.
    #[test]
    fn an_ask_or_deny_catches_a_subject_however_it_is_spelled() {
        for (call, pattern, expected) in [
            (path(&["a", ".env"]), "*.env", Gate::Deny),
            (cmd(&["cat", ".env"]), "*.env", Gate::Deny),
            (cmd(&["cat", ".env"]), "[", Gate::Deny),
            (path(&[r"secrets\key.txt"]), r"secrets\*.txt", Gate::Deny),
            (path(&[r"secrets\key.txt"]), "secrets/*.txt", Gate::Deny),
            (path(&["Secrets/KEY.txt"]), "secrets/*.txt", Gate::Deny),
            (cmd(&["del", r"C:\tmp\x.txt"]), r"del C:\*", Gate::Deny),
            (cmd(&["del", r"C:\tmp\x.txt"]), "del C:/*", Gate::Deny),
            (cmd(&["del", r"C:\tmp\x.txt"]), r"del D:\*", Gate::Ask),
            (path(&["/./etc/hosts"]), "/etc/*", Gate::Deny),
            (path(&[]), "*.env", Gate::Ask),
        ] {
            let rules = [rule("work.*", pattern, RuleEffect::Deny)];
            assert_eq!(gate(&call, &rules), expected, "{pattern}");
        }
        for (call, pattern, expected) in [
            (path(&["a", ".env"]), "*.env", Gate::Ask),
            (cmd(&["cat", ".env"]), "[", Gate::Ask),
            (path(&[r"secrets\key.txt"]), r"secrets\*.txt", Gate::Ask),
            (path(&["Secrets/KEY.txt"]), "secrets/*.txt", Gate::Ask),
            (cmd(&["del", r"C:\tmp\x.txt"]), r"del C:\*", Gate::Ask),
        ] {
            let rules = [rule("work.*", pattern, RuleEffect::Ask)];
            assert_eq!(evaluate(&call, &rules, Mode::Full), expected, "{pattern}");
        }
        let unread = [rule("work.*", "[", RuleEffect::Allow)];
        assert_eq!(gate(&path(&["a", ".env"]), &unread), Gate::Ask);
        assert!(valid_pattern(r"secrets\*.txt") && !valid_pattern("["));
    }

    #[test]
    fn a_declared_path_is_one_text_however_it_is_spelled() {
        for (spelled, normalized) in [
            ("private/notes.md", "private/notes.md"),
            ("./private/notes.md", "private/notes.md"),
            ("././private/notes.md", "private/notes.md"),
            ("private/./notes.md", "private/notes.md"),
            ("private//notes.md", "private/notes.md"),
            (r"private\notes.md", "private/notes.md"),
            (r".\private\notes.md", "private/notes.md"),
            ("/./etc/hosts", "/etc/hosts"),
            ("//etc/hosts", "//etc/hosts"),
            (r"\\server\share\.\x", "//server/share/x"),
            (r"C:\tmp\.\x.txt", "C:/tmp/x.txt"),
            ("C://tmp//x.txt", "C:/tmp/x.txt"),
            ("src/../.env", "src/../.env"),
            (".", ""),
        ] {
            assert_eq!(normalized_path(spelled), normalized, "{spelled}");
            let call = path(&[spelled]);
            assert_eq!(call.subjects(), [Subject::Path(normalized.into())]);
        }
    }

    /// A command is approved per command, not per tool: an allow for the tool
    /// covers no command, only one bound to the exact arguments does, and a
    /// call that runs a command is a command whatever its tool declared.
    #[test]
    fn a_command_is_approved_per_command() {
        // An argument named `command` is no command: the tool declares them.
        let guessed = intent("workspace/local", "work.run", json!({"command": "ls"}));
        assert_eq!(guessed.risk(), Risk::Change);
        assert!(rule("work.run", "", RuleEffect::Allow).matches(&guessed));
        let ls = cmd(&["ls"]);
        let bare = rule("work.run", "", RuleEffect::Allow);
        assert_eq!(one(&ls, &bare), Gate::Ask);
        let bound = Rule {
            arguments: Some(ls.arguments().clone()),
            ..bare
        };
        assert_eq!(one(&ls, &bound), Gate::Allow);
        assert_eq!(one(&cmd(&["rm", "-rf", "."]), &bound), Gate::Ask);
        let running = cmd(&["rm", "-rf", "build"]).read_only(true);
        assert_eq!(running.risk(), Risk::Command);
        assert_eq!(gate(&running, &[]), Gate::Ask);
        assert_eq!(evaluate(&running, &[], Mode::Auto), Gate::Assess);
        let reading = path(&["notes.md"]).read_only(true);
        assert_eq!(reading.risk(), Risk::ReadOnly);
        assert_eq!(gate(&reading, &[]), Gate::Allow);
    }

    #[test]
    fn the_strongest_rule_decides_and_the_mode_only_where_none_matches() {
        let write = intent("workspace/local", "work.write", json!({}));
        let write = write.subject(Subject::Path("notes.md".into()));
        let read = intent("workspace/local", "work.read", json!({}))
            .subject(Subject::Path("notes.md".into()))
            .read_only(true);
        for (mode, expected) in [
            (Mode::Standard, Gate::Ask),
            (Mode::Auto, Gate::Assess),
            (Mode::Full, Gate::Allow),
        ] {
            assert_eq!(evaluate(&write, &[], mode), expected, "{mode:?}");
            assert_eq!(evaluate(&read, &[], mode), Gate::Allow, "{mode:?}");
        }
        let allow = rule("work.write", "", RuleEffect::Allow);
        let ask = rule("work.*", "", RuleEffect::Ask);
        let deny = rule("work.write", "*.md", RuleEffect::Deny);
        assert_eq!(one(&write, &allow), Gate::Allow);
        assert_eq!(gate(&write, &[allow.clone(), ask.clone()]), Gate::Ask);
        assert_eq!(gate(&write, &[allow, ask.clone(), deny]), Gate::Deny);
        assert_eq!(evaluate(&read, &[ask], Mode::Full), Gate::Ask);
        // An operation name matches exactly or by a trailing `*`.
        let call = intent("workspace/local", "mcp.github.create_issue", json!({}));
        for (pattern, expected) in [
            ("mcp.github.*", Gate::Allow),
            ("mcp.github.create_issue", Gate::Allow),
            ("mcp.github", Gate::Ask),
            ("", Gate::Ask),
        ] {
            let rules = [rule(pattern, "", RuleEffect::Allow)];
            assert_eq!(gate(&call, &rules), expected, "{pattern}");
        }
    }

    #[test]
    fn saved_rules_drop_an_allow_whose_arguments_do_not_parse() {
        let saved = |json: &str, effect| Rule::saved("mcp/a", "create_issue", "", json, effect);
        for (json, effect, kept) in [
            ("", RuleEffect::Allow, true),
            ("not json", RuleEffect::Allow, false),
            ("not json", RuleEffect::Ask, true),
            ("not json", RuleEffect::Deny, true),
            (r#"{"command":"ls"}"#, RuleEffect::Allow, true),
        ] {
            assert_eq!(saved(json, effect).is_some(), kept, "{json}");
        }
        let empty = saved("", RuleEffect::Allow).expect("kept");
        assert_eq!(empty.arguments, None);
        let bound = saved(r#"{"command":"ls"}"#, RuleEffect::Allow).expect("kept");
        assert_eq!(
            bound.arguments.as_ref(),
            json!({"command": "ls"}).as_object()
        );
        let call = intent("mcp/a", "create_issue", json!({}));
        assert_eq!(gate(&call, &[empty]), Gate::Allow);
    }

    /// A grant repeats one call of one turn or run: never another scope,
    /// operation, receiver or device, never a call that carries a command, and
    /// never where an ask rule still asks.
    #[test]
    fn a_grant_applies_to_one_call_of_one_scope() {
        let click = intent("mcp/server-a", "click", json!({}));
        let script = cmd(&["rm", "-rf", "/"]);
        let ask = [rule("click", "", RuleEffect::Ask)];
        for (call, rules, applies) in [
            (&click, &[][..], true),
            (&script, &[][..], false),
            (&click, &ask[..], false),
        ] {
            assert_eq!(grant_applies(call, rules), applies, "{call:?}");
        }
        let run = Scope::Run("run".into());
        let grant = Grant::of("ene", &run, &click);
        assert_eq!(grant, Grant::of("ene", &run, &click));
        let typed = intent("mcp/server-a", "type", json!({}));
        let elsewhere = intent("mcp/other", "click", json!({}));
        let on_laptop = click.clone().on_device("laptop", 1);
        for other in [
            Grant::of("ene", &Scope::Run("other".into()), &click),
            Grant::of("ene", &Scope::Turn("run".into()), &click),
            Grant::of("ene", &run, &typed),
            Grant::of("ene", &run, &elsewhere),
            Grant::of("ene", &run, &on_laptop),
            Grant::of("other", &run, &click),
        ] {
            assert_ne!(grant, other);
        }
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
        let plain = path(&["a.md"]);
        let dressed = plain
            .clone()
            .titled("ファイルを編集")
            .known_as("ホストの作業フォルダー");
        assert_eq!(plain.title(), "");
        assert_eq!(dressed.title(), "ファイルを編集");
        assert_eq!(dressed.receiver_label(), "ホストの作業フォルダー");
        let deny = [rule("work.*", "*.md", RuleEffect::Deny)];
        for mode in [Mode::Standard, Mode::Auto, Mode::Full] {
            assert_eq!(
                evaluate(&plain, &deny, mode),
                evaluate(&dressed, &deny, mode)
            );
        }
        let run = Scope::Run("run".into());
        assert_eq!(
            Grant::of("ene", &run, &plain),
            Grant::of("ene", &run, &dressed)
        );
        // The policy model never sees display text.
        let payload = |call: &PermissionIntent| assessment::payload(call, "request", "policy");
        assert_eq!(payload(&plain)?, payload(&dressed)?);
        Ok(())
    }

    #[test]
    fn dialogue_answers_are_bare_words_or_name_a_card() {
        let answer = |allow, id: Option<&str>| DialogueAnswer {
            allow,
            id: id.map(str::to_owned),
        };
        for (text, expected) in [
            ("承認", Some(answer(true, None))),
            ("いいよ", Some(answer(true, None))),
            ("進めて", Some(answer(true, None))),
            ("Yes。", Some(answer(true, None))),
            (" go ahead. ", Some(answer(true, None))),
            ("やめて", Some(answer(false, None))),
            ("承認 card-1", Some(answer(true, Some("card-1")))),
            ("いいよ、ついでにメールも", None),
            ("approve card-1 please", None),
            ("ok", None),
        ] {
            assert_eq!(dialogue_answer(text), expected, "{text}");
        }
    }
}
