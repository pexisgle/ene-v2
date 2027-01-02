//! Asks before a companion acts: rules and the mode decide, the policy model
//! judges in the auto mode, and a person answers the rest on a card or in
//! conversation. An approval holds the exact call it allows.

use crate::{
    actor::{Actor, Host, id},
    error::{denied, invalid, missing},
    inbox,
    model::Assignment,
    store,
};
use anyhow::Result;
use ene_core::{
    event::Event,
    policy::{
        DialogueAnswer, Gate, Grant, Mode, PermissionIntent, Risk, Rule, RuleEffect, Scope,
        Subject, assessment, dialogue_answer, grant_applies, receiver_covered,
    },
};
use ene_rpc::{
    self as w,
    approval_answer::Choice,
    audit_entry::{Decision as Audited, Source},
    event::Payload,
    model_selection::Role,
};
use sqlx::SqliteConnection;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    future::Future,
    time::Duration,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// How long the policy model may take before a person is asked instead.
const ASSESSMENT_TIMEOUT: Duration = Duration::from_secs(15);

/// One call of a turn or a run, as an approval binds it.
#[derive(Clone)]
pub(crate) struct Operation {
    pub companion: String,
    /// What the call belongs to, and what its approval ends with.
    pub scope: Scope,
    /// What the person asked for, which the policy model reads.
    pub brief: String,
    pub cancel: CancellationToken,
}

impl Operation {
    /// A call of one work run, which ends when the run does.
    pub(crate) fn run(
        companion: &str,
        run: &str,
        brief: String,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            companion: companion.to_owned(),
            scope: Scope::Run(run.to_owned()),
            brief,
            cancel,
        }
    }

    /// A call of one dialogue turn, which ends with the turn.
    pub(crate) fn turn(
        companion: &str,
        turn: &str,
        input: &str,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            companion: companion.to_owned(),
            scope: Scope::Turn(turn.to_owned()),
            brief: input.to_owned(),
            cancel,
        }
    }
}

/// One card waiting for a person.
pub(crate) struct Pending {
    pub card: w::Approval,
    /// The call the card asks about, as "allow for this scope" would keep it.
    pub grant: Grant,
    pub response: oneshot::Sender<bool>,
}

/// The approval cards a person may answer, and what a person allowed for the
/// turn or run each call belongs to. Nothing else changes them.
#[derive(Default)]
pub(crate) struct Approvals {
    /// Counts the times a receiver changed; an approval given before the last
    /// change fails its final check.
    revision: u64,
    pending: BTreeMap<String, Pending>,
    /// What a person allowed for the rest of one turn or run. Kept in memory
    /// only.
    grants: Vec<Grant>,
}

impl Approvals {
    /// The cards a snapshot shows.
    pub(crate) fn cards(&self) -> impl Iterator<Item = &w::Approval> {
        self.pending.values().map(|pending| &pending.card)
    }

    /// Whether a card is still waiting for a person.
    pub(crate) fn is_open(&self, card: &str) -> bool {
        self.pending.contains_key(card)
    }

    /// Whether a turn or a run waits for a person.
    pub(crate) fn waits_for(&self, companion: &str, scope: &Scope) -> bool {
        self.pending
            .values()
            .any(|pending| pending.grant.belongs_to(companion, scope))
    }

    #[cfg(test)]
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Puts a card on the list, so a person may answer it.
    pub(crate) fn open(&mut self, pending: Pending) {
        self.pending.insert(pending.card.id.clone(), pending);
    }

    /// Refuses every card `picked` names: dropping its sender already answers
    /// the waiting call no.
    pub(crate) fn refuse(&mut self, picked: impl Fn(&w::Approval) -> bool) {
        self.pending.retain(|_, pending| !picked(&pending.card));
    }

    /// Keeps what a person allowed for the rest of its turn or run.
    pub(crate) fn allow(&mut self, grant: Grant) {
        self.grants.push(grant);
    }

    /// Whether a person already allowed this.
    pub(crate) fn allows(&self, grant: &Grant) -> bool {
        self.grants.contains(grant)
    }

