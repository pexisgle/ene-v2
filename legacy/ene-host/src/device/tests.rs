use super::{calls, link::next_number, *};
use crate::{
    approval::{Operation, always_rule, ask, evaluate},
    configuration::policy_rules,
    testing::{TestActor, activate, add_companion, connect, refusal, turn},
};
use ene_core::policy::{Gate, PermissionIntent, Risk, Subject};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use w::device_message::Payload as Said;

type Inbox = mpsc::UnboundedReceiver<w::HostMessage>;

/// `laptop` says hello. Answers the number of its connection, and what the host
/// sends over it.
async fn greet(actor: &mut Actor, greeting: w::DeviceHello) -> Result<(u64, Inbox)> {
    let (sender, inbox) = mpsc::unbounded_channel();
    let number = next_number();
    let greeting = w::DeviceHello {
        id: "laptop".into(),
        ..greeting
    };
    hello(actor, number, sender, greeting).await?;
    Ok((number, inbox))
}

/// `laptop` says hello with `capabilities`.
async fn join(actor: &mut Actor, capabilities: Vec<w::Capability>) -> Result<(u64, Inbox)> {
    let greeting = w::DeviceHello {
        capabilities,
        ..Default::default()
    };
    greet(actor, greeting).await
}

/// A host nothing runs whose `ene` landed on `laptop`, which may read and gesture.
async fn laptop() -> Result<(TestActor, u64, Inbox)> {
    let mut actor = TestActor::new().await?;
    let usual = vec![capability("work.read"), gesture()];
    let (number, inbox) = connect(&mut actor, "laptop", usual).await?;
    Ok((actor, number, inbox))
}

/// The laptop comes back as it was, still running `unfinished`.
async fn rejoin(actor: &mut Actor, unfinished: &[&str]) -> Result<(u64, Inbox)> {
    let greeting = w::DeviceHello {
        capabilities: vec![capability("work.read"), gesture()],
        unfinished: unfinished.iter().map(|&id| id.into()).collect(),
        ..Default::default()
    };
    greet(actor, greeting).await
}

fn capability(name: &str) -> w::Capability {
    w::Capability {
        name: name.into(),
        schema_json: json!({"type": "object"}).to_string(),
        read_only: true,
        ..Default::default()
    }
}

/// A gesture means nothing once its moment has passed.
fn gesture() -> w::Capability {
    w::Capability {
        immediate: true,
        ..capability("body.motion")
    }
}

/// What a device perceives by itself is granted like any other capability, and is
/// no tool.
fn sense() -> w::Capability {
    w::Capability {
        sense: true,
        ..capability("eye.sense")
    }
}

/// A capability that changes something, and says what its `argument` holds.
fn holding(name: &str, argument: &str, kind: w::SubjectKind) -> w::Capability {
    w::Capability {
        schema_json: json!({
            "type": "object",
            "properties": {argument: {"type": "string"}},
        })
        .to_string(),
        subjects: vec![subject(argument, kind)],
        read_only: false,
        ..capability(name)
    }
}

fn subject(argument: &str, kind: w::SubjectKind) -> w::CapabilitySubject {
    w::CapabilitySubject {
        argument: argument.into(),
        kind: kind.into(),
        ..Default::default()
    }
}

/// The tool of the plugin `plugin.foo`.
const CLICK: &str = "plugin.foo.click";

/// That tool as the client declares it: with the plugin's revision in its schema,
/// so that a rewritten plugin declares another tool, and in the group that one
/// switch grants.
fn click(revision: &str) -> w::Capability {
    w::Capability {
        group: "plugin.foo".into(),
        schema_json: json!({
            "type": "object",
            "$comment": revision,
            "properties": {"path": {"type": "string"}},
        })
        .to_string(),
        ..holding(CLICK, "path", w::SubjectKind::Path)
    }
}

/// Whether the laptop offers `capability` to the companion on it.
fn offers(actor: &Actor, capability: &str) -> bool {
    actor.devices["laptop"].offers(capability)
}

/// Switches a capability of the laptop, or a group of them, on or off.
async fn switch(actor: &mut Actor, name: &str, granted: bool) -> Result<w::Device> {
    let grant = w::CapabilityGrant {
        device_id: "laptop".into(),
        name: name.into(),
        granted,
        ..Default::default()
    };
    grants::set(actor, grant).await
}

