mod assessment;
mod dialogue;

use assessment::{assess, assessment_payload, rule_effect};
pub(crate) use dialogue::policy_tool;

use crate::configuration::ConfigurationCommands as _;
use crate::device::DeviceCommands as _;

use crate::{
    actor::{Actor, Host, id},
    chat::Dialogue,
    error::{conflict, denied, invalid, missing},
    model::{Models, truncate},
    store,
};
use anyhow::Result;
use ene_core::policy::{Action, Assessment, Effect, Gate, Mode, Rule, RuleEffect, gate};
use ene_rpc::{self as w, approval_answer::Choice, event::Payload, model_selection::Role};
use serde_json::{Map, Value, json};
use std::time::Duration;
use tokio::sync::{Semaphore, oneshot};
use tokio_util::sync::CancellationToken;

pub(crate) struct Pending {
    pub card: w::Approval,
    action: Action,
    revision: u64,
    response: oneshot::Sender<Option<u64>>,
}

#[derive(Clone)]
pub(crate) struct Operation {
    pub companion: String,
    pub run: String,
    pub brief: String,
    pub cancel: CancellationToken,
}

pub(crate) struct Authorization {
    pub(crate) digest: String,
    companion: String,
    run: String,
    pub(crate) revision: u64,
}

impl Authorization {
    pub(crate) fn verify(
        &self,
        actor: &Actor,
        operation: &Operation,
        action: &Action,
    ) -> Result<()> {
        if self.revision != actor.authorization_revision {
            return Err(conflict("policy changed before execution"));
        }
        if operation.cancel.is_cancelled()
            || self.companion != operation.companion
            || self.run != operation.run
        {
            return Err(denied("operation is no longer authorized"));
        }
        actor.check_operation(&operation.companion, &operation.run, action)?;
        action.verify(&self.digest)
    }
}

struct AssessmentInput {
    stage: Gate,
    models: Models,
    policy: w::Policy,
    rules: Vec<w::Rule>,
    assessment: Option<(w::ModelSelection, w::Connection)>,
    revision: u64,
}

impl Host {
    pub(crate) async fn authorize(
        &self,
        operation: &Operation,
        action: Action,
    ) -> Result<Authorization> {
        let digest = action.digest()?;
        let candidate = action.clone();
        let companion = operation.companion.clone();
        let run = operation.run.clone();
        let input = self
            .call(move |actor| {
                Box::pin(async move { gate_input(actor, &companion, &run, &candidate).await })
            })
            .await?;
        let judged = if input.stage == Gate::Assess {
            if let Some((selection, connection)) = input.assessment {
                let data = assessment_payload(&action, operation, &input.policy, &input.rules)?;
                assess(&input.models, selection, connection, operation, &data).await?
            } else {
                false
            }
        } else {
            false
        };

        let operation_for_stage = operation.clone();
        let candidate = action.clone();
        let previous = input.revision;
        let (response, revision) = self
            .call(move |actor| {
                Box::pin(async move {
                    actor
                        .approval_stage(operation_for_stage, candidate, previous, judged)
                        .await
                })
            })
            .await?;
        let revision = if let Some(response) = response {
            let approved = tokio::select! {
                () = operation.cancel.cancelled() => return Err(denied("operation cancelled")),
                approved = response => approved.ok().flatten(),
            };
            approved.ok_or_else(|| denied("operation refused"))?
        } else {
            revision
        };
        if operation.cancel.is_cancelled() {
            return Err(denied("operation cancelled"));
        }
        Ok(Authorization {
            digest,
            companion: operation.companion.clone(),
            run: operation.run.clone(),
            revision,
        })
    }

    pub(crate) async fn verify_authorization(
        &self,
        operation: Operation,
        action: Action,
        authorization: Authorization,
    ) -> Result<()> {
        self.call(move |actor| {
            Box::pin(async move { authorization.verify(actor, &operation, &action) })
        })
        .await
    }
}

type ApprovalResponse = oneshot::Receiver<Option<u64>>;

pub(crate) trait ApprovalCommands {
    async fn approval_stage(
        &mut self,
        operation: Operation,
        action: Action,
        previous: u64,
        assessed: bool,
    ) -> Result<(Option<ApprovalResponse>, u64)>;
    async fn answer(&mut self, request: w::ApprovalAnswer) -> Result<w::Empty>;
    async fn answer_from(
        &mut self,
        request: w::ApprovalAnswer,
        source: &'static str,
    ) -> Result<w::Empty>;
    fn check_operation(&self, companion: &str, run: &str, action: &Action) -> Result<()>;
}

