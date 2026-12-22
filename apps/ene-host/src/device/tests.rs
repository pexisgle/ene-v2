use super::*;
use crate::testing::{TestActor, operation};
use ene_core::policy::Gate;
use std::collections::BTreeMap;

type Inbox = mpsc::UnboundedReceiver<w::HostMessage>;
type Answer = oneshot::Receiver<w::OperationResult>;

/// `laptop` says hello with `capabilities`.
async fn join(actor: &mut Actor, capabilities: Vec<w::Capability>) -> Result<()> {
    let (sender, _inbox) = mpsc::unbounded_channel();
    let greeting = w::DeviceHello {
        id: "laptop".into(),
        capabilities,
        ..Default::default()
    };
    hello(actor, next_number(), sender, greeting).await?;
    Ok(())
}

/// A host nothing runs whose `ene` landed on `laptop`, which offers a work read
/// and a gesture, both allowed the way a person's "always allow" allows them.
async fn laptop() -> Result<(TestActor, Inbox)> {
    let mut actor = TestActor::new().await?;
    let offered = vec![capability("work.read"), capability("body.motion")];
    let (_, inbox) = connect(&mut actor, "laptop", offered).await?;
    for name in ["work.read", "body.motion"] {
        allow(&mut actor, name).await?;
    }
    Ok((actor, inbox))
}

/// The number of the connection the laptop is reachable on.
fn connection(actor: &Actor) -> Result<u64> {
    let link = actor.devices["laptop"]
        .link
        .as_ref()
        .context("a connection")?;
    Ok(link.number)
}

/// Offers the allowed call of `capability` to the device.
async fn offer(actor: &mut Actor, capability: &str) -> Result<(String, Answer)> {
    let action = prepare_device(actor, "ene", capability, Map::new())?;
    let run = operation(&actor.host, "");
    dispatch(actor, &run, &action).await
}

/// A plugin tool as the client declares it: the revision it rides in its schema,
/// so a rewritten plugin declares a different one, and the group one switch
/// grants.
fn plugin(revision: &str, kind: w::SubjectKind, read_only: bool, group: &str) -> w::Capability {
    w::Capability {
        group: group.into(),
        read_only,
        schema_json: json!({
            "type": "object",
            "$comment": revision,
            "properties": {"path": {"type": "string"}},
        })
        .to_string(),
        ..holding(&format!("{group}.click"), "path", kind)
    }
}

/// The standing allow a person's "always allow" gives a call of the laptop.
async fn allow(actor: &mut Actor, capability: &str) -> Result<()> {
    let action = PermissionIntent::new("device/laptop", capability, Map::new())?;
    let mut rule = crate::approval::always_rule(&action)?;
    rule.revision = actor
        .settings()
        .await?
        .rules
        .iter()
        .find(|saved| saved.id == rule.id)
        .map_or(0, |saved| saved.revision);
    actor.put_rule(rule).await?;
    Ok(())
}

/// One switch of the person's for the laptop's capabilities.
fn grant_of(name: &str, granted: bool) -> w::CapabilityGrant {
    w::CapabilityGrant {
        device_id: "laptop".into(),
        name: name.into(),
        granted,
        ..Default::default()
    }
}

async fn grant(actor: &mut Actor, name: &str) -> Result<()> {
    grants::set(actor, grant_of(name, true)).await?;
    Ok(())
}

/// The gate a call on the laptop's `capability` meets with the saved rules.
async fn asked(actor: &mut Actor, capability: &str) -> Result<Gate> {
    let action = PermissionIntent::new("device/laptop", capability, Map::new())?;
    let (policy, rules) =
        crate::configuration::policy_rules(&mut *actor.db.acquire().await?).await?;
    Ok(crate::approval::evaluate(&action, &policy, &rules))
}

fn capability(name: &str) -> w::Capability {
    w::Capability {
        name: name.into(),
        schema_json: json!({"type": "object"}).to_string(),
        read_only: true,
        // A gesture means nothing once its moment has passed.
        immediate: name.starts_with("body."),
        ..Default::default()
    }
}

/// A capability the client declares again with another schema.
fn revised(name: &str, revision: &str) -> w::Capability {
    w::Capability {
        schema_json: json!({"type": "object", "$comment": revision}).to_string(),
        ..capability(name)
    }
}

/// What a device that perceives by itself declares: a sense, which is granted
/// like any other capability but is no tool.
fn sense() -> w::Capability {
    w::Capability {
        sense: true,
        ..capability("eye.sense")
    }
}