/// The person answers "always allow" to a call of the laptop's `capability`.
async fn allow(actor: &mut Actor, capability: &str) -> Result<()> {
    let call = PermissionIntent::new("device/laptop", capability, Map::new())?;
    actor.put_rule(always_rule(&call)?).await?;
    Ok(())
}

/// The gate a call of the laptop's `capability` meets.
async fn gate(actor: &Actor, capability: &str) -> Result<Gate> {
    let call = PermissionIntent::new("device/laptop", capability, Map::new())?;
    let (policy, rules) = policy_rules(&mut *actor.db.acquire().await?).await?;
    Ok(evaluate(&call, &policy, &rules))
}

/// Offers a call of `capability` to the device. Answers its id, and what comes of
/// it.
async fn offer(
    actor: &mut Actor,
    capability: &str,
) -> Result<(String, oneshot::Receiver<w::OperationResult>)> {
    let run = actor.test_run("ene");
    let action = calls::prepare(actor, &run, capability, Map::new())?;
    calls::offer(actor, &run, &action)
}

/// Starts an offered operation as the device `device`.
fn claim(actor: &mut Actor, device: &str, id: &str) -> Result<()> {
    actor.operations.claim(&actor.devices, device, id)
}

fn finished(id: &str) -> w::OperationResult {
    w::OperationResult {
        id: id.into(),
        outcome: w::Outcome::Completed.into(),
        ..Default::default()
    }
}

/// What the host told the device to do since the last look, and about which
/// operation.
fn told(inbox: &mut Inbox) -> Vec<(&'static str, String)> {
    std::iter::from_fn(|| inbox.try_recv().ok())
        .filter_map(|message| match message.payload? {
            Send::Operation(operation) => Some(("operation", operation.id)),
            Send::Start(id) => Some(("start", id.id)),
            Send::Cancel(id) => Some(("cancel", id.id)),
            Send::Watch(_) | Send::Ping(_) => None,
        })
        .collect()
}

/// The watches the device was sent last.
fn watches(inbox: &mut Inbox) -> Vec<w::WatchRule> {
    std::iter::from_fn(|| inbox.try_recv().ok())
        .filter_map(|message| match message.payload? {
            Send::Watch(rules) => Some(rules.rules),
            _ => None,
        })
        .last()
        .unwrap_or_default()
}

#[tokio::test]
async fn an_operation_waits_for_its_start_and_never_runs_twice_across_reconnects() -> Result<()> {
    let (mut actor, number, mut inbox) = laptop().await?;
    let (id, answer) = offer(&mut actor, "work.read").await?;
    assert_eq!(told(&mut inbox), [("operation", id.clone())]);
    // The device never saw the offer, so the next connection gets it again.
    disconnect(&mut actor, "laptop", number);
    let (number, mut inbox) = rejoin(&mut actor, &[]).await?;
    assert_eq!(told(&mut inbox), [("operation", id.clone())]);
    // One start only, recorded before the device hears it.
    claim(&mut actor, "laptop", &id)?;
    assert_eq!(told(&mut inbox), [("start", id.clone())]);
    assert!(claim(&mut actor, "laptop", &id).is_err());
    // Running on the device across a drop: neither offered nor started again.
    disconnect(&mut actor, "laptop", number);
    let (_, mut later) = rejoin(&mut actor, &[&id]).await?;
    assert_eq!(told(&mut inbox), []);
    assert_eq!(told(&mut later), []);
    actor.operations.finish("laptop", finished(&id))?;
    assert_eq!(answer.await?.outcome, w::Outcome::Completed);
    Ok(())
}

