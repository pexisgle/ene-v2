//! Stage 1 of the Auto-First approval: the fast static rules, and the order the
//! whole gate follows.
//!
//! Everything here answers without a model call, so the common case costs no
//! time ([work](docs/design/work.md) 3-2, [principles](docs/principles.md) 2-5).
//! The order is the one the design fixes:
//!
//! 1. an explicit `deny` rule refuses the call;
//! 2. an explicit `ask` rule asks the person;
//! 3. work nobody asked for is screened, because the conversation is no ground
//!    to agree to it;
//! 4. a careful MCP server asks about every change;
//! 5. an escalated call — a send, a broad delete, a pressing of a control that
//!    sends or pays, an external tool — passes only on a rule or a lasting
//!    grant that *names* it, or on a server trusted as a whole;
//! 6. a read passes;
//! 7. a call inside a work folder, a plain status command, a matching allow
//!    rule or an allowed scope passes;
//! 8. everything else goes to the decision model ([`crate::decision`]).
//!
//! A call this stage cannot pass is asked or screened, never refused.

use ene_domain::safety::{Answerer, ApprovalAnswer, InteractionChoice, InteractionChoiceStyle};
use ene_domain::types::{LocalizedText, Risk, WorkOrigin};
use ene_plugin_abi::hooks::{AskRequest, BeforeToolInput, BeforeToolVerdict};

use crate::ApprovalPlugin;
use crate::decision::{self, Budget};
use crate::grants::{GrantKind, NewGrant};
use crate::settings::{Matched, Mode, Preset, Rule, Settings};
use crate::shape::{Escalation, Shape};

/// One call as the plugin judges it: what it looks like, how much harm it can
/// do, and the risk it is held to.
#[derive(Clone, Debug)]
pub(crate) struct Judged {
    pub(crate) shape: Shape,
    /// The risk this one call is held to, arguments included.
    pub(crate) risk: Risk,
    pub(crate) escalation: Escalation,
    /// The call sits on a path that never reads a grant, so a confirmation may
    /// only offer one answer and only the person may give it.
    pub(crate) strict: bool,
}

impl Judged {
    /// Reads the risk of one call from its base and what its arguments do.
    pub(crate) fn of(settings: &Settings, shape: Shape, base: Risk, origin: WorkOrigin) -> Self {
        let risk = shape.risk(base);
        let escalation = Escalation {
            sends: shape.sends(),
            deletes: shape.deletes(),
            presses: shape.press.is_some(),
            external: risk == Risk::External,
            proactive: origin == WorkOrigin::Proactive && risk != Risk::ReadOnly,
        };
        Self {
            strict: strict(settings, &shape),
            shape,
            risk,
            escalation,
        }
    }

    /// Whether the call only reads.
    pub(crate) fn reads(&self) -> bool {
        self.risk == Risk::ReadOnly
    }

    /// The buttons an answer on this call may offer.
    ///
    /// A button is only offered when its grant would be honoured afterwards: a
    /// path that never reads a grant (an `ask` rule, the cautious mode, a
    /// cautious server), a proactive call, a UI press and an opaque command have
    /// nothing that could be granted at all, so they offer one answer.
    pub(crate) fn buttons(&self) -> Buttons {
        if self.strict
            || self.escalation.proactive
            || self.shape.press.is_some()
            || self.shape.opaque()
        {
            return Buttons::Once;
        }
        if self.escalation.any() {
            return if self.shape.named_operation().is_some() {
                Buttons::Named
            } else {
                Buttons::Once
            };
        }
        if self.shape.broadest().is_some() {
            Buttons::Ordinary
        } else {
            Buttons::Once
        }
    }
}

/// Whether this call is on a path that never reads a grant: an explicit `ask`
/// rule, the cautious mode, or an MCP server set to ask first.
///
/// Such a path asks again every time, so a scope offered there would be a button
/// that does nothing; and because the person chose to be asked, the companion's
/// word is no substitute for their answer.
fn strict(settings: &Settings, shape: &Shape) -> bool {
    settings.mode == Mode::Cautious
        || settings.matched(shape).ask.is_some()
        || settings.preset(shape) == Some(Preset::Cautious)
}

/// The buttons a confirmation may offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Buttons {
    /// Once, a broad scope for this work, that scope for good, no.
    Ordinary,
    /// Once, this one operation for good, no.
    Named,
    /// Once, no.
    Once,
}

