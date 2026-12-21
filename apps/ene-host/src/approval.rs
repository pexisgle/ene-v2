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
    Action, DialogueAnswer, Gate, Mode, Rule, RuleEffect, always_arguments, assessment,
    dialogue_answer, gate, ruled,
};
use ene_rpc::{self as w, approval_answer::Choice, event::Payload, model_selection::Role};
use serde_json::{Map, Value};
use std::time::Duration;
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
    action: Action,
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
        action: &Action,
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
        action: Action,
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
    let (_, rules) = crate::configuration::policy_rules(&mut *actor.db.acquire().await?).await?;
    // An ask rule wins over any allow, so "always allow" would not take effect.
    let asked = with_rules(&rules, |rules| ruled(&action, rules)) == Some(RuleEffect::Ask);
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
        for_run: !asked && !operation.run.is_empty() && always_arguments(&action).is_none(),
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
        actor.approvals.for_run.push(crate::state::RunGrant {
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
/// call whose whole allowance is its own arguments, as a command or a script
/// is, is never covered: the run's grant repeats one call, not the run.
fn for_run(actor: &Actor, rules: &[w::Rule], operation: &Operation, action: &Action) -> bool {
    always_arguments(action).is_none()
        && with_rules(rules, |rules| ruled(action, rules)) != Some(RuleEffect::Ask)
        && actor
            .approvals
            .for_run
            .contains(&run_grant(actor, operation, action))
}

/// The run grant that would cover `action` now.
fn run_grant(actor: &Actor, operation: &Operation, action: &Action) -> crate::state::RunGrant {
    crate::state::RunGrant {
        companion: operation.companion.clone(),
        run: operation.run.clone(),
        receiver: action.receiver().to_owned(),
        operation: action.operation().to_owned(),
        device: action
            .device()
            .map_or_else(String::new, |(device, _)| device.clone()),
        revision: actor.approvals.revision,
    }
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
    let mode = match policy.mode.as_known() {
        Some(w::ApprovalMode::Auto) => Mode::Auto,
        Some(w::ApprovalMode::Full) => Mode::Full,
        _ => Mode::Standard,
    };
    with_rules(rules, |rules| gate(action, rules, mode))
}

/// Reads saved rules for the policy. An allow whose arguments do not parse is
/// dropped rather than read as allowing any arguments.
fn with_rules<T>(rules: &[w::Rule], read: impl FnOnce(&[Rule<'_>]) -> T) -> T {
    let arguments: Vec<Option<Map<String, Value>>> = rules
        .iter()
        .map(|rule| serde_json::from_str(&rule.arguments_json).ok())
        .collect();
    let rules: Vec<_> = rules
        .iter()
        .zip(&arguments)
        .filter_map(|(rule, arguments)| {
            let effect = match rule.effect.as_known() {
                Some(w::RuleEffect::Allow) => RuleEffect::Allow,
                Some(w::RuleEffect::Ask) => RuleEffect::Ask,
                _ => RuleEffect::Deny,
            };
            let unreadable = !rule.arguments_json.is_empty() && arguments.is_none();
            (!unreadable || effect != RuleEffect::Allow).then_some(Rule {
                receiver: &rule.receiver,
                operation: &rule.operation,
                pattern: &rule.pattern,
                arguments: arguments.as_ref(),
                effect,
            })
        })
        .collect();
    read(&rules)
}

/// The rule "always allow" saves for `action`: the same receiver and
/// operation, and for a command the same arguments too.
pub(crate) fn always_rule(action: &Action) -> Result<w::Rule> {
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
        prefixes.iter().any(|prefix| {
            receiver == prefix
                || receiver
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    };
    actor.approvals.revision += 1;
    let refused: Vec<String> = actor
        .approvals
        .pending
        .values()
        .filter(|pending| covered(&pending.card.receiver))
        .map(|pending| pending.card.id.clone())
        .collect();
    for id in refused {
        if let Some(pending) = actor.approvals.pending.remove(&id) {
            let _closed = pending.response.send(false);
        }
    }
    let mut tx = actor.db.begin().await?;
    for rule in store::list::<w::Rule>(&mut tx, "rule").await? {
        if covered(&rule.receiver) && (all || rule.effect == w::RuleEffect::Allow) {
            store::delete(&mut tx, "rule", &rule.id).await?;
        }
    }
    tx.commit().await?;
    actor.announce_snapshot().await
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
    actor.approvals.revision += 1;
    let refused: Vec<String> = actor
        .approvals
        .pending
        .values()
        .filter(|pending| pending.card.device_id == device && named(&pending.card.operation))
        .map(|pending| pending.card.id.clone())
        .collect();
    for id in refused {
        if let Some(pending) = actor.approvals.pending.remove(&id) {
            let _closed = pending.response.send(false);
        }
    }
    let mut tx = actor.db.begin().await?;
    for rule in store::list::<w::Rule>(&mut tx, "rule").await? {
        // Only an allow goes: an ask or a deny still holds the new receiver.
        if rule.receiver == receiver
            && named(&rule.operation)
            && rule.effect == w::RuleEffect::Allow
        {
            store::delete(&mut tx, "rule", &rule.id).await?;
        }
    }
    tx.commit().await?;
    Ok(())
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
        Ok((Pending { card, response }, answered))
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
                let click = |name: &str| Action::new("mcp/server-a", name, Map::new());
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
                let script = |script: &str| {
                    let Some(arguments) = json!({"script": script}).as_object().cloned() else {
                        anyhow::bail!("object");
                    };
                    Action::new("mcp/server-a", "shell.run", arguments)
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
                let empty = Action::new("mcp/server-a", "shell.run", Map::new())?;
                assert!(for_run(actor, &[], &operation(), &empty));
                // …but a call whose whole meaning is its own script does not.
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
                let run = |command: &str| {
                    let Some(arguments) = json!({"command": command, "note": "x"})
                        .as_object()
                        .cloned()
                    else {
                        anyhow::bail!("object");
                    };
                    Action::new("mcp/server-a", "shell.run", arguments)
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
}