/// The person allowed one declared call: one with what the device does not
/// declare is another.
#[tokio::test]
async fn a_call_that_is_not_the_one_allowed_is_never_sent() -> Result<()> {
    let (mut actor, _, mut inbox) = laptop().await?;
    let run = actor.test_run("ene");
    let call = calls::prepare(&actor, &run, "work.read", Map::new())?;
    let other = call.clone().subject(Subject::Path("elsewhere".into()));
    assert!(calls::offer(&mut actor, &run, &other).is_err());
    assert_eq!(told(&mut inbox), []);
    calls::offer(&mut actor, &run, &call)?;
    assert_eq!(told(&mut inbox).len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_call_of_an_ended_run_or_another_activation_raises_no_card() -> Result<()> {
    let (mut actor, ..) = laptop().await?;
    let live = actor.test_run("ene");
    let call = calls::prepare(&actor, &live, "work.read", Map::new())?;
    assert!(ask(&mut actor, &live, call.clone()).await.is_ok());
    let cancel = actor.host.shutdown.child_token();
    let ended = Operation::run("ene", "ended", String::new(), cancel);
    ended.cancel.cancel();
    assert!(ask(&mut actor, &ended, call.clone()).await.is_err());
    let generation = actor.activations["ene"].generation;
    let other = call.on_device("laptop", generation + 1);
    assert!(ask(&mut actor, &live, other).await.is_err());
    Ok(())
}

/// A dialogue turn calls only what its device offers the dialogue: the same
/// capability, declared again without that mark between the offer and the
/// dispatch, is refused.
#[tokio::test]
async fn a_turn_calls_nothing_its_device_stopped_offering_it() -> Result<()> {
    let mut actor = TestActor::new().await?;
    let offered = w::Capability {
        dialogue: true,
        ..capability("work.read")
    };
    connect(&mut actor, "laptop", vec![offered]).await?;
    let turn = turn(&mut actor, "ene", "turn");
    let call = calls::prepare(&actor, &turn, "work.read", Map::new())?;
    join(&mut actor, vec![capability("work.read")]).await?;
    assert_eq!(
        refusal(calls::offer(&mut actor, &turn, &call)),
        "capability is not offered to the dialogue"
    );
    Ok(())
}

#[tokio::test]
async fn a_running_operation_the_device_lost_is_uncertain() -> Result<()> {
    let (mut actor, number, _inbox) = laptop().await?;
    let (id, answer) = offer(&mut actor, "work.read").await?;
    claim(&mut actor, "laptop", &id)?;
    disconnect(&mut actor, "laptop", number);
    let (_, mut inbox) = rejoin(&mut actor, &["stale"]).await?;
    // Whatever the device still runs that the host forgot is stopped.
    assert_eq!(told(&mut inbox), [("cancel", "stale".to_owned())]);
    assert_eq!(answer.await?.outcome, w::Outcome::Unknown);
    Ok(())
}

#[tokio::test]
async fn another_devices_claim_or_result_is_refused() -> Result<()> {
    let (mut actor, ..) = laptop().await?;
    let (id, answer) = offer(&mut actor, "work.read").await?;
    connect(&mut actor, "phone", vec![capability("work.read")]).await?;
    assert_eq!(actor.activations["ene"].device_id, "laptop");
    assert!(claim(&mut actor, "phone", &id).is_err());
    claim(&mut actor, "laptop", &id)?;
    // The phone coming back loses nothing the laptop runs.
    connect(&mut actor, "phone", vec![capability("work.read")]).await?;
    assert!(actor.operations.finish("phone", finished(&id)).is_err());
    actor.operations.finish("laptop", finished(&id))?;
    assert_eq!(answer.await?.outcome, w::Outcome::Completed);
    Ok(())
}

#[tokio::test]
async fn a_device_away_past_the_grace_ends_its_operations() -> Result<()> {
    let (mut actor, number, _inbox) = laptop().await?;
    let (_, mut unstarted) = offer(&mut actor, "work.read").await?;
    let (running, mut started) = offer(&mut actor, "work.read").await?;
    claim(&mut actor, "laptop", &running)?;
    disconnect(&mut actor, "laptop", number);
    // A short drop changes nothing.
    expire(&mut actor).await?;
    assert_eq!(actor.operations.ids().len(), 2);
    let laptop = actor.devices.get_mut("laptop").context("the laptop")?;
    laptop.offline = Instant::now().checked_sub(GRACE).context("clock")?;
    expire(&mut actor).await?;
    assert_eq!(actor.operations.ids(), Vec::<String>::new());
    assert!(!actor.devices.contains_key("laptop"));
    // Nothing started did nothing; a started call may have changed something.
    assert_eq!(unstarted.try_recv()?.outcome, w::Outcome::Failed);
    assert_eq!(started.try_recv()?.outcome, w::Outcome::Unknown);
    Ok(())
}

#[tokio::test]
async fn a_gesture_ends_with_the_connection() -> Result<()> {
    let (mut actor, number, mut inbox) = laptop().await?;
    let (_, answer) = offer(&mut actor, "body.motion").await?;
    assert_eq!(told(&mut inbox).len(), 1);
    disconnect(&mut actor, "laptop", number);
    assert_eq!(answer.await?.outcome, w::Outcome::Failed);
    // A gesture is never queued for a device that is away.
    assert!(offer(&mut actor, "body.motion").await.is_err());
    Ok(())
}

#[tokio::test]
async fn an_old_connection_never_disturbs_a_newer_one() -> Result<()> {
    let (mut actor, old, _inbox) = laptop().await?;
    let (newer, _inbox) = rejoin(&mut actor, &[]).await?;
    disconnect(&mut actor, "laptop", old);
    assert!(actor.devices["laptop"].connected());
    let greeting = w::DeviceHello {
        id: "laptop".into(),
        ..Default::default()
    };
    let (sender, _stale) = mpsc::unbounded_channel();
    for late in [Said::Hello(greeting.into()), Said::Ping(Box::default())] {
        let message = w::DeviceMessage {
            payload: Some(late),
            ..Default::default()
        };
        let named = Some("laptop".into());
        let taken = receive(&mut actor, old, sender.clone(), named, message).await;
        assert!(taken.is_err());
    }
    disconnect(&mut actor, "laptop", newer);
    assert!(!actor.devices["laptop"].connected());
    Ok(())
}

#[tokio::test]
async fn a_report_needs_the_eye_but_a_touch_does_not() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    join(actor, vec![capability("work.read")]).await?;
    let report = w::Perception {
        observation: "an editor".into(),
        ..Default::default()
    };
    let reported = perception::perception(actor, "laptop", report).await;
    assert!(reported.is_err());
    let touch = w::Touch {
        companion_id: "ene".into(),
        region: "head".into(),
        ..Default::default()
    };
    perception::touch(actor, "laptop", &touch).await
}

#[tokio::test]
async fn each_companion_keeps_its_own_watches_and_one_judges_a_report() -> Result<()> {
    let watch = |target: &str, enabled: bool| -> Result<perception::WatchCall> {
        Ok(serde_json::from_value(json!({
            "target_pattern": target,
            "match_kind": "title",
            "notify_on": "focus",
            "enabled": enabled,
        }))?)
    };
    let actor = &mut TestActor::new().await?;
    add_companion(actor, "other").await?;
    // Both companions had no device, so both come along.
    let (_, mut inbox) = connect(actor, "laptop", vec![sense()]).await?;
    assert_eq!(actor.activations["other"].device_id, "laptop");
    perception::watch(actor, "ene", watch("Mail", true)?).await?;
    // The same watch twice is one watch.
    for _ in 0..2 {
        perception::watch(actor, "other", watch("Calendar", true)?).await?;
    }
    let rules = watches(&mut inbox);
    assert_eq!(rules.len(), 2);
    let mail = rules.iter().find(|rule| rule.target_pattern == "Mail");
    let mail = mail.context("the mail watch")?.id.clone();
    // A report that fired a watch goes to its owner alone, and any other to the
    // companion talked to last.
    actor
        .conversations
        .talked
        .insert("other".into(), Instant::now());
    assert_eq!(perception::judges(actor, "laptop", &[mail]).await?, ["ene"]);
    assert_eq!(perception::judges(actor, "laptop", &[]).await?, ["other"]);
    // A watch switched off leaves the device's list.
    perception::watch(actor, "other", watch("Calendar", false)?).await?;
    assert_eq!(watches(&mut inbox).len(), 1);
    Ok(())
}

/// A companion the person put away is on no device, and no device that connects
/// takes it up until it is called back.
#[tokio::test]
async fn a_companion_put_away_stays_away_until_it_is_called() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    connect(actor, "laptop", vec![sense()]).await?;
    assert_eq!(actor.activations["ene"].device_id, "laptop");
    activate(actor, "ene", "").await?;
    assert_eq!(actor.on_device("laptop").count(), 0);
    connect(actor, "laptop", vec![sense()]).await?;
    connect(actor, "phone", vec![sense()]).await?;
    assert_eq!(actor.activations["ene"].device_id, "");
    assert!(!senses(actor, "ene"));
    activate(actor, "ene", "phone").await?;
    assert_eq!(actor.on_device("phone").collect::<Vec<_>>(), ["ene"]);
    Ok(())
}