/// What the static stage decided about one call.
enum Outcome {
    /// The verdict is final: no model call is made.
    Final(BeforeToolVerdict),
    /// The call goes to the decision model, whose fallback answer needs to know
    /// whether only the person may agree.
    Decide { ask_user: bool },
}

/// The `before_tool` hook: settle the static stages, save whatever an answer
/// granted, and ask the decision model only when the fast stages could not.
pub(crate) async fn before_tool(
    plugin: &ApprovalPlugin,
    input: BeforeToolInput,
) -> anyhow::Result<BeforeToolVerdict> {
    let settings = plugin.settings();
    let shape = Shape::of(
        &input.call,
        input.context.tool.as_ref(),
        &input.context.work_folders,
    );
    // A rule that refuses settles the call in every mode and against any
    // answer, before a model is asked anything about it.
    if let Some(rule) = settings.matched(&shape).deny {
        return Ok(deny_by_rule(rule));
    }
    let budget = Budget::new(settings.decision_timeout_ms);
    let base = plugin.base_risk(&settings, &input, &shape, &budget).await;
    let judged = Judged::of(&settings, shape, base, input.context.origin);
    if let Some(answer) = input.context.answer.clone() {
        return Ok(answered(plugin, &judged, &answer, &input).await);
    }
    match plan(plugin, &settings, &judged, &input) {
        Outcome::Final(verdict) => Ok(verdict),
        Outcome::Decide { ask_user } => {
            Ok(decision::decide(plugin, &input, &settings, &judged, ask_user, &budget).await)
        }
    }
}

/// The static stages' whole answer to one call, in the mode the person chose.
fn plan(
    plugin: &ApprovalPlugin,
    settings: &Settings,
    judged: &Judged,
    input: &BeforeToolInput,
) -> Outcome {
    let matched = settings.matched(&judged.shape);
    match settings.mode {
        Mode::AllowAll => Outcome::Final(relaxed(judged, &matched)),
        Mode::Cautious => Outcome::Final(cautious(judged)),
        Mode::Auto => auto(plugin, settings, judged, &matched, input),
    }
}

/// What the "allow everything" mode says: only explicit rules stop a call.
fn relaxed(judged: &Judged, matched: &Matched<'_>) -> BeforeToolVerdict {
    match matched.ask {
        Some(rule) => ask_by_rule(judged, rule),
        None => BeforeToolVerdict::Allow,
    }
}

/// What the cautious mode says: reads pass, everything else asks the person.
fn cautious(judged: &Judged) -> BeforeToolVerdict {
    if judged.reads() && !judged.escalation.any() {
        return BeforeToolVerdict::Allow;
    }
    ask_user(
        judged,
        "慎重モードでは、この操作の前に確認します。",
        "Cautious mode asks before this call runs.",
    )
}

/// The Auto-First order, one step at a time.
fn auto(
    plugin: &ApprovalPlugin,
    settings: &Settings,
    judged: &Judged,
    matched: &Matched<'_>,
    input: &BeforeToolInput,
) -> Outcome {
    if let Some(rule) = matched.ask {
        return Outcome::Final(ask_by_rule(judged, rule));
    }
    let preset = settings.preset(&judged.shape);
    if judged.escalation.proactive {
        return Outcome::Decide { ask_user: true };
    }
    if preset == Some(Preset::Cautious) && !judged.reads() {
        return Outcome::Final(ask_user(
            judged,
            "この MCP サーバーは慎重に扱う設定です。",
            "This MCP server is set to ask first.",
        ));
    }
    if judged.escalation.any() {
        let named = matched.allow.iter().any(|rule| names(rule, &judged.shape))
            || plugin.granted_operation(&judged.shape);
        if named || preset == Some(Preset::AllowAll) {
            return Outcome::Final(BeforeToolVerdict::Allow);
        }
        return Outcome::Decide { ask_user: true };
    }
    if judged.reads() {
        return Outcome::Final(BeforeToolVerdict::Allow);
    }
    if judged.shape.opaque() {
        // Nothing reads a command that hides what it runs, but the person may
        // still have allowed exactly this text.
        let exact = matched
            .allow
            .iter()
            .any(|rule| rule.names_the_text(&judged.shape.command));
        return if exact {
            Outcome::Final(BeforeToolVerdict::Allow)
        } else {
            Outcome::Decide { ask_user: false }
        };
    }
    let folders = &input.context.work_folders;
    let allowed = !matched.allow.is_empty()
        || preset == Some(Preset::AllowAll)
        || plugin.covers_grant(input.context.work_session_id.as_str(), &judged.shape)
        || judged.shape.reads_status()
        || judged.shape.runs_inside(folders)
        || (judged.shape.file_operation() && judged.shape.paths_inside(folders));
    if allowed {
        return Outcome::Final(BeforeToolVerdict::Allow);
    }
    Outcome::Decide { ask_user: false }
}