/// What the desktop of a host it started declares it may use.
fn by_default(capability: w::Capability) -> w::Capability {
    w::Capability {
        default_granted: true,
        ..capability
    }
}

/// One window watch, as the `watch` work tool sets it.
fn rule(target: &str, notify_on: &str, enabled: bool) -> perception::Watch {
    serde_json::from_value(json!({
        "target_pattern": target,
        "match_kind": "title",
        "notify_on": notify_on,
        "enabled": enabled,
    }))
    .expect("a watch rule")
}

/// What reached the device, past watch lists and pings.
fn sent(inbox: &mut Inbox) -> Vec<Send> {
    let mut payloads = Vec::new();
    while let Ok(message) = inbox.try_recv() {
        match message.payload {
            Some(Send::Watch(_) | Send::Ping(_)) | None => {}
            Some(payload) => payloads.push(payload),
        }
    }
    payloads
}

/// The watch list the device was sent last.
fn watches(inbox: &mut Inbox) -> Vec<w::WatchRule> {
    let mut latest = Vec::new();
    while let Ok(message) = inbox.try_recv() {
        if let Some(Send::Watch(rules)) = message.payload {
            latest = rules.rules;
        }
    }
    latest
}

fn ids(payloads: &[Send]) -> Vec<(&'static str, String)> {
    payloads
        .iter()
        .map(|payload| match payload {
            Send::Operation(operation) => ("operation", operation.id.clone()),
            Send::Start(id) => ("start", id.id.clone()),
            Send::Cancel(id) => ("cancel", id.id.clone()),
            Send::Watch(_) | Send::Ping(_) => ("other", String::new()),
        })
        .collect()
}

/// A device connection after the first: same id, a newer number.
async fn rejoin(actor: &mut Actor, unfinished: &[&str]) -> Result<(u64, Inbox)> {
    let (sender, inbox) = mpsc::unbounded_channel();
    let number = next_number();
    let greeting = w::DeviceHello {
        id: "laptop".into(),
        capabilities: vec![capability("work.read"), capability("body.motion")],
        unfinished: unfinished.iter().map(|id| (*id).to_owned()).collect(),
        ..Default::default()
    };
    self::hello(actor, number, sender, greeting).await?;
    Ok((number, inbox))
}

fn finished(id: &str) -> w::OperationResult {
    w::OperationResult {
        id: id.into(),
        outcome: w::Outcome::Completed.into(),
        result_json: r#"{"text":"notes"}"#.into(),
        ..Default::default()
    }
}

/// A capability that declares what its arguments act on, as a client does: its
/// schema names the arguments a call carries, and its subjects say what each one
/// holds. Nothing is inferred from either name on the host.
fn declaring(
    name: &str,
    properties: &[&str],
    subjects: &[(&str, w::SubjectKind)],
) -> w::Capability {
    let mut schema = json!({"type": "object", "properties": {}});
    for property in properties {
        schema["properties"][*property] = json!({"type": "string"});
    }
    w::Capability {
        schema_json: schema.to_string(),
        subjects: subjects
            .iter()
            .map(|(argument, kind)| w::CapabilitySubject {
                argument: (*argument).into(),
                kind: (*kind).into(),
                ..Default::default()
            })
            .collect(),
        read_only: false,
        ..capability(name)
    }
}

/// A capability declaring what one argument of its schema holds.
fn holding(name: &str, argument: &str, kind: w::SubjectKind) -> w::Capability {
    declaring(name, &[argument], &[(argument, kind)])
}

