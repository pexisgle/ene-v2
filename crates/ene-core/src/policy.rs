pub mod assessment;
mod targets;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{fmt, str::FromStr};
use targets::pattern_matches;
use url::Url;

const PATH_KEYS: &[&str] = &["path", "file", "file_path", "directory", "dir"];
const COMMAND_KEYS: &[&str] = &["command", "cmd", "script"];
const URL_KEYS: &[&str] = &["url", "uri", "endpoint"];

/// Destructive shell patterns the host blocks outright, before saved rules.
/// `rm` on the filesystem root is tokenized separately in `denies_root_removal`.
const DESTRUCTIVE_COMMANDS: &[&str] = &[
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

impl Effect {
    const ALL: [Self; 7] = [
        Self::Read,
        Self::Write,
        Self::Execute,
        Self::Send,
        Self::Delete,
        Self::Payment,
        Self::System,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Execute => "execute",
            Self::Send => "send",
            Self::Delete => "delete",
            Self::Payment => "payment",
            Self::System => "system",
        }
    }
}

impl fmt::Display for Effect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug)]
pub struct UnknownEffect;

impl fmt::Display for UnknownEffect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unknown effect")
    }
}

impl std::error::Error for UnknownEffect {}

impl FromStr for Effect {
    type Err = UnknownEffect;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|effect| effect.name().eq_ignore_ascii_case(text))
            .ok_or(UnknownEffect)
    }
}

/// Ordered by precedence when several saved rules match.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleEffect {
    Allow,
    AskLlm,
    Confirm,
    #[default]
    Deny,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Standard,
    FullAccess,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    confirmation: bool,
}

impl Action {
    pub fn new(target: Target, arguments: Map<String, Value>) -> Result<Self> {
        ensure!(
            !target.receiver.is_empty()
                && !target.revision.is_empty()
                && !target.operation.is_empty(),
            "incomplete operation identity"
        );
        let action = Self {
            target,
            arguments,
            confirmation: false,
        };
        ensure!(
            identity_bytes(&action)?.len() <= 64 * 1024,
            "operation arguments exceed limit"
        );
        Ok(action)
    }

    pub fn with_confirmation(mut self, required: bool) -> Self {
        self.confirmation = required;
        self
    }

    pub const fn requires_confirmation(&self) -> bool {
        self.confirmation
    }

    pub const fn target(&self) -> &Target {
        &self.target
    }

    pub const fn arguments(&self) -> &Map<String, Value> {
        &self.arguments
    }

    pub fn digest(&self) -> Result<String> {
        fingerprint(self)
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
        fingerprint(&target)
    }

    pub fn verify(&self, expected: &str) -> Result<()> {
        ensure!(
            self.digest()? == expected,
            "operation changed after approval"
        );
        Ok(())
    }

    fn matching_rules<'a>(
        &'a self,
        rules: &'a [Rule<'a>],
    ) -> Result<impl Iterator<Item = &'a Rule<'a>>> {
        let scope = self.rule_digest()?;
        let exact = self.digest()?;
        Ok(rules
            .iter()
            .filter(move |rule| rule.matches(self, &scope, &exact)))
    }
}

/// Identifies an approved action or a durable request, independent of JSON key order.
pub fn fingerprint(value: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(identity_bytes(value)?)))
}

