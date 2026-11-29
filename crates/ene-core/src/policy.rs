use anyhow::{Result, ensure};
use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

const PATH_KEYS: &[&str] = &["path", "file", "file_path", "directory", "dir"];
const COMMAND_KEYS: &[&str] = &["command", "cmd", "script"];
const URL_KEYS: &[&str] = &["url", "uri", "endpoint"];

/// Destructive shell patterns the host blocks outright, before saved rules.
const DESTRUCTIVE_COMMANDS: &[&str] = &[
    "rm -rf /",
    "rm -fr /",
    "mkfs.",
    ":(){ :|:& };:",
    "format c:",
    "diskpart",
    "bcdedit /delete",
    "del /f /s /q c:\\windows",
    "del /f /s /q c:/windows",
    "remove-item -recurse -force c:\\windows",
    "remove-item -recurse -force c:/windows",
];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Read,
    Write,
    Execute,
    Send,
    Delete,
    Payment,
    System,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleEffect {
    #[default]
    Allow,
    Deny,
    Confirm,
    AskLlm,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Standard,
    FullAccess,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Allow,
    AlwaysAllow,
    Deny,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Target {
    pub receiver: String,
    pub revision: String,
    pub operation: String,
    pub effect: Effect,
    pub device: Option<(String, u64)>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Action {
    target: Target,
    arguments: Map<String, Value>,
}

impl Action {
    pub fn new(target: Target, arguments: Map<String, Value>) -> Result<Self> {
        ensure!(
            !target.receiver.is_empty()
                && !target.revision.is_empty()
                && !target.operation.is_empty(),
            "incomplete operation identity"
        );
        let action = Self { target, arguments };
        ensure!(
            serde_json_canonicalizer::to_vec(&action)?.len() <= 64 * 1024,
            "operation arguments exceed limit"
        );
        Ok(action)
    }

    pub const fn target(&self) -> &Target {
        &self.target
    }

    pub const fn arguments(&self) -> &Map<String, Value> {
        &self.arguments
    }

    pub fn digest(&self) -> Result<String> {
        Ok(hex::encode(Sha256::digest(
            serde_json_canonicalizer::to_vec(self)?,
        )))
    }

    /// Returns the reusable rule digest bound to the exact receiver, revision,
    /// operation, effect, and device identifier (without per-call arguments or
    /// ephemeral device generation). One-shot approval verification still uses
    /// [`Self::digest`], which binds the exact normalized arguments and generation.
    pub fn rule_digest(&self) -> Result<String> {
        let mut target = self.target.clone();
        if let Some((_, generation)) = &mut target.device {
            *generation = 0;
        }
        Ok(hex::encode(Sha256::digest(
            serde_json_canonicalizer::to_vec(&target)?,
        )))
    }

    pub fn verify(&self, expected: &str) -> Result<()> {
        ensure!(
            self.digest()? == expected,
            "operation changed after approval"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Rule {
    pub digest: String,
    #[serde(default)]
    pub operation: Option<String>,
    /// Exact receiver the rule was saved for; empty matches every receiver.
    #[serde(default)]
    pub receiver: Option<String>,
    /// Permission class the rule was saved for; `None` matches every effect.
    #[serde(default)]
    pub effect: Option<Effect>,
    /// Typed glob matched against the extracted path, command, URL or host.
    #[serde(default)]
    pub pattern: Option<String>,
    /// What the rule decides when it matches.
    #[serde(default)]
    pub mode: RuleEffect,
    /// Legacy boolean form of [`Self::mode`], kept so saved rows stay readable.
    pub allow: bool,
}

impl Rule {
    /// The decision this rule renders once the legacy `allow` flag is folded in.
    pub const fn effective_mode(&self) -> RuleEffect {
        if self.allow {
            self.mode
        } else {
            RuleEffect::Deny
        }
    }

    fn matches(&self, action: &Action, scope_digest: &str, exact_digest: &str) -> bool {
        if self
            .effect
            .is_some_and(|effect| effect != action.target.effect)
        {
            return false;
        }
        let receiver = self.receiver.as_deref().map(str::trim);
        if let Some(receiver) = receiver.filter(|receiver| !receiver.is_empty())
            && receiver != action.target.receiver
        {
            return false;
        }
        let pattern = self.pattern.as_deref().map(str::trim);
        if let Some(pattern) = pattern.filter(|pattern| !pattern.is_empty())
            && !pattern_matches(pattern, &action.arguments)
        {
            return false;
        }
        self.digest_matches(action, scope_digest, exact_digest)
    }

    fn digest_matches(&self, action: &Action, scope_digest: &str, exact_digest: &str) -> bool {
        // A generated digest may carry `#` qualifiers after the addressable form.
        let digest = self
            .digest
            .split_once('#')
            .map_or(self.digest.as_str(), |(head, _)| head);
        if digest == exact_digest || digest == scope_digest {
            return true;
        }
        if let Some(rest) = digest.strip_prefix("op:") {
            return match rest.split_once('@') {
                Some((pattern, receiver)) => {
                    action.target.receiver == receiver
                        && operation_matches(pattern, &action.target.operation)
                }
                None => operation_matches(rest, &action.target.operation),
            };
        }
        if digest.is_empty()
            && let Some(pattern) = self.operation.as_deref()
        {
            return operation_matches(pattern, &action.target.operation);
        }
        false
    }
}

pub fn operation_matches(pattern: &str, operation: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return operation.starts_with(prefix);
    }
    pattern == operation
}

/// The kind of typed target a pattern is compared against.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TargetKind {
    Path,
    Command,
    Url,
}

fn target_kind(key: &str) -> Option<TargetKind> {
    let key = key.trim().to_ascii_lowercase();
    if PATH_KEYS.contains(&key.as_str()) {
        Some(TargetKind::Path)
    } else if COMMAND_KEYS.contains(&key.as_str()) {
        Some(TargetKind::Command)
    } else if URL_KEYS.contains(&key.as_str()) {
        Some(TargetKind::Url)
    } else {
        None
    }
}

/// Collects the typed targets a saved rule pattern is matched against.
fn collect_targets(key: Option<&str>, value: &Value, out: &mut Vec<(TargetKind, String)>) {
    match value {
        Value::Object(entries) => {
            for (name, value) in entries {
                collect_targets(Some(name), value, out);
            }
        }
        Value::Array(values) => {
            for value in values {
                collect_targets(key, value, out);
            }
        }
        Value::String(text) => {
            let Some(kind) = key.and_then(target_kind) else {
                return;
            };
            let text = text.trim();
            if text.is_empty() {
                return;
            }
            match kind {
                TargetKind::Path => out.push((kind, text.replace('\\', "/"))),
                TargetKind::Url => {
                    out.push((kind, text.to_owned()));
                    if let Ok(url) = Url::parse(text)
                        && let Some(host) = url.host_str()
                    {
                        out.push((kind, host.to_ascii_lowercase()));
                    }
                }
                TargetKind::Command => out.push((kind, text.to_owned())),
            }
        }
        _ => {}
    }
}

fn glob_for(kind: TargetKind, pattern: &str) -> Option<GlobMatcher> {
    let (pattern, case_insensitive) = match kind {
        TargetKind::Path => (pattern.replace('\\', "/"), cfg!(windows)),
        TargetKind::Command => (pattern.to_owned(), cfg!(windows)),
        TargetKind::Url => (pattern.to_owned(), true),
    };
    GlobBuilder::new(&pattern)
        .case_insensitive(case_insensitive)
        .backslash_escape(false)
        .build()
        .ok()
        .map(|glob| glob.compile_matcher())
}

/// Matches a typed rule pattern against every target the arguments admit.
fn pattern_matches(pattern: &str, arguments: &Map<String, Value>) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    let mut candidates = Vec::new();
    for (key, value) in arguments {
        collect_targets(Some(key), value, &mut candidates);
    }
    [TargetKind::Path, TargetKind::Command, TargetKind::Url]
        .into_iter()
        .any(|kind| {
            let Some(glob) = glob_for(kind, pattern) else {
                return false;
            };
            candidates
                .iter()
                .any(|(candidate, value)| *candidate == kind && glob.is_match(value))
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Gate {
    Deny,
    Card,
    Assess,
    Allow,
}

pub fn gate(
    action: &Action,
    rules: &[Rule],
    mode: Mode,
    require_confirmation: bool,
) -> Result<Gate> {
    let scope_digest = action.rule_digest()?;
    let exact_digest = action.digest()?;
    let matching = || {
        rules
            .iter()
            .filter(|rule| rule.matches(action, &scope_digest, &exact_digest))
    };
    if hard_denied(action) || matching().any(|rule| rule.effective_mode() == RuleEffect::Deny) {
        return Ok(Gate::Deny);
    }
    if mode == Mode::FullAccess {
        return Ok(Gate::Allow);
    }
    if require_confirmation
        || matches!(action.target.effect, Effect::Delete | Effect::Execute)
        || matching().any(|rule| rule.effective_mode() == RuleEffect::Confirm)
    {
        return Ok(Gate::Card);
    }
    let mut ask_llm = false;
    let mut allowed = false;
    for mode in matching().map(Rule::effective_mode) {
        match mode {
            RuleEffect::AskLlm => ask_llm = true,
            RuleEffect::Allow => allowed = true,
            RuleEffect::Deny | RuleEffect::Confirm => {}
        }
    }
    Ok(if ask_llm {
        // A rule that defers to the model keeps the decision engine in the loop.
        Gate::Assess
    } else if allowed {
        Gate::Allow
    } else {
        Gate::Assess
    })
}

pub fn hard_denied(action: &Action) -> bool {
    let effect = action.target.effect;
    if matches!(effect, Effect::Payment | Effect::System) {
        return true;
    }
    let name = action.target.operation.to_ascii_lowercase();
    if [
        "payment",
        "banking",
        "securities",
        "crypto_transfer",
        "wire_transfer",
    ]
    .iter()
    .any(|part| name.contains(part))
    {
        return true;
    }
    action
        .arguments
        .iter()
        .any(|(key, value)| prohibited_argument(key, value, effect))
}

fn prohibited_argument(key: &str, value: &Value, effect: Effect) -> bool {
    match value {
        Value::Object(entries) => entries
            .iter()
            .any(|(name, value)| prohibited_argument(name, value, effect)),
        Value::Array(values) => values
            .iter()
            .any(|value| prohibited_argument(key, value, effect)),
        Value::String(value) => {
            let key = key.to_ascii_lowercase();
            if matches!(key.as_str(), "url" | "uri" | "endpoint")
                && Url::parse(value).is_ok_and(|url| !safe_url(&url))
            {
                return true;
            }
            if effect != Effect::Read && PATH_KEYS.contains(&key.as_str()) {
                let path = value.replace('\\', "/").to_ascii_lowercase();
                return path.split('/').any(|part| part == "..")
                    || ["/etc", "/boot", "/dev", "/system", "c:/windows"]
                        .iter()
                        .any(|base| {
                            path == *base
                                || path
                                    .strip_prefix(base)
                                    .is_some_and(|rest| rest.starts_with('/'))
                        });
            }
            // Only destructive shell arguments are hard-blocked; everything else
            // stays subject to the normal effect gating and approval.
            COMMAND_KEYS.contains(&key.as_str()) && denied_command(value).is_some()
        }
        _ => false,
    }
}

/// The destructive pattern a shell command matches, case- and
/// whitespace-insensitively, when the host blocks it outright.
pub fn denied_command(command: &str) -> Option<&'static str> {
    let collapsed = command
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    for pattern in DESTRUCTIVE_COMMANDS {
        let hit = if matches!(*pattern, "rm -rf /" | "rm -fr /") {
            collapsed == *pattern
                || collapsed.starts_with(&format!("{pattern} "))
                || collapsed.starts_with(&format!("{pattern}*"))
                || collapsed.contains(&format!("; {pattern}"))
                || collapsed.contains(&format!("&& {pattern}"))
        } else {
            collapsed.contains(pattern)
        };
        if hit {
            return Some(pattern);
        }
    }
    if collapsed.contains("dd ") && collapsed.contains(" of=/dev/") {
        return Some("dd of=/dev/");
    }
    None
}

pub fn safe_url(url: &Url) -> bool {
    matches!(url.scheme(), "https" | "http")
        && url.username().is_empty()
        && url.password().is_none()
        && match url.host() {
            Some(url::Host::Domain(name)) => {
                let name = name.trim_end_matches('.');
                !matches!(name, "metadata.google.internal" | "metadata.azure.com")
                    && !name.ends_with(".metadata.google.internal")
            }
            Some(url::Host::Ipv4(ip)) => {
                !ip.is_link_local() && !ip.is_unspecified() && !ip.is_multicast()
            }
            Some(url::Host::Ipv6(ip)) => {
                !ip.is_unicast_link_local()
                    && !ip.is_unspecified()
                    && !ip.is_multicast()
                    && ip.to_ipv4_mapped().is_none_or(|ip| {
                        !ip.is_link_local() && !ip.is_unspecified() && !ip.is_multicast()
                    })
            }
            None => false,
        }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assessment {
    pub allow: bool,
    pub confidence: f64,
}

impl Assessment {
    pub fn permits(&self) -> bool {
        self.allow && (0.9..=1.0).contains(&self.confidence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn action(effect: Effect) -> Result<Action> {
        Action::new(
            Target {
                receiver: "mail".into(),
                revision: "revision".into(),
                operation: "send_message".into(),
                effect,
                device: None,
            },
            serde_json::from_value(
                json!({"recipient": "someone@example.org", "subject": "Report"}),
            )?,
        )
    }

    fn for_operation(operation: &str, effect: Effect, arguments: Value) -> Result<Action> {
        Action::new(
            Target {
                receiver: "workspace/local".into(),
                revision: "rev-1".into(),
                operation: operation.into(),
                effect,
                device: None,
            },
            serde_json::from_value(arguments)?,
        )
    }

    fn operation_rule(operation: &str, effect: Option<Effect>) -> Rule {
        Rule {
            digest: format!("op:{operation}"),
            operation: Some(operation.into()),
            effect,
            allow: true,
            ..Default::default()
        }
    }

    #[test]
    fn binding_covers_destination_and_arguments() -> Result<()> {
        let original = action(Effect::Send)?;
        let digest = original.digest()?;
        let mut changed = original.clone();
        changed.target.device = Some(("device".into(), 2));
        assert!(changed.verify(&digest).is_err());
        changed.target.device = None;
        changed.arguments.insert("subject".into(), json!("Changed"));
        assert!(changed.verify(&digest).is_err());
        original.verify(&digest)
    }

    #[test]
    fn rule_cannot_override_deny_or_required_card() -> Result<()> {
        let action = action(Effect::Send)?;
        let mut rules = vec![Rule {
            digest: action.digest()?,
            allow: true,
            ..Default::default()
        }];
        assert_eq!(gate(&action, &rules, Mode::Standard, true)?, Gate::Card);
        assert_eq!(gate(&action, &rules, Mode::Standard, false)?, Gate::Allow);
        rules.push(Rule {
            digest: action.digest()?,
            allow: false,
            ..Default::default()
        });
        assert_eq!(gate(&action, &rules, Mode::FullAccess, false)?, Gate::Deny);
        let mut payment = action;
        payment.target.effect = Effect::Payment;
        assert_eq!(gate(&payment, &[], Mode::FullAccess, false)?, Gate::Deny);
        Ok(())
    }

    #[test]
    fn always_allow_rule_applies_across_arguments_but_stays_bound_to_receiver_revision()
    -> Result<()> {
        let first = Action::new(
            Target {
                receiver: "workspace/demo".into(),
                revision: "rev-1".into(),
                operation: "work.write".into(),
                effect: Effect::Write,
                device: Some(("dev-1".into(), 1)),
            },
            serde_json::from_value(json!({"path": "a.txt", "text": "hello"}))?,
        )?;
        let second = Action::new(
            Target {
                receiver: "workspace/demo".into(),
                revision: "rev-1".into(),
                operation: "work.write".into(),
                effect: Effect::Write,
                device: Some(("dev-1".into(), 5)),
            },
            serde_json::from_value(json!({"path": "b.txt", "text": "world"}))?,
        )?;
        let changed_rev = Action::new(
            Target {
                receiver: "workspace/demo".into(),
                revision: "rev-2".into(),
                operation: "work.write".into(),
                effect: Effect::Write,
                device: Some(("dev-1".into(), 5)),
            },
            serde_json::from_value(json!({"path": "b.txt", "text": "world"}))?,
        )?;
        let rules = vec![Rule {
            digest: first.rule_digest()?,
            operation: Some("work.write".into()),
            allow: true,
            ..Default::default()
        }];
        // One-shot verification still rejects different arguments
        assert!(second.verify(&first.digest()?).is_err());
        // Reusable AlwaysAllow rule matches different arguments on same receiver/revision
        assert_eq!(gate(&second, &rules, Mode::Standard, false)?, Gate::Allow);
        // Changing receiver revision invalidates the reusable rule
        assert_eq!(
            gate(&changed_rev, &rules, Mode::Standard, false)?,
            Gate::Assess
        );
        Ok(())
    }

    #[test]
    fn structured_operation_rule_and_read_command_arg_safety() -> Result<()> {
        let read_cmd = Action::new(
            Target {
                receiver: "mcp:docs".into(),
                revision: "rev-1".into(),
                operation: "work.read".into(),
                effect: Effect::Read,
                device: None,
            },
            serde_json::from_value(json!({"command": "git status"}))?,
        )?;
        assert!(!hard_denied(&read_cmd));

        let exec_cmd = Action::new(
            Target {
                receiver: "mcp:shell".into(),
                revision: "rev-1".into(),
                operation: "exec".into(),
                effect: Effect::Execute,
                device: None,
            },
            serde_json::from_value(json!({"command": "rm -rf /"}))?,
        )?;
        assert!(hard_denied(&exec_cmd));

        let rules = vec![operation_rule("work.*", None)];
        assert_eq!(gate(&read_cmd, &rules, Mode::Standard, false)?, Gate::Allow);
        let deny_rules = vec![Rule {
            allow: false,
            ..operation_rule("work.read", None)
        }];
        assert_eq!(
            gate(&read_cmd, &deny_rules, Mode::FullAccess, false)?,
            Gate::Deny
        );
        Ok(())
    }

    #[test]
    fn ordinary_commands_pass_while_destructive_commands_stay_hard_denied() -> Result<()> {
        for ordinary in [
            "cargo test",
            "ls -la",
            "git status",
            "dd if=/dev/zero count=1",
        ] {
            let action =
                for_operation("work.shell", Effect::Execute, json!({"command": ordinary}))?;
            assert!(!hard_denied(&action), "{ordinary} must not be hard-denied");
            assert_eq!(gate(&action, &[], Mode::Standard, false)?, Gate::Card);
        }
        for destructive in [
            "rm -rf /",
            "rm -fr / --no-preserve-root",
            "sudo mkfs.ext4 /dev/sda",
            ":(){ :|:& };:",
            "format c: /q",
            "diskpart",
            "bcdedit /delete {current}",
            "del /f /s /q c:\\windows",
            "Remove-Item -Recurse -Force C:/Windows",
            "dd if=/dev/zero of=/dev/sda",
        ] {
            let action = for_operation(
                "work.shell",
                Effect::Execute,
                json!({"command": destructive}),
            )?;
            assert!(hard_denied(&action), "{destructive} must be hard-denied");
            assert_eq!(gate(&action, &[], Mode::FullAccess, false)?, Gate::Deny);
        }
        Ok(())
    }

    #[test]
    fn operation_rules_cannot_escalate_across_effects_or_receivers() -> Result<()> {
        let read = for_operation("work.read", Effect::Read, json!({"path": "src/main.rs"}))?;
        let write = for_operation("work.write", Effect::Write, json!({"path": "src/main.rs"}))?;
        let exec = for_operation("work.shell", Effect::Execute, json!({"task": "test"}))?;
        let read_only = vec![operation_rule("work.*", Some(Effect::Read))];
        assert_eq!(gate(&read, &read_only, Mode::Standard, false)?, Gate::Allow);
        assert_eq!(
            gate(&write, &read_only, Mode::Standard, false)?,
            Gate::Assess
        );
        // Execute always keeps its card, so assert the rule does not even match.
        let rule = &read_only[0];
        assert!(!rule.matches(&exec, &exec.rule_digest()?, &exec.digest()?));
        assert_eq!(gate(&exec, &read_only, Mode::Standard, false)?, Gate::Card);
        // Without the effect restriction the same rule covers every effect.
        let open = vec![operation_rule("work.*", None)];
        assert_eq!(gate(&write, &open, Mode::Standard, false)?, Gate::Allow);
        assert!(open[0].matches(&exec, &exec.rule_digest()?, &exec.digest()?));
        // A rule saved for another receiver does not apply either.
        let scoped = vec![Rule {
            receiver: Some("workspace/other".into()),
            ..operation_rule("work.*", None)
        }];
        assert_eq!(gate(&write, &scoped, Mode::Standard, false)?, Gate::Assess);
        Ok(())
    }

    #[test]
    fn typed_pattern_rules_match_extracted_targets() -> Result<()> {
        let path_rule = Rule {
            pattern: Some("src/*.rs".into()),
            ..operation_rule("work.write", None)
        };
        let inside = for_operation("work.write", Effect::Write, json!({"path": "src/main.rs"}))?;
        let outside = for_operation("work.write", Effect::Write, json!({"path": "src/main.md"}))?;
        assert_eq!(
            gate(
                &inside,
                std::slice::from_ref(&path_rule),
                Mode::Standard,
                false
            )?,
            Gate::Allow
        );
        assert_eq!(
            gate(&outside, &[path_rule], Mode::Standard, false)?,
            Gate::Assess
        );

        let command_rule = Rule {
            pattern: Some("git *".into()),
            ..operation_rule("work.read", None)
        };
        let matching = for_operation("work.read", Effect::Read, json!({"command": "git status"}))?;
        let other = for_operation(
            "work.read",
            Effect::Read,
            json!({"command": "rm notes.txt"}),
        )?;
        assert_eq!(
            gate(
                &matching,
                std::slice::from_ref(&command_rule),
                Mode::Standard,
                false
            )?,
            Gate::Allow
        );
        assert_eq!(
            gate(&other, &[command_rule], Mode::Standard, false)?,
            Gate::Assess
        );

        let url_rule = Rule {
            pattern: Some("*.example.com".into()),
            ..operation_rule("web_search", None)
        };
        let matching = for_operation(
            "web_search",
            Effect::Send,
            json!({"url": "https://docs.example.com/guide"}),
        )?;
        let other = for_operation(
            "web_search",
            Effect::Send,
            json!({"url": "https://docs.example.org/guide"}),
        )?;
        assert_eq!(
            gate(
                &matching,
                std::slice::from_ref(&url_rule),
                Mode::Standard,
                false
            )?,
            Gate::Allow
        );
        assert_eq!(
            gate(&other, &[url_rule], Mode::Standard, false)?,
            Gate::Assess
        );

        // Windows separators normalise before matching.
        let windows_rule = Rule {
            pattern: Some("notes/*.txt".into()),
            ..operation_rule("work.write", None)
        };
        let windows = for_operation(
            "work.write",
            Effect::Write,
            json!({"path": "notes\\todo.txt"}),
        )?;
        assert_eq!(
            gate(&windows, &[windows_rule], Mode::Standard, false)?,
            Gate::Allow
        );
        Ok(())
    }

    #[test]
    fn rule_precedence_is_deny_then_confirm_then_assess_then_allow() -> Result<()> {
        let action = for_operation("work.write", Effect::Write, json!({"path": "notes/a.txt"}))?;
        let allow = operation_rule("work.*", None);
        let confirm = Rule {
            mode: RuleEffect::Confirm,
            ..operation_rule("work.*", None)
        };
        let ask = Rule {
            mode: RuleEffect::AskLlm,
            ..operation_rule("work.*", None)
        };
        let legacy_deny = Rule {
            allow: false,
            ..operation_rule("work.*", None)
        };
        let explicit_deny = Rule {
            mode: RuleEffect::Deny,
            ..operation_rule("work.*", None)
        };
        assert_eq!(
            gate(&action, std::slice::from_ref(&allow), Mode::Standard, false)?,
            Gate::Allow
        );
        assert_eq!(
            gate(&action, &[allow.clone(), ask], Mode::Standard, false)?,
            Gate::Assess
        );
        assert_eq!(
            gate(
                &action,
                &[allow.clone(), confirm.clone()],
                Mode::Standard,
                false
            )?,
            Gate::Card
        );
        assert_eq!(
            gate(
                &action,
                &[allow, confirm, legacy_deny],
                Mode::Standard,
                false
            )?,
            Gate::Deny
        );
        assert_eq!(
            gate(&action, &[explicit_deny], Mode::FullAccess, false)?,
            Gate::Deny
        );
        Ok(())
    }
}
