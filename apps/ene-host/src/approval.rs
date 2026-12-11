//! Asks before a companion acts: rules and the mode decide, the policy model
//! judges in the auto mode, and a person answers the rest on a card or in
//! conversation. An approval holds the exact call it allows.
use crate::{
    actor::{Actor, Host, id},
    error::{denied, invalid, missing},
    model::Models,
    store,
};
use anyhow::Result;
use ene_core::policy::{
    Action, DialogueAnswer, Gate, Mode, Rule, RuleEffect, assessment, dialogue_answer, gate,
};
use ene_rpc::{self as w, approval_answer::Choice, event::Payload, model_selection::Role};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// How long the policy model may take before a person is asked instead.
const ASSESSMENT_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) struct Pending {
    pub card: w::Approval,
    action: Action,
    response: oneshot::Sender<bool>,
}

#[derive(Clone)]
pub(crate) struct Operation {
    pub companion: String,
    pub run: String,
    pub brief: String,
    pub cancel: CancellationToken,
}

/// Permission to run one exact call within one run.
pub(crate) struct Authorization {
    action: Action,
    companion: String,
    run: String,
}

impl Authorization {
    /// Checks, right before execution, that the run is still live and that the
    /// call is the one that was allowed.
    pub(crate) fn verify(
        &self,
        actor: &Actor,
        operation: &Operation,
        action: &Action,
    ) -> Result<()> {
        if operation.cancel.is_cancelled()
            || self.companion != operation.companion
            || self.run != operation.run
            || self.action != *action
        {
            return Err(denied("operation is no longer authorized"));
        }
        check_operation(actor, &operation.companion, &operation.run, action)
    }
}

/// What the policy model needs, read on the actor and used off it.
struct Assessment {
    models: Models,
    selection: w::ModelSelection,
    connection: w::Connection,
    policy: String,
}