async fn gate_input(
    actor: &Actor,
    companion: &str,
    run: &str,
    action: &Action,
) -> Result<AssessmentInput> {
    actor.check_operation(companion, run, action)?;
    let settings = actor.settings().await?;
    let policy = settings.policy.into_option().unwrap_or_default();
    let rules = settings.rules;
    let stage = evaluate(action, &policy, &rules)?;
    let assessment = if stage == Gate::Assess {
        let companion = actor.companion(companion).await?;
        actor.selection(&companion, Role::Policy).await.ok()
    } else {
        None
    };
    Ok(AssessmentInput {
        stage,
        models: actor.models.clone(),
        policy,
        rules,
        assessment,
        revision: actor.authorization_revision,
    })
}

fn map_rule(rule: &w::Rule) -> Rule {
    let optional = |value: &str| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let mode = rule_effect(rule);
    Rule {
        digest: rule.digest.clone(),
        operation: optional(&rule.operation),
        receiver: optional(&rule.receiver),
        effect: parse_effect(&rule.effect),
        pattern: optional(&rule.pattern),
        mode,
        allow: mode != RuleEffect::Deny,
    }
}

pub(crate) fn parse_effect(name: &str) -> Option<Effect> {
    match name.trim().to_ascii_lowercase().as_str() {
        "read" => Some(Effect::Read),
        "write" => Some(Effect::Write),
        "execute" => Some(Effect::Execute),
        "send" => Some(Effect::Send),
        "delete" => Some(Effect::Delete),
        "payment" => Some(Effect::Payment),
        "system" => Some(Effect::System),
        _ => None,
    }
}

impl ApprovalCommands for Actor {
    async fn approval_stage(
        &mut self,
        operation: Operation,
        action: Action,
        previous: u64,
        assessed: bool,
    ) -> Result<(Option<ApprovalResponse>, u64)> {
        let Operation {
            companion,
            run,
            cancel,
            ..
        } = operation;
        if cancel.is_cancelled() {
            return Err(denied("operation cancelled"));
        }
        let digest = action.digest()?;
        self.check_operation(&companion, &run, &action)?;
        let settings = self.settings().await?;
        let policy = settings.policy.into_option().unwrap_or_default();
        let stage = evaluate(&action, &policy, &settings.rules)?;
        let revision = self.authorization_revision;
        let name = &action.target().operation;
        let mut db = self.db.acquire().await?;
        match stage {
            Gate::Deny => {
                store::audit(&mut db, name, "denied", "mechanical").await?;
                Err(denied("operation prohibited"))
            }
            Gate::Allow => {
                store::audit(&mut db, name, "allowed", "mechanical").await?;
                Ok((None, revision))
            }
            Gate::Assess if assessed && previous == revision => {
                store::audit(&mut db, name, "allowed", "assessment").await?;
                Ok((None, revision))
            }
            Gate::Card | Gate::Assess => {
                let card = w::Approval {
                    id: id(),
                    companion_id: companion,
                    run_id: run,
                    operation: name.clone(),
                    receiver: action.target().receiver.clone(),
                    effect: effect_name(action.target().effect).into(),
                    arguments_json: serde_json::to_string(action.arguments())?,
                    digest,
                    card_only: stage == Gate::Card,
                    standing_allowed: !requires_card(&policy, name, &settings.rules, &action)?,
                    device_id: action
                        .target()
                        .device
                        .as_ref()
                        .map_or_else(String::new, |(id, _)| id.clone()),
                    ..Default::default()
                };
                store::audit(&mut db, name, "pending", "card").await?;
                let (response, receive) = oneshot::channel();
                self.approvals.insert(
                    card.id.clone(),
                    Pending {
                        card: card.clone(),
                        action,
                        revision,
                        response,
                    },
                );
                self.report(
                    card.companion_id.clone(),
                    format!("[Approval pending] {}", card.operation),
                );
                self.emit(Payload::Approval(Box::new(card)));
                Ok((Some(receive), revision))
            }
        }
    }

    async fn answer(&mut self, request: w::ApprovalAnswer) -> Result<w::Empty> {
        self.answer_from(request, "card").await
    }