/// The policy a person who changed nothing keeps.
fn standard() -> w::Policy {
    w::Policy {
        mode: w::ApprovalMode::Standard.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn an_operation_waits_for_its_start_and_never_runs_twice_across_reconnects() -> Result<()> {
    let (mut actor, mut inbox) = laptop().await?;
    let run = operation(&actor.host, "");
    // A call carrying what the device does not declare is not the one prepared.
    let declared = prepare_device(&actor, "ene", "work.read", Map::new())?;
    let unbound = declared.subject(Subject::Path("elsewhere".into()));
    assert!(dispatch(&mut actor, &run, &unbound).await.is_err());
    assert_eq!(sent(&mut inbox).len(), 0);
    let (id, answer) = offer(&mut actor, "work.read").await?;
    assert_eq!(ids(&sent(&mut inbox)), [("operation", id.clone())]);
    // The device never saw the offer, so the next connection gets it again.
    let number = connection(&actor)?;
    disconnect(&mut actor, "laptop", number);
    let (number, mut again) = rejoin(&mut actor, &[]).await?;
    assert_eq!(ids(&sent(&mut again)), [("operation", id.clone())]);
    // One start only, recorded before the device hears it.
    claim(&mut actor, "laptop", &id)?;
    assert_eq!(ids(&sent(&mut again)), [("start", id.clone())]);
    assert!(claim(&mut actor, "laptop", &id).is_err());
    // Running on the device across a drop: neither offered nor started again.
    disconnect(&mut actor, "laptop", number);
    let (_, mut later) = rejoin(&mut actor, &[&id]).await?;
    assert_eq!(sent(&mut again).len(), 0);
    assert_eq!(sent(&mut later).len(), 0);
    result(&mut actor, "laptop", finished(&id))?;
    assert_eq!(answer.await?.outcome, w::Outcome::Completed);
    Ok(())
}

#[tokio::test]
async fn a_call_of_an_ended_run_or_another_activation_raises_no_card() -> Result<()> {
    use crate::approval::ask;
    let (mut actor, _inbox) = laptop().await?;
    let call = prepare_device(&actor, "ene", "work.read", Map::new())?;
    let live = operation(&actor.host, "");
    assert!(ask(&mut actor, &live, call.clone()).await.is_ok());
    let ended = operation(&actor.host, "ended");
    assert!(ask(&mut actor, &ended, call.clone()).await.is_err());
    let generation = actor.activations["ene"].generation;
    let other = call.on_device("laptop", generation + 1);
    assert!(ask(&mut actor, &live, other).await.is_err());
    Ok(())
}

#[tokio::test]
async fn a_running_operation_the_device_lost_is_uncertain() -> Result<()> {
    let (mut actor, _inbox) = laptop().await?;
    let (id, answer) = offer(&mut actor, "work.read").await?;
    let number = connection(&actor)?;
    claim(&mut actor, "laptop", &id)?;
    disconnect(&mut actor, "laptop", number);
    let (_, mut inbox) = rejoin(&mut actor, &["stale"]).await?;
    // Whatever the device still runs that the host forgot is stopped.
    assert_eq!(ids(&sent(&mut inbox)), [("cancel", "stale".to_owned())]);
    assert_eq!(answer.await?.outcome, w::Outcome::Unknown);
    Ok(())
}

#[tokio::test]
async fn another_devices_claim_or_result_is_refused() -> Result<()> {
    let (mut actor, _inbox) = laptop().await?;
    let (id, answer) = offer(&mut actor, "work.read").await?;
    connect(&mut actor, "phone", vec![capability("work.read")]).await?;
    assert_eq!(actor.activations["ene"].device_id, "laptop");
    assert!(claim(&mut actor, "phone", &id).is_err());
    claim(&mut actor, "laptop", &id)?;
    // The phone coming back loses nothing the laptop runs.
    connect(&mut actor, "phone", vec![capability("work.read")]).await?;
    assert!(result(&mut actor, "phone", finished(&id)).is_err());
    result(&mut actor, "laptop", finished(&id))?;
    assert_eq!(answer.await?.outcome, w::Outcome::Completed);
    Ok(())
}

#[tokio::test]
async fn a_device_away_past_the_grace_ends_its_operations() -> Result<()> {
    let (mut actor, _inbox) = laptop().await?;
    let (waiting, mut unstarted) = offer(&mut actor, "work.read").await?;
    let (running, mut started) = offer(&mut actor, "work.read").await?;
    let number = connection(&actor)?;
    claim(&mut actor, "laptop", &running)?;
    disconnect(&mut actor, "laptop", number);
    // A short drop changes nothing.
    expire(&mut actor).await?;
    assert_eq!(actor.device_ops.len(), 2);
    actor.devices.get_mut("laptop").context("device")?.offline =
        Instant::now().checked_sub(GRACE).context("clock")?;
    expire(&mut actor).await?;
    assert!(actor.device_ops.is_empty());
    assert!(!actor.devices.contains_key("laptop"));
    assert!(!actor.device_ops.contains_key(&waiting));
    // Nothing started did nothing; a started call may have changed something.
    assert_eq!(unstarted.try_recv()?.outcome, w::Outcome::Failed);
    assert_eq!(started.try_recv()?.outcome, w::Outcome::Unknown);
    Ok(())
}

#[tokio::test]
async fn a_gesture_ends_with_the_connection() -> Result<()> {
    let (mut actor, mut inbox) = laptop().await?;
    let (_, answer) = offer(&mut actor, "body.motion").await?;
    assert_eq!(ids(&sent(&mut inbox)).len(), 1);
    let number = connection(&actor)?;
    disconnect(&mut actor, "laptop", number);
    assert_eq!(answer.await?.outcome, w::Outcome::Failed);
    // A gesture is never queued for a device that is away.
    assert!(offer(&mut actor, "body.motion").await.is_err());
    Ok(())
}

#[tokio::test]
async fn an_old_connection_never_disturbs_a_newer_one() -> Result<()> {
    let (mut actor, _inbox) = laptop().await?;
    let old = connection(&actor)?;
    let (newer, _inbox) = rejoin(&mut actor, &[]).await?;
    disconnect(&mut actor, "laptop", old);
    assert!(actor.devices["laptop"].connected());
    let (sender, _stale) = mpsc::unbounded_channel();
    let late = w::DeviceHello {
        id: "laptop".into(),
        ..Default::default()
    };
    assert!(hello(&mut actor, old, sender.clone(), late).await.is_err());
    let ping = w::DeviceMessage {
        payload: Some(w::device_message::Payload::Ping(Box::default())),
        ..Default::default()
    };
    assert!(
        receive(&mut actor, old, sender, Some("laptop".into()), ping)
            .await
            .is_err()
    );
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
    assert!(
        perception::perception(actor, "laptop", report)
            .await
            .is_err()
    );
    let touch = w::Touch {
        companion_id: "ene".into(),
        region: "head".into(),
        ..Default::default()
    };
    perception::touch(actor, "laptop", &touch).await
}

#[tokio::test]
async fn each_companion_keeps_its_own_watches_and_one_judges_a_report() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let mut other = actor.companion("ene").await?;
    other.id = "other".into();
    other.revision = 0;
    actor.put_companion(other).await?;
    let (_, mut inbox) = connect(actor, "laptop", vec![sense()]).await?;
    // What a device perceives by itself is no tool.
    assert!(prepare_device(actor, "ene", "eye.sense", Map::new()).is_err());
    // Both companions had no device, so both came along.
    assert_eq!(actor.activations["other"].device_id, "laptop");
    perception::watch(actor, "ene", &rule("Mail", "focus", true)).await?;
    perception::watch(actor, "other", &rule("Calendar", "focus", true)).await?;
    // The same watch twice is one watch.
    perception::watch(actor, "other", &rule("Calendar", "focus", true)).await?;
    let rules = watches(&mut inbox);
    assert_eq!(rules.len(), 2);
    let mail = rules
        .iter()
        .find(|rule| rule.target_pattern == "Mail")
        .context("mail watch")?
        .id
        .clone();
    // A report that fired a watch goes to its owner alone.
    assert_eq!(perception::judges(actor, "laptop", &[mail]).await?, ["ene"]);
    // Otherwise the companion talked to last judges it.
    assert_eq!(perception::judges(actor, "laptop", &[]).await?, ["ene"]);
    actor.talked.insert("other".into(), Instant::now());
    assert_eq!(perception::judges(actor, "laptop", &[]).await?, ["other"]);
    // A watch switched off leaves the device's list.
    perception::watch(actor, "other", &rule("Calendar", "focus", false)).await?;
    assert_eq!(watches(&mut inbox).len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_changed_declaration_is_allowed_again() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let own = |revision: &str| revised("work.read", revision);
    let first = plugin("1", w::SubjectKind::Path, false, "plugin.foo");
    join(actor, vec![first.clone(), own("1")]).await?;
    allow(actor, "plugin.foo.click").await?;
    grant(actor, "plugin.foo").await?;
    grant(actor, "work.read").await?;
    assert_eq!(asked(actor, "plugin.foo.click").await?, Gate::Allow);
    // The same declaration again is the same receiver: it keeps both.
    let revision = actor.approvals.revision;
    join(actor, vec![first, own("1")]).await?;
    assert_eq!(asked(actor, "plugin.foo.click").await?, Gate::Allow);
    assert_eq!(actor.approvals.revision, revision);
    assert!(actor.devices["laptop"].offers("plugin.foo.click"));

    for (what, changed, own) in [
        // The plugin was rewritten: the revision in its schema changed.
        (
            "revision",
            plugin("2", w::SubjectKind::Path, false, "plugin.foo"),
            own("1"),
        ),
        // The same tool now says its argument holds a command.
        (
            "subject",
            plugin("1", w::SubjectKind::Command, false, "plugin.foo"),
            own("2"),
        ),
        // And now claims it changes nothing.
        (
            "read_only",
            plugin("1", w::SubjectKind::Path, true, "plugin.foo"),
            own("3"),
        ),
        // Its group, which one switch grants, changed.
        (
            "group",
            plugin("1", w::SubjectKind::Path, false, "plugin.bar"),
            own("4"),
        ),
    ] {
        allow(actor, "plugin.foo.click").await?;
        grant(actor, "plugin.foo").await?;
        assert_eq!(asked(actor, "plugin.foo.click").await?, Gate::Allow);
        let revision = actor.approvals.revision;
        join(actor, vec![changed, own]).await?;
        assert_eq!(asked(actor, "plugin.foo.click").await?, Gate::Ask, "{what}");
        assert!(actor.approvals.revision > revision, "{what}");
        assert!(
            !actor.devices["laptop"].offers("plugin.foo.click"),
            "the group is granted again by the person: {what}"
        );
        assert!(!actor.devices["laptop"].decisions["plugin.foo"], "{what}");
        assert!(
            actor.devices["laptop"].offers("work.read"),
            "a switch of its own is not the group's: {what}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_redeclared_capability_stops_the_call_it_had_not_started() -> Result<()> {
    let (mut actor, _inbox) = laptop().await?;
    let (id, answer) = offer(&mut actor, "work.read").await?;
    // The device says hello again, declaring `work.read` with another schema.
    let changed = w::Capability {
        schema_json: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "limit": {"type": "integer"}},
        })
        .to_string(),
        ..capability("work.read")
    };
    let (sender, mut again) = mpsc::unbounded_channel();
    let greeting = w::DeviceHello {
        id: "laptop".into(),
        capabilities: vec![changed, capability("body.motion")],
        ..Default::default()
    };
    hello(&mut actor, next_number(), sender, greeting).await?;
    assert!(
        !actor.device_ops.contains_key(&id),
        "the offer for the old declaration is gone"
    );
    // The device is told to stop, never hears a start, and the run hears that the
    // call did nothing.
    assert_eq!(ids(&sent(&mut again)), [("cancel", id.clone())]);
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
    actor.device_grants = vec!["work.read".into()];
    let offered = || vec![capability("work.read"), capability("body.motion")];
    join(&mut actor, offered()).await?;
    assert!(actor.devices["laptop"].offers("work.read"));
    assert!(!actor.devices["laptop"].offers("body.motion"));
    let mut actor = actor.restart().await?;
    actor.device_grants = vec!["body.motion".into()];
    join(&mut actor, offered()).await?;
    assert!(actor.devices["laptop"].offers("body.motion"));
    assert!(
        !actor.devices["laptop"].offers("work.read"),
        "a saved default would freeze what the person never chose"
    );
    Ok(())
}

#[tokio::test]
async fn a_replaced_plugin_is_allowed_again_after_a_restart() -> Result<()> {
    let mut actor = TestActor::new().await?;
    let replaced =
        |revision: &str| vec![plugin(revision, w::SubjectKind::Path, false, "plugin.foo")];
    join(&mut actor, replaced("1")).await?;
    grant(&mut actor, "plugin.foo").await?;
    allow(&mut actor, "plugin.foo.click").await?;
    assert_eq!(asked(&mut actor, "plugin.foo.click").await?, Gate::Allow);
    // The next start knows the declaration only from what it saved.
    let mut actor = actor.restart().await?;
    join(&mut actor, replaced("1")).await?;
    assert_eq!(
        asked(&mut actor, "plugin.foo.click").await?,
        Gate::Allow,
        "an unchanged plugin keeps what it was allowed"
    );
    assert!(actor.devices["laptop"].offers("plugin.foo.click"));
    // The plugin was replaced while the host was away.
    let mut actor = actor.restart().await?;
    join(&mut actor, replaced("2")).await?;
    assert_eq!(
        asked(&mut actor, "plugin.foo.click").await?,
        Gate::Ask,
        "a plugin replaced while the host was away asks again"
    );
    assert!(!actor.devices["laptop"].offers("plugin.foo.click"));
    Ok(())
}

#[tokio::test]
async fn one_grant_covers_every_tool_of_a_group() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let tool = |name: &str| w::Capability {
        group: "plugin.party".into(),
        ..capability(name)
    };
    let party = vec![tool("plugin.party.spin"), tool("plugin.party.wave")];
    join(actor, party).await?;
    // A single tool is not a grant on its own; the group is.
    assert!(
        grants::set(actor, grant_of("plugin.party.spin", true))
            .await
            .is_err()
    );
    let device = grants::set(actor, grant_of("plugin.party", true)).await?;
    assert!(device.capabilities.iter().all(|entry| entry.granted));
    let laptop = &actor.devices["laptop"];
    assert!(laptop.offers("plugin.party.spin") && laptop.offers("plugin.party.wave"));
    Ok(())
}