    /// Ends a turn or a run: its cards are answered no and what a person
    /// allowed for it goes. Returns whether a card was still waiting.
    pub(crate) fn end(&mut self, companion: &str, scope: &Scope) -> bool {
        let waiting = self.waits_for(companion, scope);
        self.pending
            .retain(|_, pending| !pending.grant.belongs_to(companion, scope));
        self.grants
            .retain(|grant| !grant.belongs_to(companion, scope));
        waiting
    }

    /// A receiver changed: what a person allowed goes with the receivers it was
    /// given for, and an approval given before fails its final check.
    pub(crate) fn changed(&mut self) {
        self.revision += 1;
        self.grants.clear();
    }

    /// Drops every card and every grant, as an erasure does.
    pub(crate) fn clear(&mut self) {
        self.changed();
        self.pending.clear();
    }
}

/// Permission to run one exact call within one turn or run.
pub(crate) struct Authorization {
    operation: Operation,
    intent: PermissionIntent,
    revision: u64,
}

impl Authorization {
    /// Checks, right before execution, that the turn or run is still live and
    /// that no receiver changed since the person answered.
    pub(crate) fn verify(&self, actor: &Actor) -> Result<()> {
        if self.revision != actor.approvals.revision {
            return Err(denied("operation is no longer authorized"));
        }
        check_operation(actor, &self.operation, &self.intent)
    }
}

/// What the policy model needs, read on the actor and used off it.
struct Assessment {
    assignment: Assignment,
    policy: String,
}

/// Who still has to allow a call the rules did not refuse.
enum Decision {
    Allowed,
    /// The policy model reads it first.
    Assess(Box<Assessment>),
    AskPerson,
}

impl Host {
    pub(crate) async fn authorize(
        &self,
        operation: &Operation,
        intent: PermissionIntent,
    ) -> Result<Authorization> {
        let (seen, action) = (operation.clone(), intent.clone());
        let (decision, revision) = self
            .call(async move |actor| {
                let decision = decide(actor, &seen, &action).await?;
                Ok((decision, actor.approvals.revision))
            })
            .await?;
        let authorization = Authorization {
            operation: operation.clone(),
            intent,
            revision,
        };
        let source = match decision {
            Decision::Allowed => Some(Source::Rule),
            Decision::Assess(assessment) => assess(assessment, operation, &authorization.intent)
                .await
                .then_some(Source::Assessment),
            Decision::AskPerson => None,
        };
        match source {
            Some(source) => self.audited(&authorization.intent, source).await?,
            None => asked(self, &authorization).await?,
        }
        if operation.cancel.is_cancelled() {
            return Err(denied("operation cancelled"));
        }
        Ok(authorization)
    }

    /// Records what a call was allowed as, so a person can read it back.
    async fn audited(&self, intent: &PermissionIntent, source: Source) -> Result<()> {
        let name = intent.operation().to_owned();
        self.call(async move |actor| {
            store::audit(
                &mut *actor.db.acquire().await?,
                &name,
                Audited::Allowed,
                source,
            )
            .await
        })
        .await
    }
}

/// Asks a person, and refuses the call if they do not allow it or its turn or
/// run ends first.
async fn asked(host: &Host, authorization: &Authorization) -> Result<()> {
    let (seen, action) = (
        authorization.operation.clone(),
        authorization.intent.clone(),
    );
    let response = host
        .call(async move |actor| ask(actor, &seen, action).await)
        .await?;
    tokio::select! {
        () = authorization.operation.cancel.cancelled() => Err(denied("operation cancelled")),
        allowed = response => match allowed.unwrap_or(false) {
            true => Ok(()),
            false => Err(denied("operation refused")),
        },
    }
}