/// What a person allowed is bound to the declaration it was allowed for: the same
/// one again keeps it, and whatever changed in it, the person is asked anew.
#[tokio::test]
async fn a_changed_declaration_is_allowed_again() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let own = |revision: &str| w::Capability {
        schema_json: json!({"type": "object", "$comment": revision}).to_string(),
        ..capability("work.read")
    };
    let mut commanding = click("1");
    commanding.subjects = vec![subject("path", w::SubjectKind::Command)];
    let mut reading = click("1");
    reading.read_only = true;
    let mut alone = click("1");
    alone.group.clear();
    for (what, changed) in [
        ("revision", click("2")),
        ("subject", commanding),
        ("read_only", reading),
        ("group", alone),
    ] {
        join(actor, vec![click("1"), own("1")]).await?;
        allow(actor, CLICK).await?;
        switch(actor, "plugin.foo", true).await?;
        switch(actor, "work.read", true).await?;
        let revision = actor.approvals.revision();
        join(actor, vec![click("1"), own("1")]).await?;
        assert_eq!(gate(actor, CLICK).await?, Gate::Allow);
        assert_eq!(actor.approvals.revision(), revision);
        assert!(offers(actor, CLICK));

        join(actor, vec![changed, own(what)]).await?;
        assert_eq!(gate(actor, CLICK).await?, Gate::Ask, "{what}");
        assert!(actor.approvals.revision() > revision, "{what}");
        assert!(!offers(actor, CLICK), "{what}");
        // The device's own capability has a switch of its own, which stays.
        assert!(offers(actor, "work.read"), "{what}");
    }
    Ok(())
}