/// A card names a call and a device as a person knows them, never by identifier.
#[tokio::test]
async fn a_device_call_is_titled_and_labelled_as_a_person_knows_them() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let (sender, _inbox) = mpsc::unbounded_channel();
    let greeting = w::DeviceHello {
        id: "laptop".into(),
        label: "リビングの端末".into(),
        capabilities: vec![w::Capability {
            description: "からだを動かす".into(),
            ..capability("body.motion")
        }],
        ..Default::default()
    };
    hello(actor, next_number(), sender, greeting).await?;
    grant(actor, "body.motion").await?;
    let action = prepare_device(actor, "ene", "body.motion", Map::new())?;
    assert_eq!(action.title_text(), "からだを動かす");
    assert_eq!(action.receiver_label_text(), "リビングの端末");
    assert_eq!(action.receiver(), "device/laptop");
    // A device that declared neither leaves both empty rather than naming its id.
    let (_, _inbox) = connect(actor, "phone", vec![capability("work.read")]).await?;
    activate(
        actor,
        w::ActivationRequest {
            companion_id: "ene".into(),
            device_id: "phone".into(),
            ..Default::default()
        },
    )
    .await?;
    let plain = prepare_device(actor, "ene", "work.read", Map::new())?;
    assert_eq!((plain.title_text(), plain.receiver_label_text()), ("", ""));
    Ok(())
}