/// Keys a request fingerprint under a secret the client never receives.
///
/// RFC 2104 HMAC-SHA256, so a hostile client cannot reproduce the receipt hash
/// from the request alone and replay another client's mutation. `sha2` is
/// already the only hash dependency, so this costs no extra crate.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut padded = [0u8; BLOCK];
    if key.len() > BLOCK {
        padded[..32].copy_from_slice(Sha256::digest(key).as_slice());
    } else {
        padded[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(padded.map(|byte| byte ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(padded.map(|byte| byte ^ 0x5c));
    outer.update(inner.finalize());
    let mut digest = [0u8; 32];
    digest.copy_from_slice(outer.finalize().as_slice());
    digest
}

fn identity_bytes(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    Ok(serde_json::to_vec(&value)?)
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Rule<'a> {
    pub digest: &'a str,
    pub operation: &'a str,
    pub receiver: &'a str,
    pub effect: Option<Effect>,
    pub pattern: &'a str,
    pub mode: RuleEffect,
}

impl Rule<'_> {
    fn matches(&self, action: &Action, scope_digest: &str, exact_digest: &str) -> bool {
        operation_matches(self.operation, &action.target.operation)
            && (self.receiver.is_empty() || self.receiver == action.target.receiver)
            && self
                .effect
                .is_none_or(|effect| effect == action.target.effect)
            && (self.digest.is_empty()
                || self.digest == scope_digest
                || self.digest == exact_digest)
            && (self.pattern.is_empty() || pattern_matches(self.pattern, action, self.mode))
    }
}

fn operation_matches(pattern: &str, operation: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return operation.starts_with(prefix);
    }
    pattern == operation
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Gate {
    Deny,
    Card { standing_allowed: bool },
    Assess { standing_allowed: bool },
    Allow,
}

/// What a direct user message asks an approval card to do. Dialogue may only
/// answer a card the user actually typed an answer for, so the wording rule is
/// pure and lives beside the gate that produced the card.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DialogueApproval {
    Allow,
    Deny,
    /// The answer named a card, but not the one the request is about.
    TargetMismatch,
    /// The message is not an explicit approval or refusal.
    Unclear,
}

/// Reads a direct user message as an approval answer.
///
/// A bare word approves or refuses whichever card the turn is about, while
/// `approve <id>` and `承認 <id>` may only answer the card they name. Anything
/// else is not an approval, which is what keeps an ambiguous sentence from
/// standing in for a permission decision.
pub fn parse_dialogue_approval(direct: &str, target: &str) -> DialogueApproval {
    let normalized = direct
        .trim()
        .trim_end_matches(['。', '!', '！', '.'])
        .to_lowercase();
    match normalized.as_str() {
        "承認" | "いいよ" | "いいよ、進めて" | "進めて" | "approve" | "yes" | "go ahead" =>
        {
            return DialogueApproval::Allow;
        }
        "拒否" | "やめて" | "deny" | "no" => return DialogueApproval::Deny,
        _ => {}
    }
    let Some((prefix, named)) = normalized.split_once(' ') else {
        return DialogueApproval::Unclear;
    };
    let allow = match prefix {
        "approve" | "承認" => true,
        "deny" | "拒否" => false,
        _ => return DialogueApproval::Unclear,
    };
    if named.trim() != target {
        return DialogueApproval::TargetMismatch;
    }
    if allow {
        DialogueApproval::Allow
    } else {
        DialogueApproval::Deny
    }
}

pub fn gate(
    action: &Action,
    rules: &[Rule],
    mode: Mode,
    require_confirmation: bool,
) -> Result<Gate> {
    if hard_denied(action) {
        return Ok(Gate::Deny);
    }
    let strongest = action.matching_rules(rules)?.map(|rule| rule.mode).max();
    let standing_allowed = strongest.is_none();
    Ok(match strongest {
        Some(RuleEffect::Deny) => Gate::Deny,
        _ if mode == Mode::FullAccess => Gate::Allow,
        Some(RuleEffect::Confirm) => Gate::Card {
            standing_allowed: false,
        },
        _ if require_confirmation => Gate::Card {
            standing_allowed: false,
        },
        Some(RuleEffect::Allow) => Gate::Allow,
        _ if matches!(action.target.effect, Effect::Delete | Effect::Execute) => {
            Gate::Card { standing_allowed }
        }
        None if default_avatar_gesture(&action.target) => Gate::Allow,
        _ if action.target.operation == "desktop.input" => Gate::Card { standing_allowed },
        _ => Gate::Assess { standing_allowed },
    })
}

fn default_avatar_gesture(target: &Target) -> bool {
    target.device.is_some()
        && matches!(
            target.operation.as_str(),
            "body.motion" | "body.expression" | "body.look_at" | "body.perch"
        )
}

fn hard_denied(action: &Action) -> bool {
    let effect = action.target.effect;
    if matches!(effect, Effect::Payment | Effect::System) {
        return true;
    }
    let mut name = action.target.operation.replace(['.', '-', '/'], "_");
    name.make_ascii_lowercase();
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

fn is_key(keys: &[&str], key: &str) -> bool {
    keys.iter().any(|known| known.eq_ignore_ascii_case(key))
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
            if is_key(URL_KEYS, key)
                && Url::parse(value).is_ok_and(|url| !crate::net::safe_http_url(&url))
            {
                return true;
            }
            if effect != Effect::Read && is_key(PATH_KEYS, key) {
                return protected_path(value);
            }
            // Only destructive shell arguments are hard-blocked; everything else
            // stays subject to the normal effect gating and approval.
            is_key(COMMAND_KEYS, key) && denied_command(value)
        }
        _ => false,
    }
}