    async fn answer_from(
        &mut self,
        request: w::ApprovalAnswer,
        source: &'static str,
    ) -> Result<w::Empty> {
        let key = store::key(request.mutation.as_option())?;
        let hash = store::fingerprint(&("approval", &request))?;
        let mut tx = self.db.begin().await?;
        if let Some(saved) = store::replay(&mut tx, &key.request_key, &hash).await? {
            return Ok(saved);
        }
        let pending = self
            .approvals
            .get(&request.id)
            .ok_or_else(|| missing("approval no longer pending"))?;
        if pending.card_only_for(source) {
            return Err(denied("approval requires a card"));
        }
        self.check_operation(
            &pending.card.companion_id,
            &pending.card.run_id,
            &pending.action,
        )?;
        pending
            .action
            .verify(&request.digest)
            .map_err(|_| conflict("approval digest changed"))?;
        let policy: w::Policy = store::get(&mut tx, "policy", "owner")
            .await?
            .unwrap_or_default();
        let rules = store::list(&mut tx, "rule").await?;
        if self.authorization_revision != pending.revision
            || evaluate(&pending.action, &policy, &rules)? == Gate::Deny
        {
            return Err(conflict("policy changed while approval was pending"));
        }
        let choice = request
            .choice
            .as_known()
            .filter(|choice| *choice != Choice::Unspecified)
            .ok_or_else(|| invalid("approval choice required"))?;
        if choice == Choice::AlwaysAllow
            && requires_card(&policy, &pending.card.operation, &rules, &pending.action)?
        {
            return Err(denied("this operation requires confirmation every time"));
        }
        let allow = choice != Choice::Deny;
        let mut rule_added = false;
        if choice == Choice::AlwaysAllow {
            let rule = w::Rule {
                digest: pending.action.rule_digest()?,
                operation: pending.card.operation.clone(),
                receiver: pending.card.receiver.clone(),
                effect: pending.card.effect.clone(),
                allow: true,
                ..Default::default()
            };
            if store::get::<w::Rule>(&mut tx, "rule", &rule.digest)
                .await?
                .is_none()
            {
                store::put(&mut tx, "rule", &rule.digest, 0, &rule).await?;
                rule_added = true;
            }
        }
        store::audit(
            &mut tx,
            &pending.card.operation,
            if allow { "allowed" } else { "denied" },
            source,
        )
        .await?;
        let response = w::Empty::default();
        store::acknowledge(&mut tx, &key.request_key, &hash, &response).await?;
        tx.commit().await?;
        if rule_added {
            self.authorization_revision += 1;
        }
        if let Some(pending) = self.approvals.remove(&request.id) {
            let _closed = pending
                .response
                .send(allow.then_some(self.authorization_revision));
        }
        if rule_added {
            self.approvals.clear();
        }
        self.announce_snapshot().await?;
        Ok(response)
    }

    fn check_operation(&self, companion: &str, run: &str, action: &Action) -> Result<()> {
        let dialogue = action.target().device.is_some()
            && (action.target().operation.starts_with("body.")
                || action.target().operation.starts_with("eye."))
            && self
                .turns
                .get(companion)
                .is_some_and(|turn| turn.id == run && !turn.cancel.is_cancelled());
        if !run.is_empty()
            && !dialogue
            && !self.work.values().any(|work| {
                work.session.companion_id == companion
                    && work
                        .active
                        .as_ref()
                        .is_some_and(|active| active.id == run && !active.cancel.is_cancelled())
            })
        {
            return Err(denied("work run is no longer active"));
        }
        if let Some((device, generation)) = &action.target().device
            && self
                .active(device, *generation)
                .map_or(true, |active| active.companion_id != companion)
        {
            return Err(conflict("device activation changed"));
        }
        Ok(())
    }
}

impl Pending {
    fn card_only_for(&self, source: &str) -> bool {
        self.card.card_only && source != "card"
    }
}

pub(crate) fn evaluate(action: &Action, policy: &w::Policy, rules: &[w::Rule]) -> Result<Gate> {
    let rules = rules.iter().map(map_rule).collect::<Vec<_>>();
    let mode = if policy.full_access {
        Mode::FullAccess
    } else {
        Mode::Standard
    };
    let always = action.requires_confirmation()
        || policy
            .always_confirm
            .iter()
            .any(|name| name == &action.target().operation);
    gate(action, &rules, mode, always)
}

fn requires_card(
    policy: &w::Policy,
    name: &str,
    rules: &[w::Rule],
    action: &Action,
) -> Result<bool> {
    Ok(action.requires_confirmation()
        || policy.always_confirm.iter().any(|rule| rule == name)
        || ene_core::policy::has_confirmation_rule(
            action,
            &rules.iter().map(map_rule).collect::<Vec<_>>(),
        )?)
}