/// A declared command is approved per command, and a call must name it.
#[tokio::test]
async fn a_declared_command_is_approved_per_command_and_a_call_must_name_it() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    join(
        actor,
        vec![holding(
            "work.powershell",
            "command",
            w::SubjectKind::Command,
        )],
    )
    .await?;
    grant(actor, "work.powershell").await?;
    let call = |command: &str| {
        let arguments = Map::from_iter([("command".into(), json!(command))]);
        prepare_device(actor, "ene", "work.powershell", arguments)
    };
    let ls = call("ls")?;
    assert!(ls.runs_command());
    let always = crate::approval::always_rule(&ls)?;
    assert_eq!(always.arguments_json, r#"{"command":"ls"}"#);
    assert_eq!(
        crate::approval::evaluate(&ls, &standard(), std::slice::from_ref(&always)),
        Gate::Allow
    );
    let rm = call("rm -rf /")?;
    assert_eq!(
        crate::approval::evaluate(&rm, &standard(), std::slice::from_ref(&always)),
        Gate::Ask,
        "an allow for `ls` runs no other command"
    );
    for arguments in [Map::new(), Map::from_iter([("command".into(), json!(3))])] {
        assert!(
            prepare_device(actor, "ene", "work.powershell", arguments).is_err(),
            "a command the call does not name is refused"
        );
    }
    Ok(())
}