/// Whether a path escapes upward or names a protected system location, after
/// the aliases Windows and POSIX accept for it (`//?/`, `//`, `/./`) are folded.
fn protected_path(value: &str) -> bool {
    const POSIX: [&str; 4] = ["etc", "boot", "dev", "system"];
    let value = value.replace('\\', "/");
    let mut rest = value.as_str();
    let mut rooted = rest.starts_with('/');
    for prefix in ["//?/unc/", "//./unc/", "//?/", "//./"] {
        if rest
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            rest = &rest[prefix.len()..];
            rooted = true;
            break;
        }
    }
    let mut segments = rest.split('/').filter(|part| !matches!(*part, "" | "."));
    let first = segments.next();
    if first == Some("..") || segments.clone().any(|part| part == "..") {
        return true;
    }
    first.is_some_and(|first| {
        (rooted && POSIX.iter().any(|base| base.eq_ignore_ascii_case(first)))
            || (first.eq_ignore_ascii_case("c:")
                && segments
                    .next()
                    .is_some_and(|next| next.eq_ignore_ascii_case("windows")))
    })
}

/// Whether the host blocks a shell command outright, case- and
/// whitespace-insensitively.
fn denied_command(command: &str) -> bool {
    let mut collapsed = command.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.make_ascii_lowercase();
    DESTRUCTIVE_COMMANDS
        .iter()
        .any(|pattern| collapsed.contains(pattern))
        || (collapsed.contains("dd ") && collapsed.contains(" of=/dev/"))
        || command
            .to_ascii_lowercase()
            .split([';', '&', '|', '\n'])
            .any(denies_root_removal)
}