fn effect_name(effect: Effect) -> &'static str {
    match effect {
        Effect::Read => "read",
        Effect::Write => "write",
        Effect::Execute => "execute",
        Effect::Send => "send",
        Effect::Delete => "delete",
        Effect::Payment => "payment",
        Effect::System => "system",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_core::policy::Target;

    fn action(operation: &str, effect: Effect, arguments: Value) -> Result<Action> {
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

    fn saved_rule(
        operation: &str,
        receiver: &str,
        effect: &str,
        pattern: &str,
        mode: w::RuleEffect,
    ) -> w::Rule {
        w::Rule {
            digest: format!("op:{operation}"),
            operation: operation.into(),
            receiver: receiver.into(),
            effect: effect.into(),
            allow: true,
            pattern: pattern.into(),
            effect_mode: mode.into(),
            ..Default::default()
        }
    }

    #[test]
    fn every_saved_rule_field_reaches_the_policy_rule() -> Result<()> {
        let rule = saved_rule(
            "work.*",
            "workspace/local",
            "Read",
            "src/*.rs",
            w::RuleEffect::RULE_EFFECT_CONFIRM,
        );
        let mapped = map_rule(&rule);
        assert_eq!(mapped.digest, "op:work.*");
        assert_eq!(mapped.operation.as_deref(), Some("work.*"));
        assert_eq!(mapped.receiver.as_deref(), Some("workspace/local"));
        // Effect names normalise, so a UI spelling cannot silently widen a rule.
        assert_eq!(mapped.effect, Some(Effect::Read));
        assert_eq!(mapped.pattern.as_deref(), Some("src/*.rs"));
        assert!(mapped.allow);
        assert_eq!(mapped.effective_mode(), RuleEffect::Confirm);

        let legacy = w::Rule {
            digest: "op:work.*".into(),
            operation: "work.*".into(),
            allow: false,
            ..Default::default()
        };
        assert_eq!(map_rule(&legacy).effective_mode(), RuleEffect::Deny);
        Ok(())
    }

    #[test]
    fn read_scope_rule_cannot_allow_write_or_execute() -> Result<()> {
        let policy = w::Policy::default();
        let read = action("work.read", Effect::Read, json!({"path": "src/main.rs"}))?;
        let write = action("work.write", Effect::Write, json!({"path": "src/main.rs"}))?;
        let exec = action("work.shell", Effect::Execute, json!({"task": "test"}))?;
        let rules = vec![saved_rule(
            "work.*",
            "workspace/local",
            "read",
            "",
            w::RuleEffect::RULE_EFFECT_ALLOW,
        )];
        assert_eq!(evaluate(&read, &policy, &rules)?, Gate::Allow);
        assert_eq!(evaluate(&write, &policy, &rules)?, Gate::Assess);
        assert_eq!(evaluate(&exec, &policy, &rules)?, Gate::Card);
        // The same rule without an effect keeps covering every permission class.
        let open = vec![saved_rule(
            "work.*",
            "",
            "",
            "",
            w::RuleEffect::RULE_EFFECT_ALLOW,
        )];
        assert_eq!(evaluate(&write, &policy, &open)?, Gate::Allow);
        Ok(())
    }

    #[test]
    fn saved_pattern_scopes_the_target_and_safe_body_actions_stay_fast() -> Result<()> {
        let policy = w::Policy::default();
        let notes = action("work.write", Effect::Write, json!({"path": "notes/a.md"}))?;
        let source = action("work.write", Effect::Write, json!({"path": "src/main.rs"}))?;
        let rules = vec![saved_rule(
            "work.write",
            "",
            "write",
            "src/*.rs",
            w::RuleEffect::RULE_EFFECT_ALLOW,
        )];
        assert_eq!(evaluate(&source, &policy, &rules)?, Gate::Allow);
        assert_eq!(evaluate(&notes, &policy, &rules)?, Gate::Assess);

        for operation in [
            "body.motion",
            "body.expression",
            "body.look_at",
            "body.perch",
        ] {
            let action = Action::new(
                Target {
                    receiver: "body/ene".into(),
                    revision: "rev-1".into(),
                    operation: operation.into(),
                    effect: Effect::Read,
                    device: Some(("device-1".into(), 1)),
                },
                serde_json::from_value(json!({"motion": "wave"}))?,
            )?;
            assert_eq!(evaluate(&action, &policy, &[])?, Gate::Allow, "{operation}");
            for (mode, expected) in [
                (w::RuleEffect::RULE_EFFECT_ALLOW, Gate::Allow),
                (w::RuleEffect::RULE_EFFECT_ASK_LLM, Gate::Assess),
                (w::RuleEffect::RULE_EFFECT_CONFIRM, Gate::Card),
                (w::RuleEffect::RULE_EFFECT_DENY, Gate::Deny),
            ] {
                let mut rule = saved_rule(operation, "body/ene", "read", "", mode);
                rule.allow = mode == w::RuleEffect::RULE_EFFECT_DENY;
                assert_eq!(evaluate(&action, &policy, &[rule])?, expected);
            }
        }
        Ok(())
    }
}