/// A desktop says hello before its plugins run, and again when one stops or comes
/// back: a tool that is away for a while was never another tool, even when the
/// host started anew meanwhile. One that comes back rewritten is.
#[tokio::test]
async fn a_capability_that_comes_back_unchanged_keeps_what_it_was_allowed() -> Result<()> {
    let mut actor = TestActor::new().await?;
    join(&mut actor, vec![click("1")]).await?;
    switch(&mut actor, "plugin.foo", true).await?;
    allow(&mut actor, CLICK).await?;
    for (back, expected) in [(click("1"), Gate::Allow), (click("2"), Gate::Ask)] {
        join(&mut actor, Vec::new()).await?;
        assert!(!offers(&actor, CLICK));
        actor = actor.restart().await?;
        join(&mut actor, Vec::new()).await?;
        join(&mut actor, vec![back]).await?;
        assert_eq!(gate(&actor, CLICK).await?, expected);
        assert_eq!(offers(&actor, CLICK), expected == Gate::Allow);
    }
    Ok(())
}

#[tokio::test]
async fn a_redeclared_capability_stops_the_call_it_had_not_started() -> Result<()> {
    let (mut actor, ..) = laptop().await?;
    let (id, answer) = offer(&mut actor, "work.read").await?;
    let changed = holding("work.read", "path", w::SubjectKind::Path);
    let (_, mut inbox) = join(&mut actor, vec![changed]).await?;
    assert_eq!(told(&mut inbox), [("cancel", id.clone())]);
    let answer = answer.await?;
    assert_eq!(answer.outcome, w::Outcome::Failed);
    assert!(answer.result_json.contains("capability changed"));
    assert!(claim(&mut actor, "laptop", &id).is_err());
    Ok(())
}

/// A default is a default: the next start's list decides again, not what the
/// first one heard.
#[tokio::test]
async fn a_device_grant_default_is_read_again_by_the_next_start() -> Result<()> {
    let mut actor = TestActor::new().await?;
    for [granted, other] in [["work.read", "body.motion"], ["body.motion", "work.read"]] {
        actor.grants.names = vec![granted.into()];
        join(&mut actor, vec![capability(granted), capability(other)]).await?;
        assert!(offers(&actor, granted));
        assert!(!offers(&actor, other));
        actor = actor.restart().await?;
    }
    Ok(())
}

#[tokio::test]
async fn one_grant_covers_every_tool_of_a_group() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let tools = ["plugin.party.spin", "plugin.party.wave"];
    let party = tools.map(|name| w::Capability {
        group: "plugin.party".into(),
        ..capability(name)
    });
    join(actor, party.into()).await?;
    assert!(switch(actor, tools[0], true).await.is_err());
    let device = switch(actor, "plugin.party", true).await?;
    assert!(device.capabilities.iter().all(|tool| tool.granted));
    assert!(tools.iter().all(|tool| offers(actor, tool)));
    Ok(())
}