/// Whether an allow rule names this call, rather than only the scope it sits
/// in.
///
/// A command pattern names a call when the words before its first wildcard are
/// already escalated on their own: `git push *` names `git push`, while `git *`,
/// `git p*` and `*` name nothing. A UI rule must carry the label of the control
/// it presses, so an exact `click` rule alone never stands for a send button.
fn names(rule: &Rule, shape: &Shape) -> bool {
    if let Some(label) = &shape.press {
        return rule.names_the_tool(&shape.tool) && rule.carries(label);
    }
    if shape.runs_commands {
        // A rule names one command, never a line of them: in a joined command
        // every segment must be allowed and each escalated one named, which one
        // pattern cannot say. Such a line is screened instead.
        if shape.parsed.chained || shape.opaque() {
            return false;
        }
        let literal = rule.pattern.split('*').next().unwrap_or_default().trim();
        if literal.is_empty() {
            return false;
        }
        return crate::actions::sends(literal) || crate::actions::deletes(literal);
    }
    rule.names_the_tool(&shape.tool)
}

/// What the answer to a confirmation settles, and the scopes it saves.
///
/// Only a button this build offered settles anything: an unknown or missing
/// `choice_id` asks again instead of allowing. A call the plugin escalated, that
/// nobody asked for, or that sits on a path which never reads a grant never
/// passes on the companion's word, and a lasting grant is saved only when the
/// person themselves answered.
async fn answered(
    plugin: &ApprovalPlugin,
    judged: &Judged,
    answer: &ApprovalAnswer,
    input: &BeforeToolInput,
) -> BeforeToolVerdict {
    let Some(choice) = answer.choice_id.as_deref() else {
        return ask_again(judged);
    };
    if choice == "deny" {
        return BeforeToolVerdict::Deny {
            reason: "the person denied this call".to_owned(),
        };
    }
    if !offered(judged).contains(&choice) {
        return ask_again(judged);
    }
    if answer.answerer != Answerer::User && (judged.escalation.must_ask_user() || judged.strict) {
        return ask_user(
            judged,
            "この操作は本人の確認が必要です。",
            "Only the person may agree to this call.",
        );
    }
    let scope = match choice {
        "allow_scope" => judged.shape.broadest(),
        // The lasting button allows the same scope as the session one, except
        // on an escalated call, where it names exactly what it lets through.
        "always_allow" if answer.answerer == Answerer::User => {
            if judged.escalation.any() {
                judged.shape.named_operation()
            } else {
                judged.shape.broadest()
            }
        }
        // A lasting grant from the companion only lasts this once.
        _ => None,
    };
    if let Some((kind, value)) = scope {
        plugin
            .record_grant(&NewGrant {
                session: input.context.work_session_id.as_str().to_owned(),
                kind,
                value,
                permanent: choice == "always_allow",
            })
            .await;
    }
    BeforeToolVerdict::Allow
}

/// The ids of the buttons this call offers.
fn offered(judged: &Judged) -> Vec<&'static str> {
    match judged.buttons() {
        Buttons::Ordinary => vec!["allow_once", "allow_scope", "always_allow", "deny"],
        Buttons::Named => vec!["allow_once", "always_allow", "deny"],
        Buttons::Once => vec!["allow_once", "deny"],
    }
}