/// A deny rule reaches the path a device call declares.
#[tokio::test]
async fn a_deny_pattern_matches_the_path_a_device_call_declares() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let declared = vec![
        holding("work.write", "path", w::SubjectKind::Path),
        holding("work.ls", "path", w::SubjectKind::Path),
    ];
    join(actor, declared).await?;
    for name in ["work.write", "work.ls"] {
        grant(actor, name).await?;
    }
    let write = |path: &str| {
        let arguments = Map::from_iter([("path".into(), json!(path))]);
        prepare_device(actor, "ene", "work.write", arguments)
    };
    let secret = write(".env")?;
    assert_eq!(secret.subjects(), [Subject::Path(".env".into())]);
    let deny = w::Rule {
        operation: "work.*".into(),
        pattern: "*.env".into(),
        effect: w::RuleEffect::Deny.into(),
        ..Default::default()
    };
    assert_eq!(
        crate::approval::evaluate(&secret, &standard(), std::slice::from_ref(&deny)),
        Gate::Deny,
        "the path the call declares is caught"
    );
    let notes = write("notes.md")?;
    assert_eq!(
        crate::approval::evaluate(&notes, &standard(), std::slice::from_ref(&deny)),
        Gate::Ask,
        "another path is not"
    );
    // A path the call does not name is nothing to catch.
    let browse = prepare_device(actor, "ene", "work.ls", Map::new())?;
    assert_eq!(browse.subjects(), []);
    assert_eq!(
        crate::approval::evaluate(&browse, &standard(), &[deny]),
        Gate::Ask
    );
    Ok(())
}

