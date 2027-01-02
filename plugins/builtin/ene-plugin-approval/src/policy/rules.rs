//! Stage 1 of the Auto-First approval: the fast static rules, in the order the
//! design fixes ([work](docs/design/work.md) 3-2). A call this stage cannot pass
//! is asked or screened, never refused.

use ene_domain::safety::{Answerer, ApprovalAnswer, InteractionChoice, InteractionChoiceStyle};
use ene_domain::types::{LocalizedText, Risk, WorkOrigin};
use ene_plugin_abi::hooks::{AskRequest, BeforeToolInput, BeforeToolVerdict};

use super::decision::{self, Budget};
use super::grants::{GrantKind, NewGrant};
use crate::ApprovalSession;
use crate::inspect::shape::{Escalation, Shape};
use crate::settings::{Matched, Mode, Preset, Rule, Settings};

#[derive(Clone, Debug)]
pub(crate) struct Judged {
    pub(crate) shape: Shape,
    /// The risk this one call is held to, arguments included.
    pub(crate) risk: Risk,
    pub(crate) escalation: Escalation,
    pub(crate) strict: bool,
}

impl Judged {
    pub(crate) fn of(
        settings: &Settings,
        matched: &Matched<'_>,
        shape: Shape,
        base: Risk,
        origin: WorkOrigin,
    ) -> Self {
        let risk = shape.risk(base);
        let escalation = Escalation {
            sends: shape.sends(),
            deletes: shape.deletes(),
            presses: shape.press.is_some(),
            external: risk == Risk::External,
            proactive: origin == WorkOrigin::Proactive && risk != Risk::ReadOnly,
        };
        Self {
            strict: strict(settings, matched, &shape),
            shape,
            risk,
            escalation,
        }
    }

    pub(crate) fn reads(&self) -> bool {
        self.risk == Risk::ReadOnly
    }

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

fn strict(settings: &Settings, matched: &Matched<'_>, shape: &Shape) -> bool {
    settings.mode == Mode::Cautious
        || matched.ask.is_some()
        || settings.preset(shape) == Some(Preset::Cautious)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Buttons {
    /// Once, a broad scope for this work, that scope for good, no.
    Ordinary,
    /// Once, this one operation for good, no.
    Named,
    /// Once, no.
    Once,
}

enum Outcome {
    Final(BeforeToolVerdict),
    Decide { ask_user: bool },
}

pub(crate) async fn before_tool(
    session: &ApprovalSession,
    input: BeforeToolInput,
) -> anyhow::Result<BeforeToolVerdict> {
    let settings = session.settings();
    let shape = Shape::of(
        &input.call,
        input.context.tool.as_ref(),
        &input.context.work_folders,
    );
    let matched = settings.matched(&shape);
    // A rule that refuses settles the call in every mode and against any
    // answer, before a model is asked anything about it.
    if let Some(rule) = matched.deny {
        return Ok(deny_by_rule(rule));
    }
    let budget = Budget::new(settings.decision_timeout_ms);
    let base = session.base_risk(settings, &input, &shape, &budget).await;
    let judged = Judged::of(settings, &matched, shape, base, input.context.origin);
    if let Some(answer) = input.context.answer.clone() {
        return Ok(answered(session, &judged, &answer, &input).await);
    }
    match plan(session, settings, &judged, &matched, &input).await {
        Outcome::Final(verdict) => Ok(verdict),
        Outcome::Decide { ask_user } => {
            Ok(decision::decide(session, &input, settings, &judged, ask_user, &budget).await)
        }
    }
}

async fn plan(
    session: &ApprovalSession,
    settings: &Settings,
    judged: &Judged,
    matched: &Matched<'_>,
    input: &BeforeToolInput,
) -> Outcome {
    match settings.mode {
        Mode::AllowAll => Outcome::Final(relaxed(judged, matched)),
        Mode::Cautious => Outcome::Final(cautious(judged)),
        Mode::Auto => auto(session, settings, judged, matched, input).await,
    }
}

fn relaxed(judged: &Judged, matched: &Matched<'_>) -> BeforeToolVerdict {
    match matched.ask {
        Some(rule) => ask_by_rule(judged, rule),
        None => BeforeToolVerdict::Allow,
    }
}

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

async fn auto(
    session: &ApprovalSession,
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
            || session.granted_operation(&judged.shape).await;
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
    // The cheap answers come first, so a call inside a work folder never reads
    // the grants out of storage.
    let allowed = !matched.allow.is_empty()
        || preset == Some(Preset::AllowAll)
        || judged.shape.reads_status()
        || judged.shape.runs_inside(folders)
        || (judged.shape.file_operation() && judged.shape.paths_inside(folders))
        || session
            .covers_grant(input.context.work_session_id.as_str(), &judged.shape)
            .await;
    if allowed {
        return Outcome::Final(BeforeToolVerdict::Allow);
    }
    Outcome::Decide { ask_user: false }
}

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
        return crate::inspect::actions::sends(literal)
            || crate::inspect::actions::deletes(literal);
    }
    rule.names_the_tool(&shape.tool)
}

async fn answered(
    session: &ApprovalSession,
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
    if !choices(judged).iter().any(|offered| offered.id == choice) {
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
        session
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

fn choices(judged: &Judged) -> Vec<InteractionChoice> {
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
                let prefix = crate::inspect::actions::is_a_group_name(&value);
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

fn ask_user(judged: &Judged, ja: &str, en: &str) -> BeforeToolVerdict {
    ask_with(judged, Answerer::User, localized(ja, en))
}

fn deny_by_rule(rule: &Rule) -> BeforeToolVerdict {
    BeforeToolVerdict::Deny {
        reason: format!("the approval rule `{}` denies this call", rule.label()),
    }
}

fn ask_by_rule(judged: &Judged, rule: &Rule) -> BeforeToolVerdict {
    ask_user(
        judged,
        &format!("ルール `{}` により確認します。", rule.label()),
        &format!("The rule `{}` asks before this call runs.", rule.label()),
    )
}

fn ask_again(judged: &Judged) -> BeforeToolVerdict {
    ask_user(
        judged,
        "この確認への回答が読めませんでした。もう一度確認します。",
        "This answer could not be read, so it asks again.",
    )
}

pub(crate) fn localized(ja: &str, en: &str) -> LocalizedText {
    LocalizedText::ja_en(ja, en)
}