/// The one path a guarded tool call takes. A hook is asked first and may only
/// refuse, then the approval decides; one actor turn verifies it and commits what
/// the call needs, so nothing it was bound to changes in between; the call runs
/// off the actor, and the hooks are told how it ended.
pub(crate) async fn guarded<P, C, F, Fut>(
    host: &Host,
    operation: &Operation,
    intent: PermissionIntent,
    commit: C,
    finish: F,
) -> Result<crate::agent::ToolOutput>
where
    C: AsyncFnOnce(&mut Actor, &PermissionIntent) -> Result<P> + Send + 'static,
    P: Send + 'static,
    F: FnOnce(P) -> Fut + Send,
    Fut: Future<Output = Result<crate::agent::ToolOutput>> + Send,
{
    let call = async {
        if operation.cancel.is_cancelled() {
            return Err(denied("operation cancelled"));
        }
        host.plugins.before_tool(operation, &intent).await?;
        let authorization = host.authorize(operation, intent.clone()).await?;
        let prepared = host
            .call(async move |actor| {
                authorization.verify(actor)?;
                commit(actor, &authorization.intent).await
            })
            .await?;
        finish(prepared).await
    };
    let result = call.await;
    let failed = result
        .as_ref()
        .map_or(true, |answer: &crate::agent::ToolOutput| answer.failed);
    host.plugins
        .observe_tool(operation, intent.operation(), failed)
        .await;
    result
}

async fn decide(
    actor: &mut Actor,
    operation: &Operation,
    action: &PermissionIntent,
) -> Result<Decision> {
    check_operation(actor, operation, action)?;
    let mut db = actor.db.acquire().await?;
    let (policy, rules) = crate::configuration::policy_rules(&mut db).await?;
    match evaluate(action, &policy, &rules) {
        Gate::Deny => {
            store::audit(&mut db, action.operation(), Audited::Denied, Source::Rule).await?;
            return Err(denied("operation prohibited"));
        }
        Gate::Allow => return Ok(Decision::Allowed),
        Gate::Ask | Gate::Assess if granted(actor, &rules, operation, action) => {
            return Ok(Decision::Allowed);
        }
        Gate::Ask => return Ok(Decision::AskPerson),
        Gate::Assess => {}
    }
    drop(db);
    let companion = actor.companion(&operation.companion).await?;
    // Without a policy model, a person decides.
    let Ok(assignment) = actor.assigned(Some(&companion), Role::Policy).await else {
        return Ok(Decision::AskPerson);
    };
    Ok(Decision::Assess(Box::new(Assessment {
        assignment,
        policy: policy.text,
    })))
}

