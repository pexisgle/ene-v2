//! Asks before a companion acts: rules and the mode decide, the policy model
//! judges in the auto mode, and a person answers the rest on a card or in
//! conversation. An approval holds the exact call it allows.
use crate::{
    actor::{Actor, Host, id},
    error::{denied, invalid, missing},
    inbox,
    model::Models,
    store,
};
use anyhow::Result;
use ene_core::{
    event::Event,
    policy::{
        DialogueAnswer, Gate, Mode, PermissionIntent, Rule, RuleEffect, RunGrant, Subject,
        assessment, dialogue_answer, receiver_covered, run_grant_applies,
    },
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
    pub(crate) intent: PermissionIntent,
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
    operation: Operation,
    intent: PermissionIntent,
    revision: u64,
}

impl Authorization {
    /// Checks, right before execution, that the run is live and the call allowed.
    pub(crate) fn verify(&self, actor: &Actor) -> Result<()> {
        if self.operation.cancel.is_cancelled() || self.revision != actor.approvals.revision {
            return Err(denied("operation is no longer authorized"));
        }
        check_operation(actor, &self.operation, &self.intent)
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
        intent: PermissionIntent,
    ) -> Result<Authorization> {
        let (seen, seen_action) = (operation.clone(), intent.clone());
        let (decision, assessment, revision) = self
            .call(move |actor| Box::pin(async move { decide(actor, &seen, &seen_action).await }))
            .await?;
        let authorization = Authorization {
            operation: operation.clone(),
            intent,
            revision,
        };
        let ask_person = match decision {
            Gate::Allow => false,
            Gate::Deny => return Err(denied("operation prohibited")),
            Gate::Ask => true,
            Gate::Assess => !assess(assessment, operation, &authorization.intent).await,
        };
        if ask_person {
            let (seen, action) = (operation.clone(), authorization.intent.clone());
            let response = self
                .call(move |actor| Box::pin(async move { ask(actor, &seen, action).await }))
                .await?;
            tokio::select! {
                () = operation.cancel.cancelled() => return Err(denied("operation cancelled")),
                allowed = response => if !allowed.unwrap_or(false) {
                    return Err(denied("operation refused"));
                },
            }
        } else {
            let name = authorization.intent.operation().to_owned();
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

/// Whether a call that returned did what it said, as its hooks are told: only a
/// device can return a call it failed.
pub(crate) trait Outcome {
    fn failed(&self) -> bool {
        false
    }
}

impl Outcome for String {}

impl Outcome for () {}

impl Outcome for w::OperationResult {
    fn failed(&self) -> bool {
        self.outcome != w::Outcome::Completed
    }
}

/// The one path a guarded tool call takes. A hook is asked first and may only
/// refuse, then the approval decides; one actor turn verifies it and commits what
/// the call needs, so nothing it was bound to changes in between; the call runs
/// off the actor, and the hooks are told how it ended.
pub(crate) async fn guarded<P, T, C, F, Fut>(
    host: &Host,
    operation: &Operation,
    intent: PermissionIntent,
    commit: C,
    finish: F,
) -> Result<T>
where
    C: for<'a> FnOnce(&'a mut Actor, &'a PermissionIntent) -> BoxFuture<'a, Result<P>>
        + Send
        + 'static,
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
        let prepared = host
            .call(move |actor| {
                Box::pin(async move {
                    authorization.verify(actor)?;
                    commit(actor, &authorization.intent).await
                })
            })
            .await?;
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
    check_operation(actor, operation, action)?;
    let mut db = actor.db.acquire().await?;
    let (policy, rules) = crate::configuration::policy_rules(&mut db).await?;
    let mut decision = evaluate(action, &policy, &rules);
    if matches!(decision, Gate::Ask | Gate::Assess)
        && granted_for_run(actor, &rules, operation, action)
    {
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
    check_operation(actor, operation, &action)?;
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
        for_run: run_grant_applies(&action, &rules, &operation.run),
        title: action.title_text().to_owned(),
        subjects: action.subjects().iter().map(Subject::text).collect(),
        receiver_label: action.receiver_label_text().to_owned(),
        risk: card_risk(&action).into(),
        grant_scope: if in_dialogue_turn(actor, operation, &action) {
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
    inbox::push(
        &mut *actor.db.acquire().await?,
        &card.companion_id,
        &card.id,
        &Event::ApprovalPending {
            operation: card.operation.clone(),
        },
    )
    .await?;
    actor.emit(Payload::Approval(Box::new(card.clone())));
    let pending = Pending {
        card,
        intent: action,
        response,
    };
    actor
        .approvals
        .pending
        .insert(pending.card.id.clone(), pending);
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

/// Treats a person's direct message as an answer when it is one: a bare "いいよ"
/// answers the companion's only pending card, `承認 <id>` the card it names.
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
    let Some(pending) = actor.approvals.pending.get(id) else {
        return Err(missing("approval no longer pending"));
    };
    if choice == Choice::AlwaysAllow && pending.card.always.as_option().is_none() {
        return Err(invalid("this approval offers no standing rule"));
    }
    if choice == Choice::AllowForRun && !pending.card.for_run {
        return Err(invalid("this approval cannot cover the run"));
    }
    let Some(pending) = actor.approvals.pending.remove(id) else {
        return Err(missing("approval no longer pending"));
    };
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
        let revision = actor.approvals.revision;
        let card = &pending.card;
        actor.approvals.for_run.push(RunGrant::of(
            &card.companion_id,
            &card.run_id,
            revision,
            &pending.intent,
        ));
    }
    let _closed = pending.response.send(allow);
    actor.announce_snapshot().await
}

/// Whether a person already allowed this exact call for the run it belongs to.
fn granted_for_run(
    actor: &Actor,
    rules: &[w::Rule],
    operation: &Operation,
    action: &PermissionIntent,
) -> bool {
    run_grant_applies(action, &saved_rules(rules), &operation.run)
        && actor.approvals.for_run.contains(&RunGrant::of(
            &operation.companion,
            &operation.run,
            actor.approvals.revision,
            action,
        ))
}

/// The risk the card shows: a call that runs a command is a command whatever
/// else it touches, then a read-only call, then any other change.
fn card_risk(action: &PermissionIntent) -> w::ApprovalRisk {
    if action.runs_command() {
        w::ApprovalRisk::Command
    } else if action.is_read_only() {
        w::ApprovalRisk::ReadOnly
    } else {
        w::ApprovalRisk::Change
    }
}

/// Whether the call is a dialogue capability's, in the companion's live turn,
/// rather than a work run's.
fn in_dialogue_turn(actor: &Actor, operation: &Operation, action: &PermissionIntent) -> bool {
    let (companion, run) = (operation.companion.as_str(), operation.run.as_str());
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
fn check_operation(actor: &Actor, operation: &Operation, action: &PermissionIntent) -> Result<()> {
    let (companion, run) = (operation.companion.as_str(), operation.run.as_str());
    let dialogue = in_dialogue_turn(actor, operation, action);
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
        arguments_json: if action.runs_command() {
            serde_json::to_string(action.arguments())?
        } else {
            String::new()
        },
        effect: w::RuleEffect::Allow.into(),
        ..Default::default()
    };
    rule.id = crate::configuration::rule_id(&rule)?;
    Ok(rule)
}

/// Withdraws what was allowed for the receivers under `prefix`: their cards are
/// refused, approvals already given fail their last check, and their allow rules
/// go, or every rule when `all`.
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
/// declares as it did.
pub(crate) async fn revoke_capabilities(
    actor: &mut Actor,
    device: &str,
    operations: &[String],
) -> Result<()> {
    let receiver = crate::device::receiver(device);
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

/// Refuses and deletes the named cards and rules. The new revision makes an
/// approval given before this fail its last check.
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
    use crate::testing::{TestActor, TestHost, operation};
    use anyhow::Context as _;
    use ene_core::policy::{Risk, Subject};
    use serde_json::{Map, json};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    /// One card waiting for an answer, and the answer's receiver.
    fn card(id: &str, receiver: &str, operation: &str) -> (Pending, oneshot::Receiver<bool>) {
        let (response, answered) = oneshot::channel();
        let card = w::Approval {
            id: id.into(),
            companion_id: "ene".into(),
            receiver: receiver.into(),
            operation: operation.into(),
            ..Default::default()
        };
        let intent =
            PermissionIntent::new(receiver, operation, Map::new()).expect("a permission intent");
        (
            Pending {
                card,
                intent,
                response,
            },
            answered,
        )
    }

    /// A call of `run` in flight.
    fn in_run(run: &str) -> Operation {
        Operation {
            companion: "ene".into(),
            run: run.into(),
            brief: String::new(),
            cancel: CancellationToken::new(),
        }
    }

    /// A call that changes something, so the mode has to decide it.
    fn write(operation: &str) -> Result<PermissionIntent> {
        PermissionIntent::new("workspace/local", operation, Map::new())
            .map(|call| call.risk(Risk::Write))
    }

    /// How far one guarded call got: its commit, and then its finish.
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

    async fn run(host: &Host, intent: PermissionIntent, called: &Called) -> Result<String> {
        let committed = called.committed.clone();
        let ran = called.ran.clone();
        guarded(
            host,
            &operation(host, ""),
            intent,
            move |_actor, _| {
                Box::pin(async move {
                    committed.store(true, Ordering::SeqCst);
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

    /// What the guard plugin left in its own folder: the record of its
    /// `before_tool` run, and the `after_tool` events it was given.
    struct Guard(std::path::PathBuf);

    impl Guard {
        fn ran_before(&self) -> bool {
            self.0.join("before.txt").is_file()
        }

        /// What the `after_tool` hook was told, as it was told it.
        fn observed(&self) -> Result<String> {
            Ok(std::fs::read_to_string(self.0.join("after.txt"))?)
        }

        /// What its `before_tool` hook answers next.
        fn answers(&self, answer: &str) -> Result<()> {
            Ok(std::fs::write(self.0.join("answer.json"), answer)?)
        }
    }

    /// Installs and enables a plugin whose `before_tool` hook answers `before`
    /// and whose `after_tool` hook keeps the event it is given. The answer travels
    /// in a file rather than on a command line, so no shell has to quote it.
    async fn hook(host: &Host, before: &str) -> Result<Guard> {
        let dir = host
            .call(|actor| Box::pin(async { Ok(actor.state.join("plugins").join("guard")) }))
            .await?;
        std::fs::create_dir_all(&dir)?;
        // The first command only records that its hook ran, the second answers:
        // a hook that answers nothing is ignored.
        let manifest = json!({
            "id": "guard",
            "name": "Guard",
            "hooks": {
                "before_tool": [
                    { "windows": ["cmd", "/c", "echo ran > before.txt"], "linux": ["sh", "-c", "echo ran > before.txt"], "macos": ["sh", "-c", "echo ran > before.txt"] },
                    { "windows": ["cmd", "/c", "type answer.json"], "linux": ["sh", "-c", "cat answer.json"], "macos": ["sh", "-c", "cat answer.json"] },
                ],
                "after_tool": [
                    { "windows": ["cmd", "/c", "findstr is_error > after.txt"], "linux": ["sh", "-c", "cat > after.txt"], "macos": ["sh", "-c", "cat > after.txt"] },
                ],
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
        let guard = Guard(dir);
        guard.answers(before)?;
        Ok(guard)
    }

    #[test]
    fn an_unknown_effect_is_read_as_the_safest_one() -> Result<()> {
        let write = write("work.write")?;
        let policy = w::Policy {
            mode: w::ApprovalMode::Auto.into(),
            ..Default::default()
        };
        let allow = w::Rule {
            operation: "work.*".into(),
            ..Default::default()
        };
        for (effect, expected) in [
            (w::RuleEffect::Allow.into(), Gate::Allow),
            (w::RuleEffect::Ask.into(), Gate::Ask),
            (w::RuleEffect::Deny.into(), Gate::Deny),
            (99.into(), Gate::Deny),
        ] {
            let rule = w::Rule {
                effect,
                ..allow.clone()
            };
            assert_eq!(evaluate(&write, &policy, &[rule]), expected);
        }
        Ok(())
    }

    /// A card offers "allow for this run" only where a grant would cover it, and
    /// the grant then repeats that exact call of that run.
    #[tokio::test]
    async fn a_run_grant_is_offered_where_it_covers_and_repeats_one_call() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let click = PermissionIntent::new("mcp/server-a", "click", Map::new())?;
        let (mut waiting, answered) = card("card", "mcp/server-a", "click");
        waiting.card.run_id = "run".into();
        waiting.intent = click.clone();
        actor.approvals.pending.insert("card".into(), waiting);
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
            .context("still pending")?
            .card
            .for_run = true;
        resolve(actor, "card", Choice::AllowForRun, "card").await?;
        assert!(answered.await?);
        assert!(granted_for_run(actor, &[], &in_run("run"), &click));
        let script = click.clone().subject(Subject::Command(vec!["ls".into()]));
        assert!(
            !granted_for_run(actor, &[], &in_run("run"), &script),
            "a run's grant repeats one call, not one run"
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_rule_saved_is_the_one_the_card_showed() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let command = |command: &str| -> Result<PermissionIntent> {
            let arguments = json!({"command": command})
                .as_object()
                .cloned()
                .context("object")?;
            PermissionIntent::new("mcp/server-a", "shell.run", arguments)
                .map(|call| call.subject(Subject::Command(vec![command.to_owned()])))
        };
        let shown = always_rule(&command("ls")?)?;
        let (mut waiting, answered) = card("card", "mcp/server-a", "shell.run");
        waiting.card.always = Some(shown.clone()).into();
        actor.approvals.pending.insert("card".into(), waiting);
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
        assert_eq!(evaluate(&command("ls")?, &policy, &saved), Gate::Allow);
        Ok(())
    }

    /// An answer typed in conversation settles the one card waiting, or the one it
    /// names, and never another companion's.
    #[tokio::test]
    async fn a_conversation_answer_needs_one_card_or_a_named_card() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let mut answers = Vec::new();
        for id in ["card-a", "card-b", "card-c"] {
            let (mut waiting, answered) = card(id, "workspace/local", "work.write");
            if id == "card-c" {
                waiting.card.companion_id = "other".into();
            }
            actor.approvals.pending.insert(id.into(), waiting);
            answers.push(answered);
        }
        for unanswered in ["いいよ", "承認 card-c", "承認 card-x", "いいよ、ついでに"]
        {
            assert!(!answer_in_conversation(actor, "ene", unanswered).await?);
        }
        assert!(answer_in_conversation(actor, "ene", "承認 card-a").await?);
        assert!(answers[0].try_recv()?);
        assert!(answer_in_conversation(actor, "ene", "やめて").await?);
        assert!(actor.approvals.pending.keys().eq(["card-c"]));
        Ok(())
    }

    /// A connection moved to another server is another receiver: its allows, its
    /// trust and its cards go, and a deny stays. A new name changes nothing.
    #[tokio::test]
    async fn moving_a_connection_withdraws_its_allows_and_waiting_cards() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let connection = w::Connection {
            name: "files".into(),
            kind: w::ProviderKind::McpHttp.into(),
            endpoint: "https://files.example/mcp".into(),
            enabled: true,
            trust_read_only: true,
            ..Default::default()
        };
        let connection = actor.put_connection(connection).await?;
        let receiver = format!("mcp/{}", connection.id);
        for (operation, effect) in [
            ("read", w::RuleEffect::Allow),
            ("write", w::RuleEffect::Deny),
        ] {
            let rule = w::Rule {
                receiver: receiver.clone(),
                operation: operation.into(),
                effect: effect.into(),
                ..Default::default()
            };
            actor.put_rule(rule).await?;
        }
        let (waiting, answered) = card("card", &receiver, "read");
        actor.approvals.pending.insert("card".into(), waiting);
        let renamed = w::Connection {
            name: "my files".into(),
            ..connection
        };
        let renamed = actor.put_connection(renamed).await?;
        assert_eq!(actor.settings().await?.rules.len(), 2);
        assert!(actor.approvals.pending.contains_key("card"));
        let moved = w::Connection {
            endpoint: "https://elsewhere.example/mcp".into(),
            ..renamed
        };
        let moved = actor.put_connection(moved).await?;
        assert!(!moved.trust_read_only, "trust does not follow a new server");
        assert!(!answered.await?, "the waiting card is refused");
        let rules = actor.settings().await?.rules;
        assert_eq!(rules.len(), 1, "only the deny still holds");
        assert_eq!(rules[0].effect, w::RuleEffect::Deny);
        Ok(())
    }

    /// A hook can only refuse. It is asked before the rules, so a call it refuses
    /// never waits on a card even where a rule allows it, and it never loosens a
    /// deny. A device result counts as a failure unless the device completed it,
    /// and the hooks are told so.
    #[tokio::test]
    async fn a_hook_can_only_refuse_and_is_told_how_a_call_ended() -> Result<()> {
        let mut host = TestHost::new().await?;
        let guard = hook(&host, r#"{"deny":"not this one"}"#).await?;
        host.rule(w::RuleEffect::Allow, "work.write").await?;
        let called = Called::default();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run(&host, write("work.write")?, &called),
        )
        .await?;
        assert!(result.is_err(), "a hook can only refuse");
        assert!(guard.ran_before(), "the hook was asked first");
        assert!(!called.commit_ran(), "the commit never ran");
        assert!(!called.finish_ran(), "the call never ran");
        assert!(host.cards().is_empty(), "no card was raised");
        assert!(
            guard.observed()?.contains("\"is_error\":true"),
            "the hooks were told"
        );

        guard.answers(r#"{"allow":true}"#)?;
        host.rule(w::RuleEffect::Deny, "work.edit").await?;
        let called = Called::default();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run(&host, write("work.edit")?, &called),
        )
        .await?;
        assert!(result.is_err(), "a hook never loosens a deny");
        assert!(!called.commit_ran() && !called.finish_ran());

        // A failed device result is a failed call, and the hooks hear it.
        guard.answers("{}")?;
        host.rule(w::RuleEffect::Allow, "body.motion").await?;
        let intent = PermissionIntent::new("device/laptop", "body.motion", Map::new())?;
        let result = guarded(
            &host,
            &operation(&host, ""),
            intent,
            move |_actor, _| Box::pin(async { Ok::<(), anyhow::Error>(()) }),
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
        Ok(())
    }

    /// The approval is verified and the call committed in one actor turn, so a
    /// revision change in between never commits and never runs the call.
    #[tokio::test]
    async fn the_commit_runs_in_the_turn_that_verified_the_approval() -> Result<()> {
        let mut host = TestHost::new().await?;
        let write_card = write("work.write")?;
        let waiting = tokio::spawn({
            let host = host.host.clone();
            async move {
                let called = Called::default();
                let result = run(&host, write_card, &called).await;
                (result, called)
            }
        });
        let card = host.next_card().await?;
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
        Ok(())
    }

    /// The card carries what the tool declared, and scopes its run grant to the
    /// dialogue turn it belongs to or to the work run.
    #[tokio::test]
    async fn the_card_carries_what_the_tool_declared() -> Result<()> {
        let actor = &mut TestActor::new().await?;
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
        // A dialogue capability of its device, in the companion's live turn.
        let cancel = actor.host.shutdown.child_token();
        actor.conversations.turns.insert(
            "ene".into(),
            crate::actor::Turn {
                id: "turn-1".into(),
                cancel: cancel.clone(),
                partial_text: String::new(),
            },
        );
        let motion = crate::device::prepare_device(actor, "ene", "body.motion", Map::new())?;
        let turn = Operation {
            companion: "ene".into(),
            run: "turn-1".into(),
            brief: String::new(),
            cancel,
        };
        ask(actor, &turn, motion).await?;
        // One active work run, which its command belongs to.
        let run = actor.test_run("ene");
        let command = PermissionIntent::new("workspace/local", "work.shell", Map::new())?
            .subject(Subject::Command(vec!["cargo".into(), "test".into()]))
            .title("コマンドを実行");
        ask(actor, &run, command).await?;

        let card = |operation: &str| {
            actor
                .approvals
                .pending
                .values()
                .map(|pending| &pending.card)
                .find(|card| card.operation == operation)
                .with_context(|| format!("a card for {operation}"))
        };
        let motion = card("body.motion")?;
        assert_eq!(
            motion.grant_scope.as_known(),
            Some(w::GrantScope::Turn),
            "a dialogue turn's card grants only the turn"
        );
        assert_eq!(motion.risk.as_known(), Some(w::ApprovalRisk::Change));
        let command = card("work.shell")?;
        assert_eq!(
            command.grant_scope.as_known(),
            Some(w::GrantScope::Run),
            "a work run is not a dialogue turn"
        );
        assert_eq!(command.risk.as_known(), Some(w::ApprovalRisk::Command));
        assert_eq!(command.subjects, ["cargo test"]);
        assert_eq!(command.title, "コマンドを実行");
        Ok(())
    }
}
