mod targets;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use targets::pattern_matches;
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

#[derive(
    Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, strum::Display, strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case", ascii_case_insensitive)]
pub enum Effect {
    Read,
    Write,
    Execute,
    Send,
    Delete,
    Payment,
    System,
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

    pub fn matching_rules<'a>(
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

pub fn operation_matches(pattern: &str, operation: &str) -> bool {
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

pub fn hard_denied(action: &Action) -> bool {
    let effect = action.target.effect;
    if matches!(effect, Effect::Payment | Effect::System) {
        return true;
    }
    let name = action
        .target
        .operation
        .to_ascii_lowercase()
        .replace(['.', '-', '/'], "_");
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
            if URL_KEYS.contains(&key.as_str())
                && Url::parse(value).is_ok_and(|url| !ene_domain::safe_http_url(&url))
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