/// Asks the policy model; anything short of a confident allow asks a person.
async fn assess(input: Box<Assessment>, operation: &Operation, action: &PermissionIntent) -> bool {
    let Ok(Some(data)) = assessment::payload(action, &operation.brief, &input.policy) else {
        return false;
    };
    let ruling = async {
        let model = input.assignment.open().await?;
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
    check_operation(actor, operation, &action)?;
    let mut tx = actor.db.begin().await?;
    let (_, rules) = crate::configuration::policy_rules(&mut tx).await?;
    let rules = saved_rules(&rules);
    // An ask rule wins over any allow, so "always allow" would not take effect.
    let asked = ene_core::policy::ruled(&action, &rules) == Some(RuleEffect::Ask);
    let card = w::Approval {
        id: id(),
        companion_id: operation.companion.clone(),
        scope: Some(match &operation.scope {
            Scope::Turn(turn) => w::approval::Scope::TurnId(turn.clone()),
            Scope::Run(run) => w::approval::Scope::RunId(run.clone()),
        }),
        operation: action.operation().to_owned(),
        receiver: action.receiver().to_owned(),
        arguments_json: serde_json::to_string(action.arguments())?,
        always: (!asked).then(|| always_rule(&action)).transpose()?.into(),
        for_scope: grant_applies(&action, &rules),
        title: action.title().to_owned(),
        subjects: action.subjects().iter().map(Subject::text).collect(),
        receiver_label: action.receiver_label().to_owned(),
        risk: match action.risk() {
            Risk::ReadOnly => w::ApprovalRisk::ReadOnly,
            Risk::Change => w::ApprovalRisk::Change,
            Risk::Command => w::ApprovalRisk::Command,
        }
        .into(),
        ..Default::default()
    };
    store::audit(&mut tx, &card.operation, Audited::Pending, Source::Card).await?;
    let event = Event::ApprovalPending {
        operation: card.operation.clone(),
    };
    inbox::push(&mut tx, &card.companion_id, &card.id, &event).await?;
    tx.commit().await?;
    let (response, receive) = oneshot::channel();
    actor.emit(Payload::Approval(Box::new(card.clone())));
    actor.approvals.open(Pending {
        card,
        grant: Grant::of(&operation.companion, &operation.scope, &action),
        response,
    });
    Ok(receive)
}

pub(crate) async fn answer(actor: &mut Actor, request: w::ApprovalAnswer) -> Result<w::Empty> {
    let choice = request
        .choice
        .as_known()
        .filter(|choice| *choice != Choice::Unspecified)
        .ok_or_else(|| invalid("approval choice required"))?;
    resolve(actor, &request.id, choice, Source::Card).await?;
    Ok(w::Empty::default())
}

/// Treats a person's direct message as an answer when it is one: a bare "いいよ"
/// answers the companion's only pending card, `承認 <id>` the card it names.
/// Answers whether it was one. The message stands whatever becomes of the card,
/// so a card that could not be resolved is only logged.
pub(crate) async fn answer_in_conversation(actor: &mut Actor, companion: &str, text: &str) -> bool {
    let Some(DialogueAnswer { allow, id }) = dialogue_answer(text) else {
        return false;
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
        return false;
    };
    let choice = if allow { Choice::Allow } else { Choice::Deny };
    if let Err(error) = resolve(actor, &target, choice, Source::Conversation).await {
        tracing::warn!(%error, "an approval was not answered from the conversation");
        return false;
    }
    true
}

async fn resolve(actor: &mut Actor, id: &str, choice: Choice, source: Source) -> Result<()> {
    let Entry::Occupied(pending) = actor.approvals.pending.entry(id.to_owned()) else {
        return Err(missing("approval no longer pending"));
    };
    let card = &pending.get().card;
    if choice == Choice::AlwaysAllow && card.always.is_unset() {
        return Err(invalid("this approval offers no standing rule"));
    }
    if choice == Choice::AllowForScope && !card.for_scope {
        return Err(invalid("this approval cannot cover its scope"));
    }
    let pending = pending.remove();
    let allow = choice != Choice::Deny;
    let mut tx = actor.db.begin().await?;
    // The rule saved is the one the card showed, unchanged.
    if choice == Choice::AlwaysAllow
        && let Some(mut rule) = pending.card.always.clone().into_option()
        && store::get::<w::Rule>(&mut tx, &rule.id).await?.is_none()
    {
        store::put_setting(&mut tx, &mut rule).await?;
    }
    let decision = if allow {
        Audited::Allowed
    } else {
        Audited::Denied
    };
    store::audit(&mut tx, &pending.card.operation, decision, source).await?;
    tx.commit().await?;
    if choice == Choice::AllowForScope {
        actor.approvals.allow(pending.grant);
    }
    let _closed = pending.response.send(allow);
    if choice == Choice::AlwaysAllow {
        actor.announce_settings().await?;
    }
    actor.announce_snapshot().await
}

/// Whether a person already allowed this exact call for the turn or run it
/// belongs to.
fn granted(
    actor: &Actor,
    rules: &[w::Rule],
    operation: &Operation,
    action: &PermissionIntent,
) -> bool {
    grant_applies(action, &saved_rules(rules))
        && actor
            .approvals
            .allows(&Grant::of(&operation.companion, &operation.scope, action))
}

/// Whether the turn or the run the call belongs to can still act, and the
/// device activation it is bound to is the one still active.
fn check_operation(actor: &Actor, operation: &Operation, action: &PermissionIntent) -> Result<()> {
    let live = match &operation.scope {
        Scope::Turn(turn) => actor
            .conversations
            .turns
            .get(operation.companion.as_str())
            .is_some_and(|current| {
                current.dialogue.turn == *turn && !current.dialogue.cancel.is_cancelled()
            }),
        Scope::Run(run) => actor.is_running(&operation.companion, run),
    };
    if !live {
        return Err(denied("the turn or run of the call has ended"));
    }
    if let Some((device, generation)) = action.device() {
        let active = actor.activations.get(operation.companion.as_str());
        let same = active
            .is_some_and(|active| active.device_id == *device && active.generation == *generation);
        if !same || !actor.devices.contains_key(device.as_str()) {
            return Err(denied("device activation changed"));
        }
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
        arguments_json: if action.risk() == Risk::Command {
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
///
/// The rules go in the transaction that changes the receiver, so no older allow
/// outlives what it was given for.
pub(crate) async fn revoke(
    actor: &mut Actor,
    db: &mut SqliteConnection,
    prefix: &str,
    all: bool,
) -> Result<()> {
    withdraw(
        actor,
        db,
        |card| receiver_covered(prefix, &card.receiver),
        |rule| {
            receiver_covered(prefix, &rule.receiver) && (all || rule.effect == w::RuleEffect::Allow)
        },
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
    let receiver = crate::device::calls::receiver(device);
    let named = |operation: &str| operations.iter().any(|name| name == operation);
    let mut tx = actor.db.begin().await?;
    withdraw(
        actor,
        &mut tx,
        |card| card.receiver == receiver && named(&card.operation),
        // Only an allow goes: an ask or a deny still holds the new receiver.
        |rule| {
            rule.receiver == receiver
                && named(&rule.operation)
                && rule.effect == w::RuleEffect::Allow
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Refuses and deletes the named cards and rules. The new revision makes an
/// approval given before this fail its last check, and drops every grant.
async fn withdraw(
    actor: &mut Actor,
    db: &mut SqliteConnection,
    refuse: impl Fn(&w::Approval) -> bool,
    delete: impl Fn(&w::Rule) -> bool,
) -> Result<()> {
    actor.approvals.changed();
    actor.approvals.refuse(refuse);
    for rule in store::list::<w::Rule>(db).await? {
        if delete(&rule) {
            store::delete::<w::Rule>(db, &rule.id).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::ToolOutput;
    use crate::testing::{
        self, TestActor, TestHost, connect, connection_to, mcp_http, provider, selection, turn,
    };
    use anyhow::Context as _;
    use ene_core::policy::Subject;
    use serde_json::{Map, json};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    /// One card of the run `run` waiting for an answer, and the answer's receiver.
    fn card(
        id: &str,
        companion: &str,
        receiver: &str,
        operation: &str,
    ) -> (Pending, oneshot::Receiver<bool>) {
        let (response, answered) = oneshot::channel();
        let scope = Scope::Run("run".into());
        let card = w::Approval {
            id: id.into(),
            companion_id: companion.into(),
            scope: Some(w::approval::Scope::RunId("run".into())),
            receiver: receiver.into(),
            operation: operation.into(),
            ..Default::default()
        };
        let intent =
            PermissionIntent::new(receiver, operation, Map::new()).expect("a permission intent");
        let grant = Grant::of(companion, &scope, &intent);
        (
            Pending {
                card,
                grant,
                response,
            },
            answered,
        )
    }

    /// Safety is judged by the host's own policy model when it has one, and else
    /// by whoever does the companion's work.
    #[tokio::test]
    async fn the_policy_is_judged_by_the_hosts_model_or_the_companions_work() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        actor
            .put_connection(connection_to(
                "cloud",
                provider("openai-compatible", "https://provider.invalid/v1"),
            ))
            .await?;
        let chosen = |role: Role, model: &str| selection(role, "cloud", model);
        actor
            .put_assignments(w::Assignments {
                models: vec![
                    chosen(Role::Policy, "judge"),
                    chosen(Role::Work, "host-work"),
                ],
                ..Default::default()
            })
            .await?;
        let companion = actor.companion("ene").await?;
        let judged = actor.assigned(Some(&companion), Role::Policy).await?;
        assert_eq!(judged.selection.model, "judge");
        assert_eq!(judged.selection.role, Role::Policy, "it is asked as policy");

        // Without a policy model, whoever works for the companion judges.
        let mut assignments = crate::store::assignments(&mut *actor.db.acquire().await?).await?;
        assignments
            .models
            .retain(|model| model.role != Role::Policy);
        actor.put_assignments(assignments).await?;
        let mut companion = actor.companion("ene").await?;
        companion.models = vec![chosen(Role::Work, "own-work")];
        let mut companion = actor.put_companion(companion).await?;
        let judged = actor.assigned(Some(&companion), Role::Policy).await?;
        assert_eq!(judged.selection.model, "own-work");

        // A companion that names no work model is judged by the host's.
        companion.models.clear();
        let companion = actor.put_companion(companion).await?;
        let judged = actor.assigned(Some(&companion), Role::Policy).await?;
        assert_eq!(judged.selection.model, "host-work");
        Ok(())
    }

    /// A call that changes something, so the mode has to decide it.
    fn write(operation: &str) -> Result<PermissionIntent> {
        PermissionIntent::new("workspace/local", operation, Map::new())
    }

    /// Guards one call of a live run which answers `output`, and tells whether it
    /// was committed.
    async fn run(
        host: &Host,
        intent: PermissionIntent,
        output: ToolOutput,
    ) -> Result<(Result<ToolOutput>, bool)> {
        let operation = testing::run(host).await?;
        let committed = Arc::new(AtomicBool::default());
        let commit = Arc::clone(&committed);
        let result = guarded(
            host,
            &operation,
            intent,
            async move |_, _| {
                commit.store(true, Ordering::SeqCst);
                Ok(())
            },
            move |()| async move { Ok(output) },
        );
        let result = tokio::time::timeout(Duration::from_secs(5), result).await?;
        Ok((result, committed.load(Ordering::SeqCst)))
    }

    /// What the guard plugin left in its own folder: the record of its
    /// `before_tool` run, and the `after_tool` events it was given.
    struct Guard(std::path::PathBuf);

    impl Guard {
        fn ran_before(&self) -> bool {
            self.0.join("before.txt").is_file()
        }

        /// Whether the `after_tool` hook was told that the call failed.
        fn heard_a_failure(&self) -> Result<bool> {
            let told = std::fs::read_to_string(self.0.join("after.txt"))?;
            Ok(told.contains(r#""is_error":true"#))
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
            .call(async |actor| Ok(actor.state.join("plugins").join("guard")))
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
        host.call(async move |actor| actor.host.plugins.keep_enabled("guard").await.map(|_| ()))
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

    /// A card offers "allow for this scope" only where a grant would cover it,
    /// and the grant then repeats that exact call of that turn or run, until a
    /// receiver changes.
    #[tokio::test]
    async fn a_grant_is_offered_where_it_covers_and_repeats_one_call() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let click = PermissionIntent::new("mcp/server-a", "click", Map::new())?;
        let (waiting, _refused) = card("card", "ene", "mcp/server-a", "click");
        actor.approvals.open(waiting);
        assert!(
            resolve(actor, "card", Choice::AllowForScope, Source::Card)
                .await
                .is_err(),
            "a card that does not offer it refuses it"
        );
        let (mut offered, answered) = card("card", "ene", "mcp/server-a", "click");
        offered.card.for_scope = true;
        actor.approvals.open(offered);
        resolve(actor, "card", Choice::AllowForScope, Source::Card).await?;
        assert!(answered.await?);
        let run = actor.test_run("ene");
        assert!(granted(actor, &[], &run, &click));
        let script = click.clone().subject(Subject::Command(vec!["ls".into()]));
        assert!(!granted(actor, &[], &run, &script), "it repeats one call");
        actor.approvals.changed();
        assert!(!granted(actor, &[], &run, &click), "a receiver changed");
        Ok(())
    }

    /// A call of a turn and a call of a run that share an id are two calls: the
    /// turn's ends when its turn does, the run's when the run does, and one is
    /// no evidence of the other.
    #[tokio::test]
    async fn a_run_is_not_live_as_a_turn_of_the_same_id() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let turn = turn(actor, "ene", "run");
        let run = actor.test_run("ene");
        assert_eq!(turn.scope.id(), run.scope.id(), "one id, two calls");
        let write = write("work.write")?;
        check_operation(actor, &turn, &write)?;
        check_operation(actor, &run, &write)?;
        actor.approvals.allow(Grant::of("ene", &turn.scope, &write));
        assert!(granted(actor, &[], &turn, &write));
        assert!(
            !granted(actor, &[], &run, &write),
            "what the turn allowed says nothing about the run"
        );
        // The turn ends, and only the turn's call ends with it.
        actor.conversations.turns.remove("ene");
        assert!(
            check_operation(actor, &turn, &write).is_err(),
            "the turn is over"
        );
        check_operation(actor, &run, &write)?;
        Ok(())
    }

    #[tokio::test]
    async fn the_rule_saved_is_the_one_the_card_showed() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let command = |command: &str| -> Result<PermissionIntent> {
            let arguments = Map::from_iter([("command".into(), json!(command))]);
            PermissionIntent::new("mcp/server-a", "shell.run", arguments)
                .map(|call| call.subject(Subject::Command(vec![command.to_owned()])))
        };
        let shown = always_rule(&command("ls")?)?;
        let (mut waiting, answered) = card("card", "ene", "mcp/server-a", "shell.run");
        waiting.card.always = Some(shown.clone()).into();
        actor.approvals.open(waiting);
        resolve(actor, "card", Choice::AlwaysAllow, Source::Card).await?;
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
            let (mut waiting, answered) = card(id, "ene", "workspace/local", "work.write");
            if id == "card-c" {
                waiting.card.companion_id = "other".into();
            }
            actor.approvals.open(waiting);
            answers.push(answered);
        }
        for unanswered in ["いいよ", "承認 card-c", "承認 card-x", "いいよ、ついでに"]
        {
            assert!(!answer_in_conversation(actor, "ene", unanswered).await);
        }
        assert!(answer_in_conversation(actor, "ene", "承認 card-a").await);
        assert!(answers[0].try_recv()?);
        assert!(answer_in_conversation(actor, "ene", "やめて").await);
        assert!(
            actor
                .approvals
                .cards()
                .map(|card| card.id.as_str())
                .eq(["card-c"])
        );
        // A person can read back what was decided, newest first.
        let decided: Vec<_> = store::audit_history(&actor.db, 0, 10)
            .await?
            .into_iter()
            .map(|entry| (entry.operation, entry.decision, entry.source))
            .collect();
        let write = "work.write".to_owned();
        assert_eq!(
            decided,
            [Audited::Denied, Audited::Allowed].map(|decision| (
                write.clone(),
                decision.into(),
                Source::Conversation.into()
            ))
        );
        Ok(())
    }

    /// A connection moved to another server is another receiver: its allows, its
    /// trust and its cards go, and a deny stays. A new name changes nothing.
    #[tokio::test]
    async fn moving_a_connection_withdraws_its_allows_and_waiting_cards() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        let mut connection = mcp_http("files", "https://files.example/mcp");
        if let Some(w::connection::Target::Mcp(server)) = connection.target.as_mut() {
            server.trust_read_only = true;
        }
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
        let (waiting, answered) = card("card", "ene", &receiver, "read");
        actor.approvals.open(waiting);
        let renamed = w::Connection {
            name: "my files".into(),
            ..connection
        };
        let renamed = actor.put_connection(renamed).await?;
        assert_eq!(actor.settings().await?.rules.len(), 2);
        assert!(actor.approvals.is_open("card"));
        // The same connection, moved to another server.
        let mut elsewhere = mcp_http("files", "https://elsewhere.example/mcp");
        elsewhere.revision = renamed.revision;
        if let Some(w::connection::Target::Mcp(server)) = elsewhere.target.as_mut() {
            server.trust_read_only = true;
        }
        let moved = actor.put_connection(elsewhere).await?;
        assert!(
            moved.mcp().is_some_and(|server| !server.trust_read_only),
            "trust does not follow a new server"
        );
        assert!(
            !answered.await.unwrap_or(false),
            "the waiting card answers no when its receiver is withdrawn"
        );
        let rules = actor.settings().await?.rules;
        assert_eq!(rules.len(), 1, "only the deny still holds");
        assert_eq!(rules[0].effect, w::RuleEffect::Deny);
        Ok(())
    }

    /// A hook can only refuse. It is asked before the rules, so a call it refuses
    /// never waits on a card even where a rule allows it, and it never loosens a
    /// deny. Afterwards the hooks are told whether the call failed.
    #[tokio::test]
    async fn a_hook_can_only_refuse_and_is_told_how_a_call_ended() -> Result<()> {
        let mut host = TestHost::new().await?;
        let guard = hook(&host, r#"{"deny":"not this one"}"#).await?;
        host.rule(w::RuleEffect::Allow, "work.write").await?;
        let done = || ToolOutput::from("done".to_owned());
        let (result, committed) = run(&host, write("work.write")?, done()).await?;
        assert!(result.is_err() && !committed, "a hook can only refuse");
        assert!(guard.ran_before(), "the hook was asked first");
        assert!(host.cards().is_empty(), "no card was raised");
        assert!(guard.heard_a_failure()?);

        guard.answers(r#"{"allow":true}"#)?;
        host.rule(w::RuleEffect::Deny, "work.edit").await?;
        let (result, committed) = run(&host, write("work.edit")?, done()).await?;
        assert!(result.is_err() && !committed, "a hook never loosens a deny");

        guard.answers("{}")?;
        for failed in [false, true] {
            let output = ToolOutput { failed, ..done() };
            let (result, committed) = run(&host, write("work.write")?, output).await?;
            assert!(committed);
            assert_eq!(result?.failed, failed);
            assert_eq!(guard.heard_a_failure()?, failed);
        }
        Ok(())
    }

    /// The approval is verified and the call committed in one actor turn, so a
    /// revision change in between never commits and never runs the call.
    #[tokio::test]
    async fn the_commit_runs_in_the_turn_that_verified_the_approval() -> Result<()> {
        let mut host = TestHost::new().await?;
        let running = host.host.clone();
        let waiting = tokio::spawn(async move {
            let output = ToolOutput::from("done".to_owned());
            run(&running, write("work.write")?, output).await
        });
        let card = host.next_card().await?;
        host.call(async move |actor| {
            let request = w::ApprovalAnswer {
                id: card.id,
                choice: Choice::Allow.into(),
                ..Default::default()
            };
            answer(actor, request).await?;
            // What a receiver changing would do in the same turn.
            actor.approvals.changed();
            Ok(())
        })
        .await?;
        let (result, committed) = waiting.await??;
        assert!(result.is_err() && !committed);
        Ok(())
    }

    /// The card carries what the tool declared, and scopes its run grant to the
    /// dialogue turn it belongs to or to the work run.
    #[tokio::test]
    async fn the_card_carries_what_the_tool_declared() -> Result<()> {
        let actor = &mut TestActor::new().await?;
        connect(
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
        let turn = turn(actor, "ene", "turn-1");
        let motion = crate::device::calls::prepare(actor, &turn, "body.motion", Map::new())?;
        ask(actor, &turn, motion).await?;
        // One active work run, which its command belongs to.
        let run = actor.test_run("ene");
        let command = PermissionIntent::new("workspace/local", "work.shell", Map::new())?
            .subject(Subject::Command(vec!["cargo".into(), "test".into()]))
            .titled("コマンドを実行");
        ask(actor, &run, command).await?;

        let card = |operation: &str| {
            actor
                .approvals
                .cards()
                .find(|card| card.operation == operation)
                .with_context(|| format!("a card for {operation}"))
        };
        let motion = card("body.motion")?;
        assert_eq!(
            motion.scope,
            Some(w::approval::Scope::TurnId("turn-1".into())),
            "a dialogue turn's card grants only the turn"
        );
        assert_eq!(motion.risk.as_known(), Some(w::ApprovalRisk::Change));
        let command = card("work.shell")?;
        assert_eq!(
            command.scope,
            Some(w::approval::Scope::RunId("run".into())),
            "a work run is not a dialogue turn"
        );
        assert_eq!(command.risk.as_known(), Some(w::ApprovalRisk::Command));
        assert_eq!(command.subjects, ["cargo test"]);
        assert_eq!(command.title, "コマンドを実行");
        Ok(())
    }
}
