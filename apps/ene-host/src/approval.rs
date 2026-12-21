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
    DialogueAnswer, Gate, Mode, PermissionIntent, Rule, RuleEffect, RunGrant, Subject,
    always_arguments, assessment, dialogue_answer, offers_run_grant, receiver_covered,
    run_grant_covers,
};
use ene_rpc::{self as w, approval_answer::Choice, event::Payload, model_selection::Role};
use futures_util::future::BoxFuture;
use std::{future::Future, time::Duration};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// How long the policy model may take before a person is asked instead.
const ASSESSMENT_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) struct Pending {
    pub card: w::Approval,
    pub(crate) response: oneshot::Sender<bool>,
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
    action: PermissionIntent,
    companion: String,
    run: String,
    revision: u64,
}

impl Authorization {
    /// Checks, right before execution, that the run is still live and that the
    /// call is the one that was allowed.
    pub(crate) fn verify(
        &self,
        actor: &Actor,
        operation: &Operation,
        action: &PermissionIntent,
    ) -> Result<()> {
        if operation.cancel.is_cancelled()
            || self.companion != operation.companion
            || self.run != operation.run
            || self.action != *action
            || self.revision != actor.approvals.revision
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
        action: PermissionIntent,
    ) -> Result<Authorization> {
        let (decision, assessment, revision) = {
            let operation = operation.clone();
            let action = action.clone();
            self.call(move |actor| {
                Box::pin(async move { decide(actor, &operation, &action).await })
            })
            .await?
        };
        let authorization = Authorization {
            action: action.clone(),
            companion: operation.companion.clone(),
            run: operation.run.clone(),
            revision,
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
}

/// Whether a finished guarded call did what it said it would, as the hooks that
/// watch it are told.
pub(crate) trait Outcome {
    fn failed(&self) -> bool;
}

/// A report: a call that returned is a call that ran.
impl Outcome for String {
    fn failed(&self) -> bool {
        false
    }
}

/// A permission answer: only an allow settled the call.
impl Outcome for bool {
    fn failed(&self) -> bool {
        !self
    }
}

/// A device result: anything short of a completed operation failed.
impl Outcome for w::OperationResult {
    fn failed(&self) -> bool {
        self.outcome != w::Outcome::Completed
    }
}

/// The one path a guarded tool call takes.
///
/// A hook is asked first and may only refuse; the approval decides the rest;
/// one actor turn verifies the approval and commits what the call needs, so
/// nothing the approval was bound to can change in between; the call itself
/// runs off the actor. However it ends, the hooks that watch it are told.
/// `commit` is what must happen on the actor before the call reaches its
/// receiver, and sees the state its own checks just verified.
pub(crate) async fn guarded<P, T, C, F, Fut>(
    host: &Host,
    operation: &Operation,
    intent: PermissionIntent,
    commit: C,
    finish: F,
) -> Result<T>
where
    C: for<'a> FnOnce(&'a mut Actor) -> BoxFuture<'a, Result<P>> + Send + 'static,
    P: Send + 'static,
    F: FnOnce(P) -> Fut + Send,
    Fut: Future<Output = Result<T>> + Send,
    T: Outcome + Send,
{
    let call = async {
        if operation.cancel.is_cancelled() {
            return Err(denied("operation cancelled"));
        }
        crate::plugins::before_tool(host, operation, &intent).await?;
        let authorization = host.authorize(operation, intent.clone()).await?;
        let prepared = {
            let operation = operation.clone();
            let candidate = intent.clone();
            host.call(move |actor| {
                Box::pin(async move {
                    authorization.verify(actor, &operation, &candidate)?;
                    commit(actor).await
                })
            })
            .await?
        };
        finish(prepared).await
    };
    let result = call.await;
    let failed = result.as_ref().map_or(true, Outcome::failed);
    crate::plugins::observe_tool(host, operation, intent.operation(), failed).await;
    result
}

async fn decide(
    actor: &mut Actor,
    operation: &Operation,
    action: &PermissionIntent,
) -> Result<(Gate, Option<Assessment>, u64)> {
    check_operation(actor, &operation.companion, &operation.run, action)?;
    let mut db = actor.db.acquire().await?;
    let (policy, rules) = crate::configuration::policy_rules(&mut db).await?;
    let mut decision = evaluate(action, &policy, &rules);
    if matches!(decision, Gate::Ask | Gate::Assess) && for_run(actor, &rules, operation, action) {
        decision = Gate::Allow;
    }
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
    Ok((decision, assessment, actor.approvals.revision))
}

/// Asks the policy model; anything short of a confident allow asks a person.
async fn assess(
    input: Option<Assessment>,
    operation: &Operation,
    action: &PermissionIntent,
) -> bool {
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
    action: PermissionIntent,
) -> Result<oneshot::Receiver<bool>> {
    if operation.cancel.is_cancelled() {
        return Err(denied("operation cancelled"));
    }
    check_operation(actor, &operation.companion, &operation.run, &action)?;
    let (_, rules) = crate::configuration::policy_rules(&mut *actor.db.acquire().await?).await?;
    let rules = saved_rules(&rules);
    // An ask rule wins over any allow, so "always allow" would not take effect.
    let asked = ene_core::policy::ruled(&action, &rules) == Some(RuleEffect::Ask);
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
        always: (!asked).then(|| always_rule(&action)).transpose()?.into(),
        for_run: !asked && offers_run_grant(&action, &rules, &operation.run),
        title: action.title_text().to_owned(),
        subjects: action.subjects().iter().map(Subject::text).collect(),
        receiver_label: action.receiver_label_text().to_owned(),
        risk: card_risk(&action).into(),
        grant_scope: if in_dialogue_turn(actor, &operation.companion, &operation.run, &action) {
            w::GrantScope::Turn
        } else {
            w::GrantScope::Run
        }
        .into(),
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
    actor
        .approvals
        .pending
        .insert(card.id.clone(), Pending { card, response });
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
    if choice == Choice::AlwaysAllow
        && actor
            .approvals
            .pending
            .get(id)
            .is_some_and(|pending| pending.card.always.as_option().is_none())
    {
        return Err(invalid("this approval offers no standing rule"));
    }
    if choice == Choice::AllowForRun
        && actor
            .approvals
            .pending
            .get(id)
            .is_some_and(|pending| !pending.card.for_run)
    {
        return Err(invalid("this approval cannot cover the run"));
    }
    let pending = actor
        .approvals
        .pending
        .remove(id)
        .ok_or_else(|| missing("approval no longer pending"))?;
    let allow = choice != Choice::Deny;
    let mut tx = actor.db.begin().await?;
    // The rule saved is the one the card showed, unchanged.
    if choice == Choice::AlwaysAllow
        && let Some(mut rule) = pending.card.always.clone().into_option()
        && store::get::<w::Rule>(&mut tx, "rule", &rule.id)
            .await?
            .is_none()
    {
        store::put_setting(&mut tx, &mut rule).await?;
    }
    let decision = if allow { "allowed" } else { "denied" };
    store::audit(&mut tx, &pending.card.operation, decision, source).await?;
    tx.commit().await?;
    if choice == Choice::AllowForRun {
        let card = &pending.card;
        actor.approvals.for_run.push(RunGrant {
            companion: card.companion_id.clone(),
            run: card.run_id.clone(),
            receiver: card.receiver.clone(),
            operation: card.operation.clone(),
            device: card.device_id.clone(),
            revision: actor.approvals.revision,
        });
    }
    let _closed = pending.response.send(allow);
    actor.announce_snapshot().await
}

/// Whether "allow for this run" covers `action`. An ask rule still asks, and a
/// call whose whole allowance is its own command is never covered: the run's
/// grant repeats one call, not the run.
fn for_run(
    actor: &Actor,
    rules: &[w::Rule],
    operation: &Operation,
    action: &PermissionIntent,
) -> bool {
    let grant = RunGrant::of(
        operation.companion.clone(),
        operation.run.clone(),
        actor.approvals.revision,
        action,
    );
    run_grant_covers(
        &actor.approvals.for_run,
        &grant,
        action,
        &saved_rules(rules),
    )
}

/// The risk the card shows, from what the tool declared: a call that runs a
/// command is a command whatever else it touches, then a read-only call, then
/// any other change.
fn card_risk(action: &PermissionIntent) -> w::ApprovalRisk {
    if action
        .subjects()
        .iter()
        .any(|subject| matches!(subject, Subject::Command(_)))
    {
        w::ApprovalRisk::Command
    } else if action.is_read_only() {
        w::ApprovalRisk::ReadOnly
    } else {
        w::ApprovalRisk::Change
    }
}

/// Whether the call belongs to a dialogue turn rather than a work run: a
/// dialogue capability of the call's device, made in the companion's live
/// conversation turn. A turn's run grant lasts only for the turn, so the card
/// says so.
fn in_dialogue_turn(actor: &Actor, companion: &str, run: &str, action: &PermissionIntent) -> bool {
    action.device().is_some_and(|(device, _)| {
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
        .is_some_and(|turn| turn.id == run && !turn.cancel.is_cancelled())
}

/// Whether the run (or the device activation) the call belongs to is still live.
fn check_operation(
    actor: &Actor,
    companion: &str,
    run: &str,
    action: &PermissionIntent,
) -> Result<()> {
    let dialogue = in_dialogue_turn(actor, companion, run, action);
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

pub(crate) fn evaluate(action: &PermissionIntent, policy: &w::Policy, rules: &[w::Rule]) -> Gate {
    let mode = match policy.mode.as_known() {
        Some(w::ApprovalMode::Auto) => Mode::Auto,
        Some(w::ApprovalMode::Full) => Mode::Full,
        _ => Mode::Standard,
    };
    ene_core::policy::evaluate(action, &saved_rules(rules), mode)
}

/// Reads saved rules for the policy. An unknown effect is read as the safest
/// one, and an allow whose arguments do not parse is dropped rather than read
/// as allowing any arguments.
fn saved_rules(rules: &[w::Rule]) -> Vec<Rule> {
    rules
        .iter()
        .filter_map(|rule| {
            let effect = match rule.effect.as_known() {
                Some(w::RuleEffect::Allow) => RuleEffect::Allow,
                Some(w::RuleEffect::Ask) => RuleEffect::Ask,
                _ => RuleEffect::Deny,
            };
            Rule::saved(
                rule.receiver.clone(),
                rule.operation.clone(),
                rule.pattern.clone(),
                &rule.arguments_json,
                effect,
            )
        })
        .collect()
}

/// The rule "always allow" saves for `action`: the same receiver and
/// operation, and for a command the same arguments too.
pub(crate) fn always_rule(action: &PermissionIntent) -> Result<w::Rule> {
    let mut rule = w::Rule {
        receiver: action.receiver().to_owned(),
        operation: action.operation().to_owned(),
        arguments_json: always_arguments(action)
            .map(serde_json::to_string)
            .transpose()?
            .unwrap_or_default(),
        effect: w::RuleEffect::Allow.into(),
        ..Default::default()
    };
    rule.id = crate::configuration::rule_id(&rule)?;
    Ok(rule)
}

/// Withdraws what was allowed for the receivers under `prefix` (`mcp/<id>`
/// covers `mcp/<id>` and `mcp/<id>.<tool server>`): their cards are refused,
/// approvals already given fail their last check, and their allow rules go,
/// or every rule when `all`.
pub(crate) async fn revoke(actor: &mut Actor, prefixes: &[String], all: bool) -> Result<()> {
    let covered = |receiver: &str| {
        prefixes
            .iter()
            .any(|prefix| receiver_covered(prefix, receiver))
    };
    withdraw(
        actor,
        |card| covered(&card.receiver),
        |rule| covered(&rule.receiver) && (all || rule.effect == w::RuleEffect::Allow),
        true,
    )
    .await
}

/// Withdraws what was allowed on `device` for the capabilities it no longer
/// declares as it did: the calls they name are a different receiver now, so
/// their cards are refused, their standing allows go, and an approval given
/// before this fails its last check.
pub(crate) async fn revoke_capabilities(
    actor: &mut Actor,
    device: &str,
    operations: &[String],
) -> Result<()> {
    let receiver = format!("device/{device}");
    let named = |operation: &str| operations.iter().any(|name| name == operation);
    withdraw(
        actor,
        |card| card.device_id == device && named(&card.operation),
        // Only an allow goes: an ask or a deny still holds the new receiver.
        |rule| {
            rule.receiver == receiver
                && named(&rule.operation)
                && rule.effect == w::RuleEffect::Allow
        },
        false,
    )
    .await
}

/// Withdraws every card `refuse` names and every saved rule `delete` names, in
/// one transaction, after bumping the revision so an approval given before this
/// fails its last check. `announce` publishes the new snapshot.
async fn withdraw(
    actor: &mut Actor,
    refuse: impl Fn(&w::Approval) -> bool,
    delete: impl Fn(&w::Rule) -> bool,
    announce: bool,
) -> Result<()> {
    actor.approvals.revision += 1;
    let refused: Vec<String> = actor
        .approvals
        .pending
        .values()
        .filter(|pending| refuse(&pending.card))
        .map(|pending| pending.card.id.clone())
        .collect();
    for id in refused {
        if let Some(pending) = actor.approvals.pending.remove(&id) {
            let _closed = pending.response.send(false);
        }
    }
    let mut tx = actor.db.begin().await?;
    for rule in store::list::<w::Rule>(&mut tx, "rule").await? {
        if delete(&rule) {
            store::delete(&mut tx, "rule", &rule.id).await?;
        }
    }
    tx.commit().await?;
    if announce {
        actor.announce_snapshot().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::conflict;
    use ene_core::policy::{Risk, Subject};
    use serde_json::{Map, json};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    fn action(operation: &str) -> Result<PermissionIntent> {
        let Some(arguments) = json!({"path": "notes.md"}).as_object().cloned() else {
            anyhow::bail!("object");
        };
        PermissionIntent::new("workspace/local", operation, arguments)
    }

    fn pending(id: &str, companion: &str) -> Result<(Pending, oneshot::Receiver<bool>)> {
        let (response, answered) = oneshot::channel();
        let card = w::Approval {
            id: id.into(),
            companion_id: companion.into(),
            operation: "work.write".into(),
            ..Default::default()
        };
        Ok((Pending { card, response }, answered))
    }

    /// The mode and the gate are pure rules of ene-core; what the host adds is
    /// the reading of saved rules, where an unknown effect is the safest one.
    #[test]
    fn an_unknown_effect_is_read_as_the_safest_one() -> Result<()> {
        let write = action("work.write")?;
        let auto = w::Policy {
            mode: w::ApprovalMode::Auto.into(),
            ..Default::default()
        };
        let allow = w::Rule {
            operation: "work.*".into(),
            effect: w::RuleEffect::Allow.into(),
            ..Default::default()
        };
        assert_eq!(
            evaluate(&write, &auto, std::slice::from_ref(&allow)),
            Gate::Allow
        );
        let ask = w::Rule {
            effect: w::RuleEffect::Ask.into(),
            ..allow.clone()
        };
        assert_eq!(evaluate(&write, &auto, &[ask]), Gate::Ask);
        let unknown = w::Rule {
            effect: 99.into(),
            ..allow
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

    fn card(
        id: &str,
        receiver: &str,
        always: Option<w::Rule>,
    ) -> (Pending, oneshot::Receiver<bool>) {
        let (response, answered) = oneshot::channel();
        let card = w::Approval {
            id: id.into(),
            companion_id: "ene".into(),
            receiver: receiver.into(),
            operation: "shell.run".into(),
            always: always.into(),
            ..Default::default()
        };
        (Pending { card, response }, answered)
    }

    #[tokio::test]
    async fn allowing_for_the_run_covers_only_that_run_and_operation() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let operation = |run: &str| Operation {
                    companion: "ene".into(),
                    run: run.into(),
                    brief: String::new(),
                    cancel: CancellationToken::new(),
                };
                let click = |name: &str| PermissionIntent::new("mcp/server-a", name, Map::new());
                let (mut pending, answered) = card("card", "mcp/server-a", None);
                pending.card.operation = "click".into();
                pending.card.run_id = "run".into();
                actor.approvals.pending.insert("card".into(), pending);
                assert!(
                    resolve(actor, "card", Choice::AllowForRun, "card")
                        .await
                        .is_err(),
                    "a card that does not offer it refuses it"
                );
                actor
                    .approvals
                    .pending
                    .get_mut("card")
                    .ok_or_else(|| anyhow::anyhow!("still pending"))?
                    .card
                    .for_run = true;
                resolve(actor, "card", Choice::AllowForRun, "card").await?;
                assert!(answered.await?);

                assert!(for_run(actor, &[], &operation("run"), &click("click")?));
                assert!(!for_run(actor, &[], &operation("other"), &click("click")?));
                assert!(!for_run(actor, &[], &operation("run"), &click("type")?));
                let ask = w::Rule {
                    operation: "click".into(),
                    effect: w::RuleEffect::Ask.into(),
                    ..Default::default()
                };
                assert!(!for_run(actor, &[ask], &operation("run"), &click("click")?));
                actor.approvals.revision += 1;
                assert!(
                    !for_run(actor, &[], &operation("run"), &click("click")?),
                    "a changed receiver ends it"
                );
                actor.approvals.revoke("ene", "run");
                assert!(
                    actor.approvals.for_run.is_empty(),
                    "the run's end clears it"
                );
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_run_grant_never_covers_a_call_that_carries_a_command() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let operation = || Operation {
                    companion: "ene".into(),
                    run: "run".into(),
                    brief: String::new(),
                    cancel: CancellationToken::new(),
                };
                let script = |script: &str| -> Result<PermissionIntent> {
                    let Some(arguments) = json!({"script": script}).as_object().cloned() else {
                        anyhow::bail!("object");
                    };
                    Ok(
                        PermissionIntent::new("mcp/server-a", "shell.run", arguments)?
                            .subject(Subject::Command(vec![script.to_owned()])),
                    )
                };
                // The card for a call with no command offers "allow for this run".
                let (mut pending, answered) = card("card", "mcp/server-a", None);
                pending.card.operation = "shell.run".into();
                pending.card.run_id = "run".into();
                pending.card.arguments_json = "{}".into();
                actor.approvals.pending.insert("card".into(), pending);
                actor
                    .approvals
                    .pending
                    .get_mut("card")
                    .ok_or_else(|| anyhow::anyhow!("still pending"))?
                    .card
                    .for_run = true;
                resolve(actor, "card", Choice::AllowForRun, "card").await?;
                assert!(answered.await?);
                // The same operation with an empty call stays allowed…
                let empty = PermissionIntent::new("mcp/server-a", "shell.run", Map::new())?;
                assert!(for_run(actor, &[], &operation(), &empty));
                // …but a call that declares a command does not: the run's grant
                // repeats one call, not the run.
                assert!(
                    !for_run(actor, &[], &operation(), &script("rm -rf /")?),
                    "a run's grant repeats one call, not the run"
                );
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn the_rule_saved_is_the_one_the_card_showed() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let run = |command: &str| -> Result<PermissionIntent> {
                    let Some(arguments) = json!({"command": command, "note": "x"})
                        .as_object()
                        .cloned()
                    else {
                        anyhow::bail!("object");
                    };
                    Ok(
                        PermissionIntent::new("mcp/server-a", "shell.run", arguments)?
                            .subject(Subject::Command(vec![command.to_owned()])),
                    )
                };
                let shown = always_rule(&run("ls")?)?;
                let (pending, answered) = card("card", "mcp/server-a", Some(shown.clone()));
                actor.approvals.pending.insert("card".into(), pending);
                resolve(actor, "card", Choice::AlwaysAllow, "card").await?;
                assert!(answered.await?);
                let (policy, saved) =
                    crate::configuration::policy_rules(&mut *actor.db.acquire().await?).await?;
                let [rule] = saved.as_slice() else {
                    anyhow::bail!("one rule expected, found {saved:?}");
                };
                assert_eq!(
                    w::Rule {
                        revision: 0,
                        ..rule.clone()
                    },
                    shown
                );
                assert_eq!(evaluate(&run("ls")?, &policy, &saved), Gate::Allow);
                assert_eq!(evaluate(&run("rm -rf /")?, &policy, &saved), Gate::Ask);
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    #[tokio::test]
    async fn moving_a_connection_withdraws_its_allows_and_waiting_cards() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        host.call(|actor| {
            Box::pin(async move {
                let connection = actor
                    .put_connection(w::Connection {
                        name: "files".into(),
                        kind: w::ProviderKind::McpHttp.into(),
                        endpoint: "https://files.example/mcp".into(),
                        enabled: true,
                        trust_read_only: true,
                        ..Default::default()
                    })
                    .await?;
                let receiver = format!("mcp/{}", connection.id);
                actor
                    .put_rule(w::Rule {
                        receiver: receiver.clone(),
                        operation: "read".into(),
                        effect: w::RuleEffect::Allow.into(),
                        ..Default::default()
                    })
                    .await?;
                let (waiting, answered) = card("card", &receiver, None);
                actor.approvals.pending.insert("card".into(), waiting);

                let renamed = actor
                    .put_connection(w::Connection {
                        name: "my files".into(),
                        ..connection
                    })
                    .await?;
                assert_eq!(
                    actor.settings().await?.rules.len(),
                    1,
                    "a new name keeps them"
                );
                assert!(actor.approvals.pending.contains_key("card"));

                let moved = actor
                    .put_connection(w::Connection {
                        endpoint: "https://elsewhere.example/mcp".into(),
                        ..renamed
                    })
                    .await?;
                assert_eq!(actor.settings().await?.rules.len(), 0);
                assert!(!answered.await?, "the waiting card is refused");
                assert!(!moved.trust_read_only, "trust does not follow a new server");
                Ok(())
            })
        })
        .await?;
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    /// Records how far one guarded call got: its commit, and then its finish.
    #[derive(Clone, Default)]
    struct Called {
        committed: Arc<AtomicBool>,
        ran: Arc<AtomicBool>,
    }

    impl Called {
        fn commit_ran(&self) -> bool {
            self.committed.load(Ordering::SeqCst)
        }

        fn finish_ran(&self) -> bool {
            self.ran.load(Ordering::SeqCst)
        }
    }

    async fn boot() -> Result<(tempfile::TempDir, Host, tokio::task::JoinHandle<()>)> {
        let state = tempfile::tempdir()?;
        let (host, running) = Actor::start(state.path().to_owned()).await?;
        Ok((state, host, running))
    }

    async fn stop(host: &Host, running: tokio::task::JoinHandle<()>) -> Result<()> {
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }

    /// A call that changes something, so the mode has to decide it.
    fn write(operation: &str) -> Result<PermissionIntent> {
        PermissionIntent::new("workspace/local", operation, Map::new())
            .map(|intent| intent.risk(Risk::Write))
    }

    fn operation(host: &Host) -> Operation {
        Operation {
            companion: "ene".into(),
            run: String::new(),
            brief: String::new(),
            cancel: host.shutdown.child_token(),
        }
    }

    /// Runs one guarded call, recording in `called` that its commit ran and then
    /// that the call itself ran.
    async fn run(host: &Host, intent: PermissionIntent, called: &Called) -> Result<String> {
        let (commit, ran) = (called.committed.clone(), called.ran.clone());
        guarded(
            host,
            &operation(host),
            intent,
            move |_actor| {
                Box::pin(async move {
                    commit.store(true, Ordering::SeqCst);
                    Ok(())
                })
            },
            move |()| async move {
                ran.store(true, Ordering::SeqCst);
                Ok("done".to_owned())
            },
        )
        .await
    }

    async fn save(host: &Host, effect: w::RuleEffect, operation: &str) -> Result<()> {
        let operation = operation.to_owned();
        host.call(move |actor| {
            Box::pin(async move {
                let rules = actor.settings().await?.rules;
                let saved = rules.iter().find(|rule| rule.operation == operation);
                actor
                    .put_rule(w::Rule {
                        operation: operation.clone(),
                        effect: effect.into(),
                        revision: saved.map_or(0, |rule| rule.revision),
                        ..Default::default()
                    })
                    .await
                    .map(|_| ())
            })
        })
        .await
    }

    /// What the guard plugin left behind: the record of its `before_tool` run
    /// and of the `after_tool` events it was given.
    struct Guard {
        before: std::path::PathBuf,
        after: std::path::PathBuf,
    }

    impl Guard {
        fn ran_before(&self) -> bool {
            self.before.is_file()
        }

        /// What the hooks were told about the call, as they were told it.
        fn observed(&self) -> Result<String> {
            Ok(std::fs::read_to_string(&self.after)?)
        }
    }

    /// Installs and enables a plugin whose `before_tool` hook answers `before`
    /// and whose `after_tool` hook keeps the event it is given in its own
    /// folder.
    async fn hook(host: &Host, before: &str) -> Result<Guard> {
        let state = host
            .call(|actor| Box::pin(async { Ok(actor.state.clone()) }))
            .await?;
        let dir = state.join("plugins").join("guard");
        std::fs::create_dir_all(&dir)?;
        // The answer travels in a file rather than on a command line, so no
        // shell has to quote it; `type` and `cat` both read it as it is.
        std::fs::write(dir.join("answer.json"), before)?;
        let manifest = json!({
            "id": "guard",
            "name": "Guard",
            "hooks": {
                // The first command only records that its hook ran; the second
                // answers, and a hook that fails or answers nothing is ignored.
                "before_tool": [
                    {
                        "windows": ["cmd", "/c", "echo ran > before.txt"],
                        "linux": ["sh", "-c", "echo ran > before.txt"],
                        "macos": ["sh", "-c", "echo ran > before.txt"],
                    },
                    {
                        "windows": ["cmd", "/c", "type answer.json"],
                        "linux": ["sh", "-c", "cat answer.json"],
                        "macos": ["sh", "-c", "cat answer.json"],
                    },
                ],
                // A filter keeps the event the host handed the hook.
                "after_tool": [{
                    "windows": ["cmd", "/c", "findstr is_error > after.txt"],
                    "linux": ["sh", "-c", "cat > after.txt"],
                    "macos": ["sh", "-c", "cat > after.txt"],
                }],
            },
        });
        std::fs::write(dir.join("plugin.json"), manifest.to_string())?;
        host.call(|actor| {
            Box::pin(async move {
                crate::plugins::switch(actor, "guard".into(), true)
                    .await
                    .map(|_| ())
            })
        })
        .await?;
        Ok(Guard {
            before: dir.join("before.txt"),
            after: dir.join("after.txt"),
        })
    }

    async fn events(host: &Host) -> Result<tokio::sync::broadcast::Receiver<w::Event>> {
        host.call(|actor| Box::pin(async { Ok(actor.events.subscribe()) }))
            .await
    }

    async fn next_card(
        events: &mut tokio::sync::broadcast::Receiver<w::Event>,
    ) -> Result<w::Approval> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = events.recv().await?;
                if let Some(Payload::Approval(card)) = event.payload {
                    return Ok::<_, anyhow::Error>(*card);
                }
            }
        })
        .await?
    }

    async fn answer_card(host: &Host, id: &str, choice: Choice) -> Result<()> {
        let request = w::ApprovalAnswer {
            id: id.into(),
            choice: choice.into(),
            ..Default::default()
        };
        host.call(move |actor| Box::pin(answer(actor, request)))
            .await
            .map(|_| ())
    }

    /// A hook can only refuse: it may say no to a call a saved rule allows.
    #[tokio::test]
    async fn a_hook_that_denies_refuses_a_call_its_rule_allows() -> Result<()> {
        let (_state, host, running) = boot().await?;
        let guard = hook(&host, r#"{"deny":"not this one"}"#).await?;
        save(&host, w::RuleEffect::Allow, "work.write").await?;
        let called = Called::default();
        let result = run(&host, write("work.write")?, &called).await;
        assert!(result.is_err(), "the hook refused a call the rule allows");
        assert!(guard.ran_before(), "the hook was asked first");
        assert!(!called.commit_ran(), "the commit never ran");
        assert!(!called.finish_ran(), "the call never ran");
        let pending = host
            .call(|actor| Box::pin(async { Ok(actor.approvals.pending.len()) }))
            .await?;
        assert_eq!(pending, 0, "no card was raised for a refused call");
        assert!(
            guard.observed()?.contains("\"is_error\":true"),
            "the hooks were told the call did not run"
        );
        stop(&host, running).await
    }

    /// A hook cannot loosen a rule or skip a card: only a deny has an effect.
    #[tokio::test]
    async fn a_hook_that_allows_loosens_nothing() -> Result<()> {
        let (_state, host, running) = boot().await?;
        let guard = hook(&host, r#"{"allow":true}"#).await?;
        save(&host, w::RuleEffect::Deny, "work.write").await?;
        let called = Called::default();
        assert!(
            run(&host, write("work.write")?, &called).await.is_err(),
            "a deny rule still refuses a call a hook allows"
        );
        assert!(guard.ran_before(), "the hook answered, and was ignored");
        assert!(!called.commit_ran(), "the commit never ran");
        assert!(!called.finish_ran(), "the call never ran");

        // In the standard mode a write still raises the card a person answers.
        let mut events = events(&host).await?;
        let edit = write("work.edit")?;
        let waiting = tokio::spawn({
            let host = host.clone();
            async move {
                let called = Called::default();
                let result = run(&host, edit, &called).await;
                (result, called)
            }
        });
        let card = next_card(&mut events).await?;
        assert_eq!(card.operation, "work.edit", "a hook cannot skip the card");
        answer_card(&host, &card.id, Choice::Deny).await?;
        let (result, called) = waiting.await?;
        assert!(result.is_err());
        assert!(!called.commit_ran(), "the commit never ran");
        assert!(!called.finish_ran(), "the call never ran");
        stop(&host, running).await
    }

    /// The hook is asked before the rules, so a call it refuses never makes a
    /// person wait on a card.
    #[tokio::test]
    async fn a_hook_that_denies_refuses_before_a_card_is_raised() -> Result<()> {
        let (_state, host, running) = boot().await?;
        let guard = hook(&host, r#"{"deny":"stop"}"#).await?;
        let mut events = events(&host).await?;
        let called = Called::default();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run(&host, write("work.write")?, &called),
        )
        .await?;
        assert!(result.is_err(), "the hook refused without asking");
        assert!(guard.ran_before(), "the hook refused before the rules");
        assert!(!called.commit_ran(), "the commit never ran");
        assert!(!called.finish_ran(), "the call never ran");
        assert!(
            std::iter::from_fn(|| events.try_recv().ok())
                .all(|event| !matches!(event.payload, Some(Payload::Approval(_)))),
            "no card was raised"
        );
        let pending = host
            .call(|actor| Box::pin(async { Ok(actor.approvals.pending.len()) }))
            .await?;
        assert_eq!(pending, 0);
        stop(&host, running).await
    }

    /// Answering a card and moving the receiver in one turn leaves nothing
    /// approved: the approval was given before the change the revision counts.
    #[tokio::test]
    async fn an_approval_and_a_change_in_the_same_turn_never_commit() -> Result<()> {
        let (_state, host, running) = boot().await?;
        let mut events = events(&host).await?;
        let intent = write("work.write")?;
        let waiting = tokio::spawn({
            let host = host.clone();
            async move {
                let called = Called::default();
                let result = run(&host, intent, &called).await;
                (result, called)
            }
        });
        let card = next_card(&mut events).await?;
        host.call(move |actor| {
            Box::pin(async move {
                let request = w::ApprovalAnswer {
                    id: card.id,
                    choice: Choice::Allow.into(),
                    ..Default::default()
                };
                answer(actor, request).await?;
                // What a receiver changing would do in the same turn.
                actor.approvals.revision += 1;
                Ok(())
            })
        })
        .await?;
        let (result, called) = waiting.await?;
        assert!(
            result.is_err(),
            "an approval given before a change does not cover the call"
        );
        assert!(!called.commit_ran(), "the commit never ran");
        assert!(!called.finish_ran(), "the call never ran");
        stop(&host, running).await
    }

    /// The commit runs in the turn that verified the approval, sees what the
    /// verification saw, and its own refusal fails the whole call.
    #[tokio::test]
    async fn a_commit_that_finds_the_receiver_changed_fails_the_call() -> Result<()> {
        let (_state, host, running) = boot().await?;
        save(&host, w::RuleEffect::Allow, "work.write").await?;
        let revision = host
            .call(|actor| Box::pin(async { Ok(actor.approvals.revision) }))
            .await?;
        let ran = Arc::new(AtomicBool::new(false));
        let finish = ran.clone();
        let result = guarded(
            &host,
            &operation(&host),
            write("work.write")?,
            move |actor| {
                Box::pin(async move {
                    assert_eq!(
                        actor.approvals.revision, revision,
                        "the commit sees the state the verification saw"
                    );
                    Err::<(), _>(conflict("tool receiver changed"))
                })
            },
            move |()| async move {
                finish.store(true, Ordering::SeqCst);
                Ok("done".to_owned())
            },
        )
        .await;
        let error = result.expect_err("the commit refused the call");
        assert_eq!(
            error
                .downcast_ref::<crate::error::ApiError>()
                .map(|error| error.0),
            Some(connectrpc::ErrorCode::Aborted),
            "the commit's own refusal reaches the caller"
        );
        assert!(!ran.load(Ordering::SeqCst), "the call never ran");
        stop(&host, running).await
    }

    /// A device result counts as a failure unless the device completed it, and
    /// the hooks are told so.
    #[tokio::test]
    async fn a_failed_device_result_reaches_the_hooks_as_a_failure() -> Result<()> {
        let (_state, host, running) = boot().await?;
        let guard = hook(&host, "{}").await?;
        save(&host, w::RuleEffect::Allow, "body.motion").await?;
        let intent = PermissionIntent::new("device/laptop", "body.motion", Map::new())?;
        let result = guarded(
            &host,
            &operation(&host),
            intent,
            move |_actor| Box::pin(async { Ok::<(), anyhow::Error>(()) }),
            move |()| async move {
                Ok(w::OperationResult {
                    outcome: w::Outcome::Failed.into(),
                    ..Default::default()
                })
            },
        )
        .await?;
        assert!(result.failed(), "a failed operation is a failed call");
        assert!(
            guard.observed()?.contains("\"is_error\":true"),
            "the hooks were told the device did not complete the call"
        );
        stop(&host, running).await
    }

    /// What each outcome a guarded call can answer says about the hooks.
    #[test]
    fn only_a_completed_device_result_is_a_success() {
        let of = |outcome: w::Outcome| w::OperationResult {
            outcome: outcome.into(),
            ..Default::default()
        };
        assert!(!of(w::Outcome::Completed).failed());
        assert!(of(w::Outcome::Failed).failed());
        assert!(of(w::Outcome::Unknown).failed());
        assert!(!String::new().failed());
        assert!(!true.failed(), "an allow settled the call");
        assert!(false.failed(), "a refusal did not");
    }

    /// The card shows what the tool declared: its title, the receiver as a
    /// person knows it, one line per subject, and the risk of the call.
    #[tokio::test]
    async fn the_card_carries_what_the_tool_declared() -> Result<()> {
        let (_state, host, running) = boot().await?;
        let mut events = events(&host).await?;
        host.call(|actor| {
            Box::pin(async move {
                let operation = Operation {
                    companion: "ene".into(),
                    run: String::new(),
                    brief: String::new(),
                    cancel: actor.host.shutdown.child_token(),
                };
                let command = PermissionIntent::new("workspace/local", "work.shell", Map::new())?
                    .subject(Subject::Command(vec!["cargo".into(), "test".into()]))
                    .title("コマンドを実行")
                    .receiver_label("ホストの作業フォルダー");
                ask(actor, &operation, command).await?;
                let read = PermissionIntent::new("workspace/local", "work.read", Map::new())?
                    .subject(Subject::Path("notes.md".into()))
                    .risk(Risk::ReadOnly)
                    .title("ファイルを読む")
                    .receiver_label("ホストの作業フォルダー");
                ask(actor, &operation, read).await?;
                let write = PermissionIntent::new("workspace/local", "work.write", Map::new())?
                    .subject(Subject::Path("notes.md".into()))
                    .title("ファイルを書く")
                    .receiver_label("ホストの作業フォルダー");
                ask(actor, &operation, write).await?;
                Ok(())
            })
        })
        .await?;

        let command = next_card(&mut events).await?;
        assert_eq!(command.risk.as_known(), Some(w::ApprovalRisk::Command));
        assert_eq!(command.subjects, ["cargo test"]);
        assert_eq!(command.title, "コマンドを実行");
        assert_eq!(command.receiver_label, "ホストの作業フォルダー");

        let read = next_card(&mut events).await?;
        assert_eq!(read.risk.as_known(), Some(w::ApprovalRisk::ReadOnly));
        assert_eq!(read.subjects, ["notes.md"]);
        assert_eq!(read.title, "ファイルを読む");

        let write = next_card(&mut events).await?;
        assert_eq!(write.risk.as_known(), Some(w::ApprovalRisk::Change));
        assert_eq!(write.title, "ファイルを書く");
        assert_eq!(
            write.grant_scope.as_known(),
            Some(w::GrantScope::Run),
            "no dialogue turn is under way"
        );
        stop(&host, running).await
    }

    /// A card raised in a dialogue turn scopes its run grant to the turn; the
    /// device's own words title the call.
    #[tokio::test]
    async fn a_dialogue_turn_card_scopes_its_grant_to_the_turn() -> Result<()> {
        let (_state, host, running) = boot().await?;
        let mut events = events(&host).await?;
        host.call(|actor| {
            Box::pin(async move {
                crate::device::connect(
                    actor,
                    "laptop",
                    vec![w::Capability {
                        name: "body.motion".into(),
                        schema_json: r#"{"type":"object"}"#.into(),
                        description: "からだを動かす".into(),
                        dialogue: true,
                        ..Default::default()
                    }],
                )
                .await?;
                crate::device::activate(
                    actor,
                    w::ActivationRequest {
                        companion_id: "ene".into(),
                        device_id: "laptop".into(),
                        ..Default::default()
                    },
                )
                .await?;
                let cancel = actor.host.shutdown.child_token();
                actor.conversations.turns.insert(
                    "ene".into(),
                    crate::actor::Turn {
                        id: "turn-1".into(),
                        cancel: cancel.clone(),
                        partial_text: String::new(),
                    },
                );
                let action =
                    crate::device::prepare_device(actor, "ene", "body.motion", Map::new())?;
                let operation = Operation {
                    companion: "ene".into(),
                    run: "turn-1".into(),
                    brief: String::new(),
                    cancel,
                };
                ask(actor, &operation, action).await?;
                Ok(())
            })
        })
        .await?;
        let card = next_card(&mut events).await?;
        assert_eq!(card.grant_scope.as_known(), Some(w::GrantScope::Turn));
        assert_eq!(card.title, "からだを動かす");
        assert_eq!(card.risk.as_known(), Some(w::ApprovalRisk::Change));
        stop(&host, running).await
    }

    /// A card raised in a work run scopes its run grant to the run.
    #[tokio::test]
    async fn a_work_run_card_scopes_its_grant_to_the_run() -> Result<()> {
        let (_state, host, running) = boot().await?;
        let mut events = events(&host).await?;
        host.call(|actor| {
            Box::pin(async move {
                // One active work run, started in this same turn so nothing
                // can end it before the card is raised.
                let receipt = actor
                    .submit_work(
                        w::WorkInput {
                            companion_id: "ene".into(),
                            instruction: "write a note".into(),
                            ..Default::default()
                        },
                        None,
                    )
                    .await?;
                let operation = Operation {
                    companion: "ene".into(),
                    run: receipt.id,
                    brief: "write a note".into(),
                    cancel: actor.host.shutdown.child_token(),
                };
                let action = PermissionIntent::new("workspace/local", "work.write", Map::new())?;
                ask(actor, &operation, action).await?;
                Ok(())
            })
        })
        .await?;
        let card = next_card(&mut events).await?;
        assert_eq!(
            card.grant_scope.as_known(),
            Some(w::GrantScope::Run),
            "a work run is not a dialogue turn"
        );
        stop(&host, running).await
    }
}