/// `rm` with recursive and force flags (possibly split or long-form) aimed at
/// `/` or `/*`, behind any `sudo`, `env` or `doas` prefix.
fn denies_root_removal(segment: &str) -> bool {
    let mut tokens = segment.split_whitespace().skip_while(|token| {
        matches!(*token, "sudo" | "env" | "doas")
            || (token.contains('=') && !token.starts_with('-'))
    });
    if tokens
        .next()
        .is_none_or(|program| program.rsplit('/').next() != Some("rm"))
    {
        return false;
    }
    let (mut recursive, mut force, mut root) = (false, false, false);
    for token in tokens {
        match token {
            "--recursive" => recursive = true,
            "--force" => force = true,
            "/" => root = true,
            _ if token.starts_with("/*") => root = true,
            _ if token.starts_with('-') && !token.starts_with("--") => {
                recursive |= token.contains('r');
                force |= token.contains('f');
            }
            _ => {}
        }
    }
    recursive && force && root
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hmac_sha256_matches_the_rfc_4231_vectors() {
        assert_eq!(
            hex::encode(hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex::encode(hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn hmac_sha256_separates_the_key_from_the_message() {
        assert_ne!(hmac_sha256(b"a", b"b"), hmac_sha256(b"b", b"a"));
        assert_eq!(hmac_sha256(b"key", b"text"), hmac_sha256(b"key", b"text"));
    }

    #[test]
    fn a_bare_answer_approves_the_card_the_turn_is_about() {
        for direct in [
            "承認",
            "いいよ",
            "進めて",
            "approve",
            "Yes。",
            " go ahead. ",
        ] {
            assert_eq!(
                parse_dialogue_approval(direct, "card-1"),
                DialogueApproval::Allow,
                "{direct}"
            );
        }
        for direct in ["拒否", "やめて", "deny", "no"] {
            assert_eq!(
                parse_dialogue_approval(direct, "card-1"),
                DialogueApproval::Deny,
                "{direct}"
            );
        }
    }

    #[test]
    fn a_named_answer_only_answers_the_card_it_names() {
        assert_eq!(
            parse_dialogue_approval("approve card-1", "card-1"),
            DialogueApproval::Allow
        );
        assert_eq!(
            parse_dialogue_approval("deny card-1", "card-1"),
            DialogueApproval::Deny
        );
        assert_eq!(
            parse_dialogue_approval("approve card-2", "card-1"),
            DialogueApproval::TargetMismatch
        );
        assert_eq!(
            parse_dialogue_approval("approve card-1 please", "card-1"),
            DialogueApproval::TargetMismatch
        );
    }

    #[test]
    fn anything_else_is_not_an_approval() {
        for direct in ["", "maybe", "could you approve this?", "card-1"] {
            assert_eq!(
                parse_dialogue_approval(direct, "card-1"),
                DialogueApproval::Unclear,
                "{direct}"
            );
        }
    }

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

    fn operation_rule(operation: &str, effect: Option<Effect>) -> Rule<'_> {
        Rule {
            operation,
            effect,
            mode: RuleEffect::Allow,
            ..Default::default()
        }
    }

    #[test]
    fn identity_sorts_nested_keys_and_preserves_exact_integers() -> Result<()> {
        let large = 1_u64 << 53;
        let a = for_operation("lookup", Effect::Read, json!({"id": [large]}))?;
        let b = for_operation("lookup", Effect::Read, json!({"id": [large + 1]}))?;
        assert!(b.verify(&a.digest()?).is_err());
        assert_eq!(
            fingerprint(&json!({"first": [{"id": large, "z": 1}], "last": 0}))?,
            fingerprint(&json!({"last": 0, "first": [{"z": 1, "id": large}]}))?
        );
        Ok(())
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
        let digest = action.digest()?;
        let mut rules = vec![Rule {
            digest: &digest,
            operation: "send_message",
            mode: RuleEffect::Allow,
            ..Default::default()
        }];
        assert_eq!(
            gate(&action, &rules, Mode::Standard, true)?,
            Gate::Card {
                standing_allowed: false
            }
        );
        assert_eq!(gate(&action, &rules, Mode::Standard, false)?, Gate::Allow);
        rules.push(Rule {
            digest: &digest,
            operation: "send_message",
            mode: RuleEffect::Deny,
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
        let digest = first.rule_digest()?;
        let rules = vec![Rule {
            digest: &digest,
            operation: "work.write",
            mode: RuleEffect::Allow,
            ..Default::default()
        }];
        // One-shot verification still rejects different arguments
        assert!(second.verify(&first.digest()?).is_err());
        // Reusable AlwaysAllow rule matches different arguments on same receiver/revision
        assert_eq!(gate(&second, &rules, Mode::Standard, false)?, Gate::Allow);
        // Changing receiver revision invalidates the reusable rule
        assert_eq!(
            gate(&changed_rev, &rules, Mode::Standard, false)?,
            Gate::Assess {
                standing_allowed: true
            }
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
            mode: RuleEffect::Deny,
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
            assert_eq!(
                gate(&action, &[], Mode::Standard, false)?,
                Gate::Card {
                    standing_allowed: true
                }
            );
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
            Gate::Assess {
                standing_allowed: true
            }
        );
        // A read-only rule cannot authorize an execution.
        let rule = &read_only[0];
        assert!(!rule.matches(&exec, &exec.rule_digest()?, &exec.digest()?));
        assert_eq!(
            gate(&exec, &read_only, Mode::Standard, false)?,
            Gate::Card {
                standing_allowed: true
            }
        );
        // Without the effect restriction the same rule covers every effect.
        let open = vec![operation_rule("work.*", None)];
        assert_eq!(gate(&write, &open, Mode::Standard, false)?, Gate::Allow);
        assert!(open[0].matches(&exec, &exec.rule_digest()?, &exec.digest()?));
        // A rule saved for another receiver does not apply either.
        let scoped = vec![Rule {
            receiver: "workspace/other",
            ..operation_rule("work.*", None)
        }];
        assert_eq!(
            gate(&write, &scoped, Mode::Standard, false)?,
            Gate::Assess {
                standing_allowed: true
            }
        );
        Ok(())
    }

    #[test]
    fn operation_names_are_matched_literally_even_with_id_delimiters() -> Result<()> {
        let rule = operation_rule("report#daily@work", None);
        for (name, expected) in [
            (
                "report",
                Gate::Assess {
                    standing_allowed: true,
                },
            ),
            ("report#daily@work", Gate::Allow),
        ] {
            let action = for_operation(name, Effect::Read, json!({}))?;
            assert_eq!(gate(&action, &[rule], Mode::Standard, false)?, expected);
        }
        Ok(())
    }

    #[test]
    fn target_patterns_preserve_case_outside_url_hosts() -> Result<()> {
        let with_query = "https://*.EXAMPLE.com/A?Q=X";
        let subdomain = "https://*.Example.com/A";
        for (key, pattern, value, expected) in [
            (
                "url",
                "HTTPS://*.EXAMPLE.com/A?Q=X",
                "https://Sub.Example.com/A?Q=X",
                true,
            ),
            ("url", with_query, "https://sub.example.com/a?Q=X", false),
            ("url", with_query, "https://sub.example.com/A?Q=x", false),
            ("url", "*.EXAMPLE.COM", "https://sub.example.com/a", true),
            (
                "url",
                subdomain,
                "https://other.test/sub.example.com/A",
                false,
            ),
            (
                "url",
                subdomain,
                "https://other.test/?sub.example.com/A",
                false,
            ),
            ("url", subdomain, "https://user@sub.example.com/A", false),
            ("url", subdomain, "https://sub.example.com:444/A", false),
            ("url", subdomain, "https://sub.example.com:443/A", true),
            (
                "url",
                "HTTPS://*.Example.com/A",
                r"https://sub.example.com\a",
                false,
            ),
            (
                "url",
                "https://user:Secret@example.com/A",
                "https://user:secret@example.com/A",
                false,
            ),
            (
                "url",
                "https://example.com/*/Notes",
                "https://example.com/?doc=/Notes",
                false,
            ),
            (
                "url",
                "https://example.com/*",
                "https://example.com/Notes?Doc=X#Part",
                true,
            ),
            (
                "url",
                "https://example.com/A?Q=*X",
                "https://example.com/A?Q=y#X",
                false,
            ),
            (
                "url",
                "https://example.com/A#Part",
                "https://example.com/A#part",
                false,
            ),
            ("url", "*.EXAMPLE.COM", "unparsed.example.com", false),
            (
                "url",
                "*://*.EXAMPLE.com/A",
                "https://sub.example.com/A",
                true,
            ),
            (
                "url",
                "https://example.com:8*/A",
                "https://example.com:8443/A",
                true,
            ),
            (
                "url",
                "https://example.com:8*/A",
                "https://example.com:443/A",
                false,
            ),
            ("url", "*/Notes", "https://example.com/Notes", false),
            ("command", r"Read A\File", "Read A/File", false),
            ("command", r"Read A\*", r"Read A\File", true),
            ("command", "run *A*B", "run A B", true),
            ("command", "run *A*B", "run B A", false),
            ("path", "Docs/*", "docs/index", false),
            ("command", "Show *", "show entry", false),
        ] {
            let action = for_operation("read", Effect::Read, json!({(key): value}))?;
            assert_eq!(
                pattern_matches(pattern, &action, RuleEffect::Allow),
                expected,
                "{value}"
            );
        }
        Ok(())
    }

    #[test]
    fn ambiguous_url_globs_preserve_restrictions_and_remote_paths_use_literal_separators()
    -> Result<()> {
        let action = for_operation(
            "fetch",
            Effect::Read,
            json!({"url":"https://example.com/Notes"}),
        )?;
        for mode in [RuleEffect::Confirm, RuleEffect::Deny] {
            for pattern in ["*/Notes", "/Notes", "*://EXAMPLE.com/*"] {
                assert!(pattern_matches(pattern, &action, mode));
            }
        }
        let mut remote = for_operation("read", Effect::Read, json!({"path":r"Notes\File.txt"}))?;
        remote.target.receiver = "device/remote".into();
        assert!(!pattern_matches("Notes/*.txt", &remote, RuleEffect::Allow));
        assert!(pattern_matches(r"Notes\*.txt", &remote, RuleEffect::Allow));
        Ok(())
    }

    #[test]
    fn typed_pattern_rules_match_extracted_targets() -> Result<()> {
        let path_rule = Rule {
            pattern: "src/*.rs",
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
            Gate::Assess {
                standing_allowed: true
            }
        );

        let command_rule = Rule {
            pattern: "git *",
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
            Gate::Assess {
                standing_allowed: true
            }
        );

        let url_rule = Rule {
            pattern: "*.example.com",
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
            Gate::Assess {
                standing_allowed: true
            }
        );

        // A local workspace follows its own OS when interpreting path separators.
        let windows_rule = Rule {
            pattern: "notes/*.txt",
            ..operation_rule("work.write", None)
        };
        let windows = for_operation(
            "work.write",
            Effect::Write,
            json!({"path": "notes\\todo.txt"}),
        )?;
        assert_eq!(
            gate(&windows, &[windows_rule], Mode::Standard, false)?,
            if cfg!(windows) {
                Gate::Allow
            } else {
                Gate::Assess {
                    standing_allowed: true,
                }
            }
        );
        Ok(())
    }

    #[test]
    fn wildcard_and_literal_scope_do_not_bypass_confirmation_or_denial() -> Result<()> {
        let no_target = for_operation("body.motion", Effect::Read, json!({"name": "wave"}))?;
        let wildcard = Rule {
            pattern: "*",
            ..operation_rule("body.motion", Some(Effect::Read))
        };
        assert_eq!(
            gate(&no_target, &[wildcard], Mode::Standard, false)?,
            Gate::Allow
        );
        let rule = Rule {
            pattern: "./notes/[draft]{1}?.txt",
            ..operation_rule("work.delete", Some(Effect::Delete))
        };
        let exact = for_operation(
            "work.delete",
            Effect::Delete,
            json!({"path": "notes/[draft]{1}?.txt"}),
        )?;
        assert_eq!(
            gate(&exact, std::slice::from_ref(&rule), Mode::Standard, false)?,
            Gate::Allow
        );
        assert_eq!(
            gate(&exact, std::slice::from_ref(&rule), Mode::Standard, true)?,
            Gate::Card {
                standing_allowed: false
            }
        );
        let multiple = for_operation(
            "work.delete",
            Effect::Delete,
            json!({"path": ["notes/[draft]{1}?.txt", "other.txt"]}),
        )?;
        assert_eq!(
            gate(&multiple, &[rule], Mode::Standard, false)?,
            Gate::Card {
                standing_allowed: true
            }
        );
        let transfer = for_operation("crypto.transfer.send", Effect::Send, json!({}))?;
        assert_eq!(gate(&transfer, &[], Mode::FullAccess, false)?, Gate::Deny);
        Ok(())
    }

    #[test]
    fn path_aliases_of_protected_locations_are_hard_denied() -> Result<()> {
        for path in [
            "//etc/passwd",
            "/./etc/shadow",
            r"\\?\C:\Windows\System32\cmd.exe",
            "c://windows/system32",
            "//?/unc/etc/passwd",
            "src/../secret",
        ] {
            let action = for_operation("work.write", Effect::Write, json!({"path": path}))?;
            assert!(hard_denied(&action), "{path} must be hard-denied");
        }
        for path in ["src/main.rs", "/home/user/etc/passwd", "./notes/a.txt"] {
            let action = for_operation("work.write", Effect::Write, json!({"path": path}))?;
            assert!(!hard_denied(&action), "{path} must pass");
        }
        Ok(())
    }

    #[test]
    fn destructive_commands_are_found_behind_wrappers_and_separators() {
        for command in [
            "sudo rm -rf /",
            "a;rm -rf /",
            "a&&rm -rf /",
            "a || rm -rf /",
            "rm -r -f /",
            "rm --recursive --force /",
            "env FOO=1 rm -fr /*",
            "echo hi\nrm -rf /",
        ] {
            assert!(denied_command(command), "{command}");
        }
        for command in [
            "cd build && rm -rf /tmp/build",
            "rm -rf build",
            "rm -r /",
            "echo rm -rf /",
        ] {
            assert!(!denied_command(command), "{command}");
        }
    }

    #[test]
    fn effects_round_trip_through_text() {
        for effect in Effect::ALL {
            assert_eq!(effect.to_string().parse::<Effect>().ok(), Some(effect));
        }
        assert_eq!("EXECUTE".parse::<Effect>().ok(), Some(Effect::Execute));
        assert!("other".parse::<Effect>().is_err());
    }

    #[test]
    fn allow_patterns_normalize_paths_and_do_not_cross_directories() -> Result<()> {
        let matches = |pattern: &str, path: &str, mode: RuleEffect| -> Result<bool> {
            let action = for_operation("work.write", Effect::Write, json!({"path": path}))?;
            Ok(pattern_matches(pattern, &action, mode))
        };
        assert!(matches("src/*.rs", "src//main.rs", RuleEffect::Allow)?);
        assert!(!matches(
            "src/*.rs",
            "src/nested/main.rs",
            RuleEffect::Allow
        )?);
        assert!(!matches("src/**", "src/../secret.txt", RuleEffect::Allow)?);
        assert!(matches("src/**", "src/../secret.txt", RuleEffect::Deny)?);
        assert!(matches("src/**", "src/a/b.rs", RuleEffect::Allow)?);
        assert!(matches(
            "secret/*",
            "src/../secret/a.txt",
            RuleEffect::Deny
        )?);
        Ok(())
    }

    #[test]
    fn non_workspace_path_aliases_cannot_avoid_deny_or_confirm() -> Result<()> {
        let matches = |pattern: &str, path: &str, mode: RuleEffect| -> Result<bool> {
            let mut action = for_operation("read_file", Effect::Read, json!({"path": path}))?;
            action.target.receiver = "mcp:files".into();
            Ok(pattern_matches(pattern, &action, mode))
        };
        for mode in [RuleEffect::Deny, RuleEffect::Confirm] {
            for path in [
                "/home/user/.ssh/id_rsa",
                "/home/user//.ssh/id_rsa",
                "/home/user/./.ssh/id_rsa",
                "/home/user/docs/../.ssh/id_rsa",
                r"\home\user\.ssh\id_rsa",
            ] {
                assert!(matches("/home/user/.ssh/*", path, mode)?, "{path}");
            }
            for path in ["/etc/passwd", "/tmp/../etc/passwd", "//etc/./passwd"] {
                assert!(matches("/etc/passwd", path, mode)?, "{path}");
            }
            assert!(!matches("/etc/passwd", "/etc/hosts", mode)?);
        }
        assert!(matches(
            "/srv/docs/*",
            "/srv//docs/a.md",
            RuleEffect::Allow
        )?);
        assert!(!matches(
            "/srv/docs/*",
            "/srv/docs/../../etc/passwd",
            RuleEffect::Allow
        )?);
        assert!(!matches(
            r"C:\docs\*",
            r"C:\docs\..\secret.txt",
            RuleEffect::Allow
        )?);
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
        let explicit_deny = Rule {
            mode: RuleEffect::Deny,
            ..operation_rule("work.*", None)
        };
        assert_eq!(
            gate(&action, std::slice::from_ref(&allow), Mode::Standard, false)?,
            Gate::Allow
        );
        assert_eq!(
            gate(&action, &[allow, ask], Mode::Standard, false)?,
            Gate::Assess {
                standing_allowed: false
            }
        );
        assert_eq!(
            gate(&action, &[allow, confirm], Mode::Standard, false)?,
            Gate::Card {
                standing_allowed: false
            }
        );
        assert_eq!(
            gate(
                &action,
                &[allow, confirm, explicit_deny],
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