/// The buttons a confirmation carries, with the scope each one allows.
pub(crate) fn choices(judged: &Judged) -> Vec<InteractionChoice> {
    let mut choices = vec![choice(
        "allow_once",
        localized("今回だけ許可", "Allow once"),
        InteractionChoiceStyle::Primary,
        None,
    )];
    match judged.buttons() {
        Buttons::Ordinary => {
            if let Some((kind, value)) = judged.shape.broadest() {
                choices.push(choice(
                    "allow_scope",
                    localized("この作業の間まとめて許可", "Allow for this work"),
                    InteractionChoiceStyle::Secondary,
                    Some(scope_detail(kind, &value, false, true)),
                ));
                choices.push(choice(
                    "always_allow",
                    localized("次回から常に許可", "Always allow"),
                    InteractionChoiceStyle::LastingWarning,
                    Some(scope_detail(kind, &value, true, true)),
                ));
            }
        }
        Buttons::Named => {
            if let Some((kind, value)) = judged.shape.named_operation() {
                let prefix = crate::actions::is_a_group_name(&value);
                choices.push(choice(
                    "always_allow",
                    localized("次回から常に許可", "Always allow"),
                    InteractionChoiceStyle::LastingWarning,
                    Some(scope_detail(kind, &value, true, prefix)),
                ));
            }
        }
        Buttons::Once => {}
    }
    choices.push(choice(
        "deny",
        localized("今回は許可しない", "Do not allow this time"),
        InteractionChoiceStyle::Danger,
        None,
    ));
    choices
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

/// The line under a button, naming exactly what it allows.
///
/// `prefix` says whether the value stands for the commands that start with it or
/// for exactly one command, because the card must never let a person believe
/// they allowed less than they did.
fn scope_detail(kind: GrantKind, value: &str, lasting: bool, prefix: bool) -> LocalizedText {
    let when = if lasting {
        "次回から"
    } else {
        "この作業の間"
    };
    let from = if lasting {
        "from now on"
    } else {
        "for this work"
    };
    match kind {
        GrantKind::Dir => localized(
            &format!("{when}、{value} の中をまとめて許可"),
            &format!("Everything in {value}, {from}"),
        ),
        GrantKind::Command if prefix => localized(
            &format!("{when}、`{value}` で始まるコマンドを許可"),
            &format!("Commands starting with `{value}`, {from}"),
        ),
        GrantKind::Command => localized(
            &format!("{when}、`{value}` のこのコマンドだけを許可"),
            &format!("Only this exact command, `{value}`, {from}"),
        ),
        GrantKind::App => localized(
            &format!("{when}、{value} の操作を許可"),
            &format!("Operating {value}, {from}"),
        ),
        GrantKind::Server => localized(
            &format!("{when}、MCP サーバー {value} の通常操作を許可"),
            &format!("{value}'s ordinary calls, {from}"),
        ),
        GrantKind::Tool => localized(
            &format!("{when}、`{value}` だけを許可"),
            &format!("Only `{value}`, {from}"),
        ),
    }
}

/// One confirmation of a given kind, with the buttons this call may offer.
pub(crate) fn ask_with(
    judged: &Judged,
    answerer: Answerer,
    reason: LocalizedText,
) -> BeforeToolVerdict {
    BeforeToolVerdict::Ask(AskRequest {
        reason,
        answerer,
        choices: choices(judged),
    })
}

/// The confirmation an escalated call asks the person for.
fn ask_user(judged: &Judged, ja: &str, en: &str) -> BeforeToolVerdict {
    ask_with(judged, Answerer::User, localized(ja, en))
}

/// The refusal an explicit `deny` rule gives.
fn deny_by_rule(rule: &Rule) -> BeforeToolVerdict {
    BeforeToolVerdict::Deny {
        reason: format!("the approval rule `{}` denies this call", rule.label()),
    }
}

/// The confirmation an explicit `ask` rule asks the person for.
fn ask_by_rule(judged: &Judged, rule: &Rule) -> BeforeToolVerdict {
    ask_user(
        judged,
        &format!("ルール `{}` により確認します。", rule.label()),
        &format!("The rule `{}` asks before this call runs.", rule.label()),
    )
}

/// The confirmation an answer this build cannot read is asked again with.
fn ask_again(judged: &Judged) -> BeforeToolVerdict {
    ask_user(
        judged,
        "この確認への回答が読めませんでした。もう一度確認します。",
        "This answer could not be read, so it asks again.",
    )
}

/// One text in Japanese and English.
pub(crate) fn localized(ja: &str, en: &str) -> LocalizedText {
    LocalizedText::ja_en(ja, en)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::safety::{CallScope, CallTarget, FrozenCall};
    use ene_domain::types::ToolDef;

    /// One call of one command line, judged as the static stage judges it.
    fn judged(tool: &str, arguments: serde_json::Value, declared: Option<&ToolDef>) -> Judged {
        let call = FrozenCall::new(
            CallTarget::Core,
            tool.to_owned(),
            arguments,
            CallScope::DialogueTurn {
                turn_id: ene_domain::id::TurnId::new_uuid(),
            },
        );
        let shape = Shape::of(&call, declared, &[]);
        Judged::of(
            &Settings::default(),
            shape,
            Risk::Mutating,
            WorkOrigin::User,
        )
    }

    /// One allow rule.
    fn allow_rule(tool: &str, pattern: &str) -> Rule {
        Rule {
            effect: crate::settings::Effect::Allow,
            tool: tool.to_owned(),
            pattern: pattern.to_owned(),
            scope: String::new(),
        }
    }

    #[test]
    fn a_rule_names_a_send_only_when_its_literal_is_one() {
        let push = judged(
            "shell",
            serde_json::json!({"command": "git push origin main"}),
            None,
        );
        assert!(names(&allow_rule("shell", "git push *"), &push.shape));
        assert!(names(&allow_rule("", "git push"), &push.shape));
        for pattern in ["git *", "git p*", "*", "git"] {
            assert!(
                !names(&allow_rule("shell", pattern), &push.shape),
                "{pattern} names no send"
            );
        }
        let clean = judged(
            "shell",
            serde_json::json!({"command": "git clean -fdx"}),
            None,
        );
        assert!(
            !names(&allow_rule("", "git clean *"), &clean.shape),
            "`git clean` alone is no broad delete"
        );
        assert!(
            names(&allow_rule("", "git clean -f*"), &clean.shape),
            "the flag that deletes is what the rule must carry"
        );
    }

    #[test]
    fn a_ui_rule_must_carry_the_label_it_presses() {
        let press = judged(
            "computer.click",
            serde_json::json!({"app": "Mail", "label": "Send"}),
            None,
        );
        assert!(!names(&allow_rule("computer.click", "Mail"), &press.shape));
        assert!(names(
            &allow_rule("computer.click", "Mail Send"),
            &press.shape
        ));
    }

    #[test]
    fn a_tool_rule_names_a_tool_only_by_its_exact_name() {
        let send = judged("mcp_mail__send_message", serde_json::json!({}), None);
        assert!(names(
            &allow_rule("mcp_mail__send_message", ""),
            &send.shape
        ));
        assert!(!names(&allow_rule("mcp_mail__*", ""), &send.shape));
        assert!(!names(
            &allow_rule("", "mcp_mail__send_message"),
            &send.shape
        ));
    }

    #[test]
    fn a_confirmation_offers_only_the_buttons_that_are_honoured() {
        let ordinary = judged(
            "workspace.write",
            serde_json::json!({"path": "/u/ene/a"}),
            None,
        );
        assert_eq!(ordinary.buttons(), Buttons::Ordinary);
        assert_eq!(
            offered(&ordinary),
            vec!["allow_once", "allow_scope", "always_allow", "deny"]
        );
        let send = judged("shell", serde_json::json!({"command": "git push"}), None);
        assert_eq!(send.buttons(), Buttons::Named);
        assert_eq!(offered(&send), vec!["allow_once", "always_allow", "deny"]);
        let chained = judged(
            "shell",
            serde_json::json!({"command": "git push && rm -rf /"}),
            None,
        );
        assert_eq!(chained.buttons(), Buttons::Once, "nothing can be named");
        let proactive = judged(
            "workspace.write",
            serde_json::json!({"path": "/u/ene/a"}),
            None,
        );
        let proactive = Judged::of(
            &Settings::default(),
            proactive.shape,
            Risk::Mutating,
            WorkOrigin::Proactive,
        );
        assert_eq!(proactive.buttons(), Buttons::Once);
    }

    #[test]
    fn a_path_that_never_reads_a_grant_offers_one_answer() {
        let settings = settings_of(&serde_json::json!({
            "rules": [{ "effect": "ask", "pattern": "make" }]
        }));
        let mut asked = judged(
            "shell",
            serde_json::json!({"command": "make install"}),
            None,
        );
        asked.strict = strict(&settings, &asked.shape);
        assert_eq!(
            asked.buttons(),
            Buttons::Once,
            "a scope saved from an ask rule would be asked for again"
        );
        assert_eq!(offered(&asked), vec!["allow_once", "deny"]);

        let cautious = settings_of(&serde_json::json!({ "mode": "cautious" }));
        let mut ordinary = judged(
            "workspace.write",
            serde_json::json!({"path": "/u/ene/a"}),
            None,
        );
        assert_eq!(ordinary.buttons(), Buttons::Ordinary);
        ordinary.strict = strict(&cautious, &ordinary.shape);
        assert_eq!(ordinary.buttons(), Buttons::Once);
    }

    /// Settings as the host hands them over.
    fn settings_of(values: &serde_json::Value) -> Settings {
        Settings::from_map(&values.as_object().cloned().unwrap_or_default())
    }
}