impl Host {
    pub(crate) async fn authorize(
        &self,
        operation: &Operation,
        action: Action,
    ) -> Result<Authorization> {
        let authorization = Authorization {
            action: action.clone(),
            companion: operation.companion.clone(),
            run: operation.run.clone(),
        };
        let (decision, assessment) = {
            let operation = operation.clone();
            let action = action.clone();
            self.call(move |actor| {
                Box::pin(async move { decide(actor, &operation, &action).await })
            })
            .await?
        };
        let ask_person = match decision {
            Gate::Allow => false,
            Gate::Deny => return Err(denied("operation prohibited")),
            Gate::Ask => true,
            Gate::Assess => !assess(assessment, operation, &action).await,
        };
        if ask_person {
            let response = {
                let operation = operation.clone();
                self.call(move |actor| {
                    Box::pin(async move { ask(actor, &operation, action).await })
                })
                .await?
            };
            tokio::select! {
                () = operation.cancel.cancelled() => return Err(denied("operation cancelled")),
                allowed = response => if !allowed.unwrap_or(false) {
                    return Err(denied("operation refused"));
                },
            }
        } else {
            let name = action.operation().to_owned();
            let source = if decision == Gate::Assess {
                "assessment"
            } else {
                "rule"
            };
            self.call(move |actor| {
                Box::pin(async move {
                    store::audit(&mut *actor.db.acquire().await?, &name, "allowed", source).await
                })
            })
            .await?;
        }
        if operation.cancel.is_cancelled() {
            return Err(denied("operation cancelled"));
        }
        Ok(authorization)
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

async fn decide(
    actor: &mut Actor,
    operation: &Operation,
    action: &Action,
) -> Result<(Gate, Option<Assessment>)> {
    check_operation(actor, &operation.companion, &operation.run, action)?;
    let mut db = actor.db.acquire().await?;
    let (policy, rules) = crate::configuration::policy_rules(&mut db).await?;
    let decision = evaluate(action, &policy, &rules);
    if decision == Gate::Deny {
        store::audit(&mut db, action.operation(), "denied", "rule").await?;
    }
    drop(db);
    let assessment = if decision == Gate::Assess {
        let companion = actor.companion(&operation.companion).await?;
        actor
            .selection(&companion, Role::Policy)
            .await
            .ok()
            .map(|(selection, connection)| Assessment {
                models: actor.models.clone(),
                selection,
                connection,
                policy: policy.text,
            })
    } else {
        None
    };
    Ok((decision, assessment))
}

/// Asks the policy model; anything short of a confident allow asks a person.
async fn assess(input: Option<Assessment>, operation: &Operation, action: &Action) -> bool {
    let Some(input) = input else {
        return false;
    };
    let Ok(Some(data)) = assessment::payload(action, &operation.brief, &input.policy) else {
        return false;
    };
    let ruling = async {
        let model = input
            .models
            .model(input.selection, input.connection)
            .await?;
        assessment::permits(&model.text(assessment::PROMPT, &data).await?)
    };
    tokio::select! {
        () = operation.cancel.cancelled() => false,
        result = tokio::time::timeout(ASSESSMENT_TIMEOUT, ruling) => matches!(result, Ok(Ok(true))),
    }
}

pub(crate) async fn ask(
    actor: &mut Actor,
    operation: &Operation,
    action: Action,
) -> Result<oneshot::Receiver<bool>> {
    if operation.cancel.is_cancelled() {
        return Err(denied("operation cancelled"));
    }
    check_operation(actor, &operation.companion, &operation.run, &action)?;
    let card = w::Approval {
        id: id(),
        companion_id: operation.companion.clone(),
        run_id: operation.run.clone(),
        operation: action.operation().to_owned(),
        receiver: action.receiver().to_owned(),
        arguments_json: serde_json::to_string(action.arguments())?,
        device_id: action
            .device()
            .map_or_else(String::new, |(device, _)| device.clone()),
        ..Default::default()
    };
    store::audit(
        &mut *actor.db.acquire().await?,
        &card.operation,
        "pending",
        "card",
    )
    .await?;
    let (response, receive) = oneshot::channel();
    actor.conversations.report(
        card.companion_id.clone(),
        format!("[Approval pending] {}", card.operation),
    );
    actor.emit(Payload::Approval(Box::new(card.clone())));
    actor.approvals.pending.insert(
        card.id.clone(),
        Pending {
            card,
            action,
            response,
        },
    );
    Ok(receive)
}

pub(crate) async fn answer(actor: &mut Actor, request: w::ApprovalAnswer) -> Result<w::Empty> {
    let choice = request
        .choice
        .as_known()
        .filter(|choice| *choice != Choice::Unspecified)
        .ok_or_else(|| invalid("approval choice required"))?;
    resolve(actor, &request.id, choice, "card").await?;
    Ok(w::Empty::default())
}

/// Treats a person's direct message as an answer when it is one: a bare
/// "いいよ" answers the companion's only pending card, `承認 <id>` the card it
/// names. Returns whether the message answered a card.
pub(crate) async fn answer_in_conversation(
    actor: &mut Actor,
    companion: &str,
    text: &str,
) -> Result<bool> {
    let Some(DialogueAnswer { allow, id }) = dialogue_answer(text) else {
        return Ok(false);
    };
    let mut cards = actor
        .approvals
        .pending
        .values()
        .filter(|pending| pending.card.companion_id == companion)
        .map(|pending| pending.card.id.clone());
    let target = match id {
        Some(id) => cards.find(|card| *card == id),
        None => cards.next().filter(|_| cards.next().is_none()),
    };
    let Some(target) = target else {
        return Ok(false);
    };
    let choice = if allow { Choice::Allow } else { Choice::Deny };
    resolve(actor, &target, choice, "conversation").await?;
    Ok(true)
}

async fn resolve(actor: &mut Actor, id: &str, choice: Choice, source: &str) -> Result<()> {
    let pending = actor
        .approvals
        .pending
        .remove(id)
        .ok_or_else(|| missing("approval no longer pending"))?;
    let allow = choice != Choice::Deny;
    let mut tx = actor.db.begin().await?;
    if choice == Choice::AlwaysAllow {
        let mut rule = w::Rule {
            operation: pending.action.operation().to_owned(),
            effect: w::RuleEffect::Allow.into(),
            ..Default::default()
        };
        rule.id = crate::configuration::rule_id(&rule)?;
        if store::get::<w::Rule>(&mut tx, "rule", &rule.id)
            .await?
            .is_none()
        {
            store::put_setting(&mut tx, &mut rule).await?;
        }
    }
    let decision = if allow { "allowed" } else { "denied" };
    store::audit(&mut tx, &pending.card.operation, decision, source).await?;
    tx.commit().await?;
    let _closed = pending.response.send(allow);
    actor.announce_snapshot().await
}

/// Whether the run (or the device activation) the call belongs to is still live.
fn check_operation(actor: &Actor, companion: &str, run: &str, action: &Action) -> Result<()> {
    let dialogue = action.device().is_some_and(|(device, _)| {
        actor.devices.get(device.as_str()).is_some_and(|device| {
            device
                .capabilities
                .iter()
                .any(|capability| capability.name == action.operation() && capability.dialogue)
        })
    }) && actor
        .conversations
        .turns
        .get(companion)
        .is_some_and(|turn| turn.id == run && !turn.cancel.is_cancelled());
    if !run.is_empty()
        && !dialogue
        && !actor.work.values().any(|work| {
            work.session.companion_id == companion
                && work
                    .active
                    .as_ref()
                    .is_some_and(|active| active.id == run && !active.cancel.is_cancelled())
        })
    {
        return Err(denied("work run is no longer active"));
    }
    if let Some((device, generation)) = action.device()
        && crate::device::active(actor, device, *generation)
            .map_or(true, |active| active.companion_id != companion)
    {
        return Err(denied("device activation changed"));
    }
    Ok(())
}

pub(crate) fn evaluate(action: &Action, policy: &w::Policy, rules: &[w::Rule]) -> Gate {
    let rules: Vec<_> = rules
        .iter()
        .map(|rule| Rule {
            operation: &rule.operation,
            pattern: &rule.pattern,
            effect: match rule.effect.as_known() {
                Some(w::RuleEffect::Allow) => RuleEffect::Allow,
                Some(w::RuleEffect::Ask) => RuleEffect::Ask,
                _ => RuleEffect::Deny,
            },
        })
        .collect();
    let mode = match policy.mode.as_known() {
        Some(w::ApprovalMode::Auto) => Mode::Auto,
        Some(w::ApprovalMode::Full) => Mode::Full,
        _ => Mode::Standard,
    };
    gate(action, &rules, mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn action(operation: &str) -> Result<Action> {
        let Some(arguments) = json!({"path": "notes.md"}).as_object().cloned() else {
            anyhow::bail!("object");
        };
        Action::new("workspace/local", operation, arguments)
    }

    fn pending(id: &str, companion: &str) -> Result<(Pending, oneshot::Receiver<bool>)> {
        let (response, answered) = oneshot::channel();
        let card = w::Approval {
            id: id.into(),
            companion_id: companion.into(),
            operation: "work.write".into(),
            ..Default::default()
        };
        Ok((
            Pending {
                card,
                action: action("work.write")?,
                response,
            },
            answered,
        ))
    }

    #[test]
    fn saved_rules_and_the_mode_reach_the_gate() -> Result<()> {
        let write = action("work.write")?;
        let rule = |effect: w::RuleEffect| w::Rule {
            operation: "work.*".into(),
            effect: effect.into(),
            ..Default::default()
        };
        let auto = w::Policy {
            mode: w::ApprovalMode::Auto.into(),
            ..Default::default()
        };
        assert_eq!(evaluate(&write, &w::Policy::default(), &[]), Gate::Ask);
        assert_eq!(evaluate(&write, &auto, &[]), Gate::Assess);
        assert_eq!(
            evaluate(&write, &auto, &[rule(w::RuleEffect::Allow)]),
            Gate::Allow
        );
        assert_eq!(
            evaluate(&write, &auto, &[rule(w::RuleEffect::Ask)]),
            Gate::Ask
        );
        // An unknown effect is read as the safest one.
        let unknown = w::Rule {
            effect: 99.into(),
            ..rule(w::RuleEffect::Allow)
        };
        assert_eq!(evaluate(&write, &auto, &[unknown]), Gate::Deny);
        Ok(())
    }

    #[tokio::test]
    async fn a_conversation_answer_needs_one_card_or_a_named_card() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let (first, mut first_answer) = pending("card-a", "ene")?;
                let (second, _second_answer) = pending("card-b", "ene")?;
                let (other, _other_answer) = pending("card-c", "other")?;
                actor.approvals.pending.insert("card-a".into(), first);
                actor.approvals.pending.insert("card-b".into(), second);
                actor.approvals.pending.insert("card-c".into(), other);
                for unanswered in ["いいよ", "承認 card-c", "承認 card-x", "いいよ、ついでに"]
                {
                    assert!(!answer_in_conversation(actor, "ene", unanswered).await?);
                }
                assert!(answer_in_conversation(actor, "ene", "承認 card-a").await?);
                assert!(first_answer.try_recv()?);
                assert!(answer_in_conversation(actor, "ene", "やめて").await?);
                assert!(actor.approvals.pending.keys().eq(["card-c"]));
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