/// A card names a call and a device as a person knows them, and leaves out what
/// nobody named rather than showing an identifier.
#[tokio::test]
async fn a_device_call_is_titled_and_labelled_as_a_person_knows_them() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let moving = w::Capability {
        description: "からだを動かす".into(),
        ..capability("body.motion")
    };
    let greeting = w::DeviceHello {
        label: "リビングの端末".into(),
        capabilities: vec![moving, capability("work.read")],
        ..Default::default()
    };
    greet(actor, greeting).await?;
    let run = actor.test_run("ene");
    for (name, title) in [("body.motion", "からだを動かす"), ("work.read", "")] {
        switch(actor, name, true).await?;
        let call = calls::prepare(actor, &run, name, Map::new())?;
        assert_eq!(call.receiver(), "device/laptop");
        assert_eq!(call.title(), title);
        assert_eq!(call.receiver_label(), "リビングの端末");
    }
    Ok(())
}

/// A call carries what its device declared of its arguments, which is what rules
/// match and what a person approves.
#[tokio::test]
async fn a_call_carries_the_subjects_its_device_declared() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let shell = w::Capability {
        read_only: true,
        ..holding("work.shell", "command", w::SubjectKind::Command)
    };
    let write = holding("work.write", "path", w::SubjectKind::Path);
    connect(actor, "laptop", vec![shell, write, sense()]).await?;
    let run = actor.test_run("ene");
    let call = |name: &str, arguments: Value| {
        calls::prepare(actor, &run, name, serde_json::from_value(arguments)?)
    };
    let command = call("work.shell", json!({"command": "ls"}))?;
    assert_eq!(command.subjects(), [Subject::Command(vec!["ls".into()])]);
    // A command is a command, whatever the device declared of its tool.
    assert_eq!(command.risk(), Risk::Command);
    let written = call("work.write", json!({"path": ".env"}))?;
    assert_eq!(written.subjects(), [Subject::Path(".env".into())]);
    assert_eq!(call("work.write", json!({}))?.subjects(), []);
    for (name, arguments) in [
        // Approved as a plain call, a command nobody named could run anything.
        ("work.shell", json!({})),
        ("work.shell", json!({"command": 3})),
        ("work.unknown", json!({})),
        ("eye.sense", json!({})),
    ] {
        assert!(call(name, arguments.clone()).is_err(), "{name} {arguments}");
    }
    Ok(())
}

#[test]
fn a_capability_declares_subjects_its_schema_has_and_the_host_knows() {
    let accepted = |subjects: Vec<w::CapabilitySubject>| {
        let declared = w::Capability {
            subjects,
            ..holding("work.write", "path", w::SubjectKind::Path)
        };
        grants::accept("laptop", &[declared]).is_ok()
    };
    let path = subject("path", w::SubjectKind::Path);
    assert!(accepted(vec![path.clone()]));
    let unknown = w::CapabilitySubject {
        kind: 9.into(),
        ..path.clone()
    };
    for refused in [
        vec![unknown],
        vec![subject("path", w::SubjectKind::Unspecified)],
        vec![subject("command", w::SubjectKind::Command)],
        vec![subject("", w::SubjectKind::Path)],
        vec![path; 9],
    ] {
        assert!(!accepted(refused.clone()), "{refused:?}");
    }
}

/// The desktop that started the host may use what it declares, but no plugin's
/// tool and no command. What the person switched outranks that, here and after a
/// restart.
#[tokio::test]
async fn a_managed_default_covers_what_it_may_and_a_decision_outranks_it() -> Result<()> {
    let default = |capability| w::Capability {
        default_granted: true,
        ..capability
    };
    let shell = holding("work.shell", "command", w::SubjectKind::Command);
    let declared = [gesture(), capability("work.read"), click("1"), shell].map(default);
    let mut actor = TestActor::new().await?;
    actor.grants.desktop = Some(ClientId::try_from("laptop".to_owned())?);
    join(&mut actor, declared.to_vec()).await?;
    assert!(offers(&actor, "body.motion") && offers(&actor, "work.read"));
    assert!(!offers(&actor, CLICK) && !offers(&actor, "work.shell"));

    switch(&mut actor, "work.read", false).await?;
    actor = actor.restart().await?;
    actor.grants.desktop = Some(ClientId::try_from("laptop".to_owned())?);
    let mut later = declared.to_vec();
    later.push(default(sense()));
    join(&mut actor, later).await?;
    assert!(offers(&actor, "body.motion") && offers(&actor, "eye.sense"));
    assert!(!offers(&actor, "work.read"));
    Ok(())
}