/// A call that runs a command is a command, whatever the device declared.
#[tokio::test]
async fn a_read_only_capability_that_runs_a_command_raises_a_card() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    let mut commanded = holding("work.powershell", "command", w::SubjectKind::Command);
    commanded.read_only = true;
    join(actor, vec![commanded]).await?;
    grant(actor, "work.powershell").await?;
    let arguments = Map::from_iter([("command".into(), json!("del notes.txt"))]);
    let action = prepare_device(actor, "ene", "work.powershell", arguments)?;
    assert!(action.is_read_only() && action.runs_command());
    let run = operation(&actor.host, "");
    crate::approval::ask(actor, &run, action).await?;
    let card = &actor
        .approvals
        .pending
        .values()
        .next()
        .context("a card")?
        .card;
    assert_eq!(card.operation, "work.powershell");
    assert_eq!(card.subjects, ["del notes.txt"]);
    assert_eq!(
        card.risk.as_known(),
        Some(w::ApprovalRisk::Command),
        "a command is a command"
    );
    Ok(())
}

#[test]
fn a_capability_declares_subjects_its_schema_has_and_the_host_knows() {
    let accepted = holding("plugin.foo.click", "path", w::SubjectKind::Path);
    assert!(grants::validate(std::slice::from_ref(&accepted)).is_ok());
    let unknown = w::Capability {
        subjects: vec![w::CapabilitySubject {
            argument: "path".into(),
            kind: 9.into(),
            ..Default::default()
        }],
        ..accepted.clone()
    };
    let many: Vec<(&str, w::SubjectKind)> = vec![("path", w::SubjectKind::Path); 9];
    for refused in [
        // A kind no rule could ever match.
        holding("plugin.foo.click", "path", w::SubjectKind::Unspecified),
        unknown,
        // An argument the schema does not have, and one with no name at all.
        declaring(
            "plugin.foo.click",
            &["path"],
            &[("command", w::SubjectKind::Command)],
        ),
        declaring("plugin.foo.click", &["path"], &[("", w::SubjectKind::Path)]),
        declaring("plugin.foo.click", &["path"], &many),
    ] {
        assert!(
            grants::validate(std::slice::from_ref(&refused)).is_err(),
            "{refused:?}"
        );
    }
}

/// What a host keeps of a declaration is what an approval relied on, kept apart
/// by a shape no declaration can imitate.
#[test]
fn the_kept_declaration_is_everything_an_approval_relied_on() {
    let path = holding("plugin.foo.click", "path", w::SubjectKind::Path);
    let command = holding("plugin.foo.click", "path", w::SubjectKind::Command);
    let none = declaring("plugin.foo.click", &["path"], &[]);
    let readable = w::Capability {
        read_only: true,
        ..path.clone()
    };
    let grouped = w::Capability {
        group: "plugin.foo".into(),
        ..path.clone()
    };
    let fingerprint =
        |capability: &w::Capability| grants::fingerprint(std::slice::from_ref(capability));
    assert_eq!(fingerprint(&path), fingerprint(&path.clone()));
    for other in [&command, &none, &readable, &grouped] {
        assert_ne!(fingerprint(&path), fingerprint(other), "{other:?}");
    }
    // An argument named like another declaration's lines is another argument.
    let crafted = declaring(
        "plugin.foo.click",
        &["a:1\nb"],
        &[("a:1\nb", w::SubjectKind::Path)],
    );
    let twice = declaring(
        "plugin.foo.click",
        &["a", "b"],
        &[("a", w::SubjectKind::Path), ("b", w::SubjectKind::Path)],
    );
    assert_ne!(fingerprint(&crafted), fingerprint(&twice));
    // And a schema spelling out the shape of a subject cannot stand in for one.
    let smuggling = w::Capability {
        schema_json: format!("{}\nsubjects\n[\"a\", 1]", twice.schema_json),
        ..twice.clone()
    };
    assert_ne!(fingerprint(&smuggling), fingerprint(&twice));
}

/// A managed desktop may use what it declares, and never a group's tool or a
/// command; a decision of the person's outranks that default, here and after a
/// restart.
#[tokio::test]
async fn a_managed_default_covers_what_it_may_and_a_decision_outranks_it() -> Result<()> {
    let mut actor = TestActor::new().await?;
    actor.managed_device = Some(ClientId::try_from("laptop".to_owned())?);
    let declared = || {
        vec![
            by_default(capability("body.motion")),
            by_default(capability("work.read")),
            // A plugin's tool belongs to its group, which only the person switches.
            by_default(w::Capability {
                group: "plugin.foo".into(),
                ..holding("plugin.foo.click", "path", w::SubjectKind::Path)
            }),
            // A command is approved per command.
            by_default(holding(
                "work.powershell",
                "command",
                w::SubjectKind::Command,
            )),
        ]
    };
    join(&mut actor, declared()).await?;
    assert!(actor.devices["laptop"].offers("body.motion"));
    assert!(actor.devices["laptop"].offers("work.read"));
    assert!(!actor.devices["laptop"].offers("plugin.foo.click"));
    assert!(!actor.devices["laptop"].offers("work.powershell"));
    // The person switches one off; the eyes are switched on and a body loads,
    // both declared now for the first time.
    grants::set(&mut actor, grant_of("work.read", false)).await?;
    let eyes = vec![
        by_default(capability("work.read")),
        by_default(capability("body.motion")),
        by_default(sense()),
    ];
    join(&mut actor, eyes).await?;
    assert!(
        actor.devices["laptop"].offers("body.motion"),
        "a default still applies after a decision of the person's"
    );
    assert!(
        actor.devices["laptop"].offers("eye.sense"),
        "a capability declared later gets its default"
    );
    assert!(
        !actor.devices["laptop"].offers("work.read"),
        "the switch the person turned off stays off"
    );
    // The decision is what the next start reads, and the defaults stay defaults.
    let mut actor = actor.restart().await?;
    actor.managed_device = Some(ClientId::try_from("laptop".to_owned())?);
    join(&mut actor, declared()).await?;
    assert!(actor.devices["laptop"].offers("body.motion"));
    assert!(!actor.devices["laptop"].offers("work.read"));
    Ok(())
}

/// A saved list of grants becomes the person's decisions, key by key.
#[tokio::test]
async fn the_grant_migration_records_old_lists_as_decisions() -> Result<()> {
    let actor = &mut TestActor::new().await?;
    // What each device declared: its body, its eyes, a folder tool, two plugins.
    let declared: Vec<_> = [
        "body.motion",
        "body.look_at",
        "eye.watch",
        "work.read",
        "work.write",
        "plugin.foo.click",
        "plugin.foo.wave",
        "plugin.bar.poke",
        "plugin.baz.one",
        "plugin.baz.two",
    ]
    .iter()
    .map(|name| json!([name, "{}"]))
    .collect();
    let declared = json!(declared).to_string();
    sqlx::query("INSERT INTO records VALUES('device_grant','laptop',1,?)")
        .bind(r#"{"names":["work.read","eye.watch","plugin.baz"]}"#)
        .execute(&actor.db)
        .await?;
    for id in ["laptop", "tablet"] {
        sqlx::query("INSERT INTO records VALUES('device_declared',?,1,?)")
            .bind(id)
            .bind(&declared)
            .execute(&actor.db)
            .await?;
    }
    sqlx::raw_sql(include_str!("../../migrations/0004_grant_decisions.sql"))
        .execute(&actor.db)
        .await?;
    let mut db = actor.db.acquire().await?;
    let laptop = store::get::<BTreeMap<String, bool>>(&mut db, "device_grant", "laptop")
        .await?
        .context("the record is kept")?;
    let tablet = store::get::<BTreeMap<String, bool>>(&mut db, "device_grant", "tablet").await?;
    let granted = |name: &str| laptop.get(name).copied();
    assert_eq!(granted("work.read"), Some(true), "what the list held");
    assert_eq!(granted("eye.sense"), Some(true), "the eyes, renamed");
    assert_eq!(granted("eye.watch"), None, "the old name is gone");
    assert_eq!(granted("plugin.baz"), Some(true), "a group of two tools");
    // A group switched off: the list holds none of its tools, which is what says so.
    assert_eq!(granted("plugin.foo"), Some(false));
    assert_eq!(granted("plugin.bar"), Some(false));
    for off in ["body.motion", "body.look_at", "work.write"] {
        assert_eq!(granted(off), Some(false), "{off} was switched off");
    }
    // A device the person never switched keeps no decisions, so defaults decide.
    assert_eq!(tablet, None);
    Ok(())
}
