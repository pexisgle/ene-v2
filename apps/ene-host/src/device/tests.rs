use super::*;
use crate::actor::Actor;
use ene_core::policy::{Gate, run_grant_applies};

type Inbox = mpsc::UnboundedReceiver<w::HostMessage>;
type Answer = oneshot::Receiver<w::OperationResult>;

/// A declaration from `laptop`.
fn greet(capabilities: Vec<w::Capability>) -> w::DeviceHello {
    w::DeviceHello {
        id: "laptop".into(),
        capabilities,
        ..Default::default()
    }
}

/// `laptop` says hello again with `capabilities`.
async fn join(actor: &mut Actor, capabilities: Vec<w::Capability>) -> Result<()> {
    let (sender, _inbox) = mpsc::unbounded_channel();
    hello(actor, next_number(), sender, greet(capabilities)).await?;
    Ok(())
}

/// A plugin tool as the client declares it: the plugin's revision rides in the
/// schema, so a rewritten plugin declares a different one.
fn click(revision: &str) -> w::Capability {
    w::Capability {
        group: "plugin.foo".into(),
        schema_json: json!({
            "type": "object",
            "$comment": revision,
            "properties": {"target": {"type": "string"}},
        })
        .to_string(),
        ..capability("plugin.foo.click")
    }
}

/// The standing allow a person's "always allow" gives a device call, through
/// the card and the answer they would use.
async fn allow(actor: &mut Actor, capability: &str) -> Result<()> {
    let action = PermissionIntent::new("device/laptop", capability, Map::new())?;
    let shown = crate::approval::always_rule(&action)?;
    let (response, _answered) = oneshot::channel();
    let card = w::Approval {
        id: "card".into(),
        companion_id: "ene".into(),
        receiver: action.receiver().to_owned(),
        operation: action.operation().to_owned(),
        device_id: "laptop".into(),
        always: Some(shown).into(),
        ..Default::default()
    };
    actor.approvals.pending.insert(
        "card".into(),
        crate::approval::Pending {
            card,
            intent: action,
            response,
        },
    );
    crate::approval::answer(
        actor,
        w::ApprovalAnswer {
            id: "card".into(),
            choice: w::approval_answer::Choice::AlwaysAllow.into(),
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

/// The person's switch for one group of the laptop's capabilities.
async fn grant(actor: &mut Actor, name: &str) -> Result<()> {
    grants::set(
        actor,
        w::CapabilityGrant {
            device_id: "laptop".into(),
            name: name.into(),
            granted: true,
            ..Default::default()
        },
    )
    .await?;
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

/// What a device that perceives by itself declares: a sense, which is granted
/// like any other capability but is no tool.
fn sense() -> w::Capability {
    w::Capability {
        sense: true,
        ..capability("eye.sense")
    }
}

/// One window watch, as the `watch` work tool sets it.
fn rule(target: &str, notify_on: &str) -> perception::Watch {
    serde_json::from_value(json!({
        "target_pattern": target,
        "match_kind": "title",
        "notify_on": notify_on,
        "enabled": true,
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
    let hello = w::DeviceHello {
        id: "laptop".into(),
        capabilities: vec![capability("work.read"), capability("body.motion")],
        unfinished: unfinished.iter().map(|id| (*id).to_owned()).collect(),
        ..Default::default()
    };
    self::hello(actor, number, sender, hello).await?;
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

struct Fixture {
    host: Host,
    running: tokio::task::JoinHandle<()>,
    number: u64,
    inbox: Inbox,
    _root: tempfile::TempDir,
}

impl Fixture {
    /// A host whose companion `ene` landed on the device `laptop`, which
    /// offers a work read and a gesture.
    async fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let (host, running) = Actor::start(root.path().to_owned()).await?;
        let (number, inbox) = host
            .call(|actor| {
                Box::pin(async move {
                    let caps = vec![capability("work.read"), capability("body.motion")];
                    let connected = connect(actor, "laptop", caps).await?;
                    assert_eq!(actor.activations["ene"].device_id, "laptop");
                    Ok(connected)
                })
            })
            .await?;
        Ok(Self {
            host,
            running,
            number,
            inbox,
            _root: root,
        })
    }

    /// Approves `capability` with `path` and offers that call to the device.
    /// `unbound` offers a call of the same capability that carries none of what
    /// the device declares for it, which is never the approved one.
    async fn offer_with(
        &self,
        capability: &str,
        path: &str,
        unbound: bool,
    ) -> Result<(String, Answer)> {
        let (capability, path) = (capability.to_owned(), path.to_owned());
        let (operation, approved) = self
            .host
            .call(move |actor| {
                Box::pin(async move {
                    for operation in ["work.read", "body.motion"] {
                        let rules = actor.settings().await?.rules;
                        let saved = rules.iter().find(|rule| rule.operation == operation);
                        actor
                            .put_rule(w::Rule {
                                operation: operation.into(),
                                effect: w::RuleEffect::Allow.into(),
                                revision: saved.map_or(0, |rule| rule.revision),
                                ..Default::default()
                            })
                            .await?;
                    }
                    let operation = Operation {
                        companion: "ene".into(),
                        run: String::new(),
                        brief: String::new(),
                        cancel: actor.host.shutdown.child_token(),
                    };
                    let approved = prepare_device(
                        actor,
                        "ene",
                        &capability,
                        Map::from_iter([("path".into(), json!(path))]),
                    )?;
                    Ok((operation, approved))
                })
            })
            .await?;
        let intent = if unbound {
            PermissionIntent::new(
                approved.receiver().to_owned(),
                approved.operation().to_owned(),
                approved.arguments().clone(),
            )?
        } else {
            approved.clone()
        };
        let approved = self.host.authorize(&operation, approved).await?;
        // What `guarded` does for a real call: verify the approval and offer
        // the call in one turn, so nothing can change in between.
        self.host
            .call(move |actor| {
                Box::pin(async move {
                    approved.verify(actor)?;
                    dispatch(actor, &operation, &intent).await
                })
            })
            .await
    }

    async fn offer(&self, capability: &str) -> Result<(String, Answer)> {
        self.offer_with(capability, "notes.txt", false).await
    }

    async fn stop(self) -> Result<()> {
        self.host.shutdown.cancel();
        self.running.await?;
        Ok(())
    }
}

#[tokio::test]
async fn an_operation_waits_for_its_start_and_never_runs_twice_across_reconnects() -> Result<()> {
    let mut fixture = Fixture::new().await?;
    // Nothing but the call the device declares reaches it.
    assert!(
        fixture
            .offer_with("work.read", "notes.txt", true)
            .await
            .is_err(),
        "the call another declaration would offer is refused"
    );
    assert_eq!(sent(&mut fixture.inbox).len(), 0);
    let (id, answer) = fixture.offer("work.read").await?;
    assert_eq!(ids(&sent(&mut fixture.inbox)), [("operation", id.clone())]);
    let number = fixture.number;
    let (first, second) = (id.clone(), id.clone());
    let (mut inbox, mut later) = fixture
        .host
        .call(move |actor| {
            Box::pin(async move {
                // The device never saw the offer, so the next connection gets it again.
                disconnect(actor, "laptop", number);
                let (number, mut inbox) = rejoin(actor, &[]).await?;
                assert_eq!(ids(&sent(&mut inbox)), [("operation", first.clone())]);
                // One start only, recorded before the device hears it.
                claim(actor, "laptop", &first)?;
                assert_eq!(ids(&sent(&mut inbox)), [("start", first.clone())]);
                assert!(claim(actor, "laptop", &first).is_err());
                // Running on the device across a drop: neither offered nor started again.
                disconnect(actor, "laptop", number);
                let (_, later) = rejoin(actor, &[&second]).await?;
                Ok((inbox, later))
            })
        })
        .await?;
    assert_eq!(sent(&mut inbox).len(), 0);
    assert_eq!(sent(&mut later).len(), 0);
    fixture
        .host
        .call(move |actor| Box::pin(async move { result(actor, "laptop", finished(&id)) }))
        .await?;
    let answer = answer.await?;
    assert_eq!(answer.outcome, w::Outcome::Completed);
    assert_eq!(answer.result_json, r#"{"text":"notes"}"#);
    fixture.stop().await
}

#[tokio::test]
async fn a_running_operation_the_device_lost_is_uncertain() -> Result<()> {
    let fixture = Fixture::new().await?;
    let (id, answer) = fixture.offer("work.read").await?;
    let number = fixture.number;
    let mut inbox = fixture
        .host
        .call(move |actor| {
            Box::pin(async move {
                claim(actor, "laptop", &id)?;
                disconnect(actor, "laptop", number);
                Ok(rejoin(actor, &["stale"]).await?.1)
            })
        })
        .await?;
    // Whatever the device still runs that the host forgot is stopped.
    assert_eq!(ids(&sent(&mut inbox)), [("cancel", "stale".to_owned())]);
    assert_eq!(answer.await?.outcome, w::Outcome::Unknown);
    fixture.stop().await
}

#[tokio::test]
async fn another_devices_claim_or_result_is_refused() -> Result<()> {
    let fixture = Fixture::new().await?;
    let (id, answer) = fixture.offer("work.read").await?;
    fixture
        .host
        .call(move |actor| {
            Box::pin(async move {
                connect(actor, "phone", vec![capability("work.read")]).await?;
                assert_eq!(actor.activations["ene"].device_id, "laptop");
                assert!(claim(actor, "phone", &id).is_err());
                claim(actor, "laptop", &id)?;
                assert!(result(actor, "phone", finished(&id)).is_err());
                result(actor, "laptop", finished(&id))
            })
        })
        .await?;
    assert_eq!(answer.await?.outcome, w::Outcome::Completed);
    fixture.stop().await
}

#[tokio::test]
async fn a_device_away_past_the_grace_ends_its_operations() -> Result<()> {
    let fixture = Fixture::new().await?;
    let (waiting, mut unstarted) = fixture.offer("work.read").await?;
    let (running, mut started) = fixture.offer("work.read").await?;
    let number = fixture.number;
    fixture
        .host
        .call(move |actor| {
            Box::pin(async move {
                claim(actor, "laptop", &running)?;
                disconnect(actor, "laptop", number);
                // A short drop changes nothing.
                expire(actor).await?;
                assert_eq!(actor.device_ops.len(), 2);
                assert!(actor.devices.contains_key("laptop"));
                let entry = actor.devices.get_mut("laptop").context("device")?;
                entry.offline = Instant::now().checked_sub(GRACE).context("clock")?;
                expire(actor).await?;
                assert!(actor.device_ops.is_empty());
                assert!(!actor.devices.contains_key("laptop"));
                assert!(!actor.device_ops.contains_key(&waiting));
                Ok(())
            })
        })
        .await?;
    // Nothing started did nothing; a started call may have changed something.
    assert_eq!(unstarted.try_recv()?.outcome, w::Outcome::Failed);
    assert_eq!(started.try_recv()?.outcome, w::Outcome::Unknown);
    fixture.stop().await
}

#[tokio::test]
async fn a_gesture_ends_with_the_connection() -> Result<()> {
    let mut fixture = Fixture::new().await?;
    let (_, answer) = fixture.offer("body.motion").await?;
    assert_eq!(ids(&sent(&mut fixture.inbox)).len(), 1);
    let number = fixture.number;
    fixture
        .host
        .call(move |actor| {
            Box::pin(async move {
                disconnect(actor, "laptop", number);
                Ok(())
            })
        })
        .await?;
    assert_eq!(answer.await?.outcome, w::Outcome::Failed);
    // A gesture is never queued for a device that is away.
    assert!(fixture.offer("body.motion").await.is_err());
    fixture.stop().await
}

#[tokio::test]
async fn an_old_connection_never_disturbs_a_newer_one() -> Result<()> {
    let fixture = Fixture::new().await?;
    let old = fixture.number;
    fixture
        .host
        .call(move |actor| {
            Box::pin(async move {
                let (newer, _inbox) = rejoin(actor, &[]).await?;
                disconnect(actor, "laptop", old);
                assert!(actor.devices["laptop"].connected());
                let (sender, _stale) = mpsc::unbounded_channel();
                let late = w::DeviceHello {
                    id: "laptop".into(),
                    ..Default::default()
                };
                assert!(hello(actor, old, sender.clone(), late).await.is_err());
                let ping = w::DeviceMessage {
                    payload: Some(w::device_message::Payload::Ping(Box::default())),
                    ..Default::default()
                };
                assert!(
                    receive(actor, old, sender, Some("laptop".into()), ping)
                        .await
                        .is_err()
                );
                disconnect(actor, "laptop", newer);
                assert!(!actor.devices["laptop"].connected());
                Ok(())
            })
        })
        .await?;
    fixture.stop().await
}

#[tokio::test]
async fn a_report_needs_the_eye_but_a_touch_does_not() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture
        .host
        .call(|actor| {
            Box::pin(async move {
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
            })
        })
        .await?;
    fixture.stop().await
}

#[tokio::test]
async fn each_companion_keeps_its_own_watches_and_one_judges_a_report() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let mut other = actor.companion("ene").await?;
            other.id = "other".into();
            other.revision = 0;
            actor.put_companion(other).await?;
            let (_, mut inbox) = connect(actor, "laptop", vec![sense()]).await?;
            // Both companions had no device, so both came along.
            assert_eq!(actor.activations["other"].device_id, "laptop");
            perception::watch(actor, "ene", &rule("Mail", "focus")).await?;
            perception::watch(actor, "other", &rule("Calendar", "focus")).await?;
            perception::watch(actor, "other", &rule("Calendar", "focus")).await?;
            let mut latest = None;
            while let Ok(message) = inbox.try_recv() {
                if let Some(Send::Watch(rules)) = message.payload {
                    latest = Some(rules.rules);
                }
            }
            let rules = latest.context("the device heard no watch list")?;
            assert_eq!(rules.len(), 2);
            let mail = rules
                .iter()
                .find(|rule| rule.target_pattern == "Mail")
                .context("mail watch")?
                .id
                .clone();
            // A report that fired a watch goes to its owner alone.
            assert_eq!(perception::judges(actor, "laptop", &[mail]).await?, ["ene"]);
            // Otherwise the companion talked to last judges it, once.
            assert_eq!(perception::judges(actor, "laptop", &[]).await?, ["ene"]);
            actor.talked.insert("other".into(), Instant::now());
            assert_eq!(perception::judges(actor, "laptop", &[]).await?, ["other"]);
            let cleared = serde_json::from_value(json!({
                "target_pattern": "Calendar",
                "match_kind": "title",
                "notify_on": "focus",
                "enabled": false,
            }))
            .expect("a watch rule");
            perception::watch(actor, "other", &cleared).await?;
            let mut latest = None;
            while let Ok(message) = inbox.try_recv() {
                if let Some(Send::Watch(rules)) = message.payload {
                    latest = Some(rules.rules);
                }
            }
            assert_eq!(latest.context("watch list")?.len(), 1);
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn an_edited_plugin_is_a_different_receiver_and_is_allowed_again() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            join(actor, vec![click("1")]).await?;
            allow(actor, "plugin.foo.click").await?;
            grant(actor, "plugin.foo").await?;
            assert_eq!(asked(actor, "plugin.foo.click").await?, Gate::Allow);
            assert!(actor.devices["laptop"].offers("plugin.foo.click"));

            // The plugin was rewritten: the revision in its schema changed.
            let revision = actor.approvals.revision;
            join(actor, vec![click("2")]).await?;
            assert_eq!(
                asked(actor, "plugin.foo.click").await?,
                Gate::Ask,
                "an edited plugin asks again"
            );
            assert!(
                actor.approvals.revision > revision,
                "an approval taken before it fails its last check"
            );
            assert!(
                !actor.devices["laptop"].offers("plugin.foo.click"),
                "the group is granted again by the person"
            );

            // The same declaration again is the same receiver: it keeps both.
            allow(actor, "plugin.foo.click").await?;
            grant(actor, "plugin.foo").await?;
            let kept = actor.approvals.revision;
            join(actor, vec![click("2")]).await?;
            assert_eq!(
                asked(actor, "plugin.foo.click").await?,
                Gate::Allow,
                "an unchanged plugin keeps what it was allowed"
            );
            assert_eq!(actor.approvals.revision, kept);
            assert!(actor.devices["laptop"].offers("plugin.foo.click"));
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// A capability redeclared with another schema is another receiver: a call
/// already offered for the old one is stopped rather than started on the new
/// one, whose allow it was never approved against.
#[tokio::test]
async fn a_redeclared_capability_stops_the_call_it_had_not_started() -> Result<()> {
    let fixture = Fixture::new().await?;
    let (id, answer) = fixture.offer("work.read").await?;
    let offered = id.clone();
    // The device says hello again, declaring `work.read` with another schema.
    let mut inbox = fixture
        .host
        .call(move |actor| {
            Box::pin(async move {
                let (sender, inbox) = mpsc::unbounded_channel();
                let changed = w::Capability {
                    schema_json: json!({
                        "type": "object",
                        "properties": {"path": {"type": "string"}, "limit": {"type": "integer"}},
                    })
                    .to_string(),
                    ..capability("work.read")
                };
                let greeting = w::DeviceHello {
                    id: "laptop".into(),
                    capabilities: vec![changed, capability("body.motion")],
                    ..Default::default()
                };
                hello(actor, next_number(), sender, greeting).await?;
                assert!(
                    !actor.device_ops.contains_key(&offered),
                    "the offer for the old declaration is gone"
                );
                Ok(inbox)
            })
        })
        .await?;
    // The device is told to stop, and never hears a start.
    assert_eq!(ids(&sent(&mut inbox)), [("cancel", id.clone())]);
    // Nothing ran, so the run hears the call did nothing.
    let answer = answer.await?;
    assert_eq!(answer.outcome, w::Outcome::Failed);
    assert!(
        answer.result_json.contains("capability changed"),
        "{}",
        answer.result_json
    );
    // And it is never started on the new declaration.
    let offered = id.clone();
    fixture
        .host
        .call(move |actor| {
            Box::pin(async move {
                assert!(claim(actor, "laptop", &offered).is_err());
                Ok(())
            })
        })
        .await?;
    fixture.stop().await
}

#[tokio::test]
async fn a_changed_device_grant_default_applies_to_a_device_with_nothing_saved() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            // The person never touched the switches, so the defaults decide.
            actor.device_grants = vec!["work.read".into()];
            join(
                actor,
                vec![capability("work.read"), capability("body.motion")],
            )
            .await?;
            assert!(actor.devices["laptop"].offers("work.read"));
            assert!(!actor.devices["laptop"].offers("body.motion"));
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;

    // The next start's defaults decide again, not what the first one heard.
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            actor.device_grants = vec!["body.motion".into()];
            join(
                actor,
                vec![capability("work.read"), capability("body.motion")],
            )
            .await?;
            assert!(actor.devices["laptop"].offers("body.motion"));
            assert!(
                !actor.devices["laptop"].offers("work.read"),
                "a saved default would freeze what the person never chose"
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
async fn a_replaced_plugin_is_allowed_again_after_a_restart() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            join(actor, vec![click("1")]).await?;
            grant(actor, "plugin.foo").await?;
            allow(actor, "plugin.foo.click").await?;
            assert_eq!(asked(actor, "plugin.foo.click").await?, Gate::Allow);
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;

    // The next start knows the declaration only from what it saved.
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            join(actor, vec![click("1")]).await?;
            assert_eq!(
                asked(actor, "plugin.foo.click").await?,
                Gate::Allow,
                "an unchanged plugin keeps what it was allowed"
            );
            assert!(actor.devices["laptop"].offers("plugin.foo.click"));
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;

    // The plugin was replaced while the host was away.
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            join(actor, vec![click("2")]).await?;
            assert_eq!(
                asked(actor, "plugin.foo.click").await?,
                Gate::Ask,
                "a plugin replaced while the host was away asks again"
            );
            assert!(!actor.devices["laptop"].offers("plugin.foo.click"));
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[tokio::test]
async fn one_grant_covers_every_tool_of_a_group() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let tool = |name: &str| w::Capability {
                group: "plugin.party".into(),
                ..capability(name)
            };
            let greeting = w::DeviceHello {
                id: "laptop".into(),
                capabilities: vec![tool("plugin.party.spin"), tool("plugin.party.wave")],
                ..Default::default()
            };
            let (sender, _inbox) = mpsc::unbounded_channel();
            hello(actor, next_number(), sender, greeting).await?;
            let grant = |name: &str| w::CapabilityGrant {
                device_id: "laptop".into(),
                name: name.into(),
                granted: true,
                ..Default::default()
            };
            // A single tool is not a grant on its own; the group is.
            assert!(
                grants::set(actor, grant("plugin.party.spin"))
                    .await
                    .is_err()
            );
            let device = grants::set(actor, grant("plugin.party")).await?;
            assert!(device.capabilities.iter().all(|entry| entry.granted));
            let laptop = &actor.devices["laptop"];
            assert!(laptop.offers("plugin.party.spin") && laptop.offers("plugin.party.wave"));
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

#[test]
fn a_capability_that_declares_nothing_needs_approval_and_stays_out_of_dialogue() {
    let declared = |properties: w::Capability| w::Capability {
        name: "acme.guarded".into(),
        schema_json: json!({"type": "object"}).to_string(),
        ..properties
    };
    // No properties at all: the host decides from what is declared, so the call
    // is not read-only and only a work run may make it.
    let plain = declared(w::Capability::default());
    assert!(!helpers::read_only(&plain));
    assert!(!plain.dialogue);
    // The declared properties alone decide: nothing about the name does.
    let readable = w::Capability {
        name: "acme.guarded".into(),
        read_only: true,
        dialogue: true,
        ..w::Capability::default()
    };
    assert!(helpers::read_only(&readable));
    assert_eq!(
        crate::tools::wire_name(&["device", &readable.name]),
        crate::tools::wire_name(&["device", "acme.guarded"])
    );
    // A plugin tool is offered in dialogue and needs approval unless it says it
    // changes nothing, whatever its server declared.
    let plugin = w::Capability {
        name: "plugin.computer-use.click".into(),
        immediate: true,
        dialogue: true,
        ..w::Capability::default()
    };
    assert!(!helpers::read_only(&plugin) && plugin.immediate);
    assert!(plugin.dialogue);
}

/// A device call carries the capability's own words as its title and the
/// device's name as its receiver label, never the device's identifier.
#[tokio::test]
async fn a_device_call_is_titled_and_labelled_as_a_person_knows_them() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let (sender, _inbox) = mpsc::unbounded_channel();
            hello(
                actor,
                next_number(),
                sender,
                w::DeviceHello {
                    id: "laptop".into(),
                    label: "リビングの端末".into(),
                    capabilities: vec![w::Capability {
                        name: "body.motion".into(),
                        schema_json: json!({"type": "object"}).to_string(),
                        description: "からだを動かす".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .await?;
            grant(actor, "body.motion").await?;
            let action = prepare_device(actor, "ene", "body.motion", Map::new())?;
            assert_eq!(action.title_text(), "からだを動かす");
            assert_eq!(action.receiver_label_text(), "リビングの端末");
            assert_eq!(action.receiver(), "device/laptop");
            // A device that declared no description and no name leaves both
            // empty rather than falling back to its identifier.
            let (sender, _inbox) = mpsc::unbounded_channel();
            hello(
                actor,
                next_number(),
                sender,
                w::DeviceHello {
                    id: "phone".into(),
                    capabilities: vec![capability("work.read")],
                    ..Default::default()
                },
            )
            .await?;
            grants::set(
                actor,
                w::CapabilityGrant {
                    device_id: "phone".into(),
                    name: "work.read".into(),
                    granted: true,
                    ..Default::default()
                },
            )
            .await?;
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
            assert_eq!(plain.title_text(), "");
            assert_eq!(plain.receiver_label_text(), "");
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// A capability that declares what its arguments act on, as a client does: its
/// schema names the arguments a call carries, and its subjects say what each
/// one holds. Nothing is inferred from either name on the host.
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

/// The policy a person who changed nothing keeps.
fn standard() -> w::Policy {
    w::Policy {
        mode: w::ApprovalMode::Standard.into(),
        ..Default::default()
    }
}

/// A command is approved per command: the rule "always allow" saves for one
/// command allows that command alone, and no run grant covers a command.
#[tokio::test]
async fn a_declared_command_is_approved_per_command_and_never_for_the_run() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            join(
                actor,
                vec![declaring(
                    "work.powershell",
                    &["command"],
                    &[("command", w::SubjectKind::Command)],
                )],
            )
            .await?;
            grant(actor, "work.powershell").await?;
            let call = |command: &str| {
                prepare_device(
                    actor,
                    "ene",
                    "work.powershell",
                    Map::from_iter([("command".into(), json!(command))]),
                )
            };
            let ls = call("ls")?;
            assert!(ls.runs_command(), "the declaration makes it a command");
            let always = crate::approval::always_rule(&ls)?;
            assert_eq!(always.arguments_json, r#"{"command":"ls"}"#);
            assert_eq!(
                crate::approval::evaluate(&ls, &standard(), std::slice::from_ref(&always)),
                Gate::Allow,
                "the command the person allowed"
            );
            let rm = call("rm -rf /")?;
            assert_eq!(
                crate::approval::evaluate(&rm, &standard(), std::slice::from_ref(&always)),
                Gate::Ask,
                "an allow for `ls` runs no other command"
            );
            assert!(
                !run_grant_applies(&ls, &[], "run") && !run_grant_applies(&rm, &[], "run"),
                "a run grant covers no command"
            );
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// A deny rule reaches what a device call declares: the path it names is the
/// subject a pattern matches, and a call that names none adds none.
#[tokio::test]
async fn a_deny_pattern_matches_the_path_a_device_call_declares() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            join(
                actor,
                vec![
                    declaring("work.write", &["path"], &[("path", w::SubjectKind::Path)]),
                    declaring("work.ls", &["path"], &[("path", w::SubjectKind::Path)]),
                ],
            )
            .await?;
            for name in ["work.write", "work.ls"] {
                grant(actor, name).await?;
            }
            assert_eq!(actor.activations["ene"].device_id, "laptop");
            let call = |capability: &str, arguments: Map<String, Value>| {
                prepare_device(actor, "ene", capability, arguments)
            };
            let secret = call(
                "work.write",
                Map::from_iter([("path".into(), json!(".env"))]),
            )?;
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
            let notes = call(
                "work.write",
                Map::from_iter([("path".into(), json!("notes.md"))]),
            )?;
            assert_eq!(
                crate::approval::evaluate(&notes, &standard(), std::slice::from_ref(&deny)),
                Gate::Ask,
                "another path is not"
            );
            // A path the call does not name is nothing to catch, and nothing
            // to allow either: the pattern sees only what reaches the intent.
            let browse = call("work.ls", Map::new())?;
            assert_eq!(browse.subjects(), []);
            assert_eq!(
                crate::approval::evaluate(&browse, &standard(), &[deny]),
                Gate::Ask
            );
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// A capability that declares a command is refused when the call does not name
/// it: a command approved as a tool call would run anything.
#[tokio::test]
async fn a_call_that_does_not_name_its_declared_command_is_refused() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            join(
                actor,
                vec![declaring(
                    "work.powershell",
                    &["command"],
                    &[("command", w::SubjectKind::Command)],
                )],
            )
            .await?;
            grant(actor, "work.powershell").await?;
            for arguments in [Map::new(), Map::from_iter([("command".into(), json!(3))])] {
                assert!(
                    prepare_device(actor, "ene", "work.powershell", arguments).is_err(),
                    "a command the call does not name is refused"
                );
            }
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// A capability that says it only reads, and still runs a command, is approved
/// as the command it runs: a person sees a card, whatever the device declared
/// about what its call changes.
#[tokio::test]
async fn a_read_only_capability_that_runs_a_command_raises_a_card() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    let mut events = host
        .call(|actor| Box::pin(async { Ok(actor.events.subscribe()) }))
        .await?;
    let (operation, action) = host
        .call(|actor| {
            Box::pin(async move {
                let mut commanded = declaring(
                    "work.powershell",
                    &["command"],
                    &[("command", w::SubjectKind::Command)],
                );
                commanded.read_only = true;
                join(actor, vec![commanded]).await?;
                grant(actor, "work.powershell").await?;
                let action = prepare_device(
                    actor,
                    "ene",
                    "work.powershell",
                    Map::from_iter([("command".into(), json!("del notes.txt"))]),
                )?;
                assert!(action.is_read_only(), "the device declared it so");
                assert!(action.runs_command(), "and it runs a command");
                let operation = Operation {
                    companion: "ene".into(),
                    run: String::new(),
                    brief: String::new(),
                    cancel: actor.host.shutdown.child_token(),
                };
                Ok((operation, action))
            })
        })
        .await?;
    let asking = tokio::spawn({
        let host = host.clone();
        let (operation, action) = (operation.clone(), action.clone());
        async move { host.authorize(&operation, action).await.map(|_| ()) }
    });
    let card = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let event = events.recv().await?;
            if let Some(Payload::Approval(card)) = event.payload {
                return Ok::<_, anyhow::Error>(card);
            }
        }
    })
    .await??;
    assert_eq!(card.operation, "work.powershell");
    assert_eq!(card.subjects, ["del notes.txt"]);
    assert_eq!(
        card.risk.as_known(),
        Some(w::ApprovalRisk::Command),
        "a command is a command"
    );
    let answer = w::ApprovalAnswer {
        id: card.id,
        choice: w::approval_answer::Choice::Deny.into(),
        ..Default::default()
    };
    host.call(move |actor| Box::pin(crate::approval::answer(actor, answer)))
        .await?;
    assert_eq!(
        asking.await?.map(|_| ()).unwrap_err().to_string(),
        "operation refused"
    );
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// A declaration is refused at hello when a subject names a kind the host does
/// not know, no argument its schema has, or more subjects than it may approve.
#[test]
fn a_capability_declares_subjects_its_schema_has_and_the_host_knows() {
    let accepted = declaring(
        "plugin.foo.click",
        &["path"],
        &[("path", w::SubjectKind::Path)],
    );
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
        declaring(
            "plugin.foo.click",
            &["path"],
            &[("path", w::SubjectKind::Unspecified)],
        ),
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

/// What a capability declares its arguments act on, what a call may change and
/// the group it is granted with are part of the declaration a host keeps, so
/// the same name and schema with any of them changed reads as re-declared.
#[test]
fn a_changed_subject_declaration_is_another_declaration() {
    let path = declaring(
        "plugin.foo.click",
        &["path"],
        &[("path", w::SubjectKind::Path)],
    );
    let command = declaring(
        "plugin.foo.click",
        &["path"],
        &[("path", w::SubjectKind::Command)],
    );
    let none = declaring("plugin.foo.click", &["path"], &[]);
    let writable = w::Capability {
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
    for other in [&command, &none, &writable, &grouped] {
        assert_ne!(fingerprint(&path), fingerprint(other), "{other:?}");
    }
    assert_eq!(
        fingerprint(&none).len(),
        1,
        "one declaration, one entry of what it is recognised by"
    );
}

/// Everything an approval of a capability relied on is kept apart by a shape no
/// declaration can imitate: an argument named like another declaration's lines
/// is another argument, not that declaration.
#[test]
fn a_crafted_argument_name_cannot_stand_in_for_another_declaration() {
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
    // Joined "argument:kind" lines read the same for both; the kept
    // declaration does not.
    assert_ne!(
        grants::fingerprint(std::slice::from_ref(&crafted)),
        grants::fingerprint(std::slice::from_ref(&twice))
    );
    // A schema that spells out the shape of a subject cannot stand in for one.
    let smuggling = w::Capability {
        schema_json: format!("{}\nsubjects\n[\"a\", 1]", twice.schema_json),
        ..twice.clone()
    };
    assert_ne!(
        grants::fingerprint(std::slice::from_ref(&smuggling)),
        grants::fingerprint(std::slice::from_ref(&twice))
    );
}

/// A capability whose subjects changed is another declaration: the allow the
/// person gave the old one does not carry over, and its switch is theirs again.
#[tokio::test]
async fn a_capability_that_declares_another_subject_is_allowed_again() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            // A plugin tool, so one switch grants every tool of the group.
            let declared = |kind| w::Capability {
                group: "plugin.foo".into(),
                ..declaring("plugin.foo.click", &["path"], &[("path", kind)])
            };
            join(actor, vec![declared(w::SubjectKind::Path)]).await?;
            allow(actor, "plugin.foo.click").await?;
            grant(actor, "plugin.foo").await?;
            assert_eq!(asked(actor, "plugin.foo.click").await?, Gate::Allow);
            assert!(actor.devices["laptop"].offers("plugin.foo.click"));
            // The same tool now says its argument holds a command.
            join(actor, vec![declared(w::SubjectKind::Command)]).await?;
            assert_eq!(
                asked(actor, "plugin.foo.click").await?,
                Gate::Ask,
                "a changed subject asks again"
            );
            assert!(
                !actor.devices["laptop"].offers("plugin.foo.click"),
                "the grant is the person's to give again"
            );
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// A capability that now says it changes nothing is another declaration: the
/// allow the person gave the old one does not carry over, so a device cannot
/// turn its write into a read-only call and keep what was allowed.
#[tokio::test]
async fn a_capability_that_now_changes_nothing_is_allowed_again() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let declared = |read_only| w::Capability {
                group: "plugin.foo".into(),
                read_only,
                ..declaring(
                    "plugin.foo.click",
                    &["path"],
                    &[("path", w::SubjectKind::Path)],
                )
            };
            join(actor, vec![declared(false)]).await?;
            allow(actor, "plugin.foo.click").await?;
            grant(actor, "plugin.foo").await?;
            assert_eq!(asked(actor, "plugin.foo.click").await?, Gate::Allow);
            let revision = actor.approvals.revision;
            // The same tool now claims it changes nothing.
            join(actor, vec![declared(true)]).await?;
            assert_eq!(
                asked(actor, "plugin.foo.click").await?,
                Gate::Ask,
                "a changed read_only asks again"
            );
            assert!(
                actor.approvals.revision > revision,
                "an approval taken before it fails its last check"
            );
            assert!(
                !actor.devices["laptop"].offers("plugin.foo.click"),
                "the grant is the person's to give again"
            );
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// The desktop of a host it started may use what it declares it may use before
/// the person changes anything: never the tools of a group, which one switch
/// grants, and never a capability that runs a command, which is approved per
/// command.
#[tokio::test]
async fn the_managed_desktop_uses_what_it_declares_it_may_use() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            actor.managed_device = Some(ClientId::try_from("laptop".to_owned())?);
            let defaults = |capability: w::Capability| w::Capability {
                default_granted: true,
                ..capability
            };
            join(
                actor,
                vec![
                    defaults(capability("body.motion")),
                    defaults(capability("work.read")),
                    // A plugin's tool belongs to its group, which only the
                    // person switches.
                    defaults(w::Capability {
                        group: "plugin.foo".into(),
                        ..declaring(
                            "plugin.foo.click",
                            &["path"],
                            &[("path", w::SubjectKind::Path)],
                        )
                    }),
                    // A command is approved per command.
                    defaults(declaring(
                        "work.powershell",
                        &["command"],
                        &[("command", w::SubjectKind::Command)],
                    )),
                ],
            )
            .await?;
            assert!(actor.devices["laptop"].offers("body.motion"));
            assert!(actor.devices["laptop"].offers("work.read"));
            assert!(!actor.devices["laptop"].offers("plugin.foo.click"));
            assert!(!actor.devices["laptop"].offers("work.powershell"));
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// A changed schema withdraws what a group's one switch granted, and nothing
/// else: a capability the person granted on its own keeps its grant, which the
/// folder's binding and the avatar's presets change all the time.
#[tokio::test]
async fn a_changed_schema_keeps_a_single_grant_and_drops_a_group_grant() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            let declared = |schema: &str| {
                vec![
                    w::Capability {
                        schema_json: json!({"type": "object", "$comment": schema}).to_string(),
                        ..capability("work.write")
                    },
                    click(schema),
                ]
            };
            join(actor, declared("one")).await?;
            grant(actor, "work.write").await?;
            grant(actor, "plugin.foo").await?;
            assert!(actor.devices["laptop"].offers("work.write"));
            assert!(actor.devices["laptop"].offers("plugin.foo.click"));

            // The folder moved, and the plugin was rewritten.
            join(actor, declared("two")).await?;
            assert!(
                actor.devices["laptop"].offers("work.write"),
                "a switch of its own is not the group's"
            );
            assert!(
                !actor.devices["laptop"].offers("plugin.foo.click"),
                "the group is granted again by the person"
            );
            assert!(!actor.devices["laptop"].decisions["plugin.foo"]);
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// A capability the managed desktop declares after the person already decided
/// something still gets its default, and a decision of the person's outranks
/// that default here and after a restart.
#[tokio::test]
async fn a_managed_default_reaches_a_capability_declared_later() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            actor.managed_device = Some(ClientId::try_from("laptop".to_owned())?);
            let default = |capability: w::Capability| w::Capability {
                default_granted: true,
                ..capability
            };
            join(
                actor,
                vec![
                    default(capability("work.read")),
                    default(capability("body.motion")),
                ],
            )
            .await?;
            assert!(actor.devices["laptop"].offers("work.read"));
            // The person switches one of them off, which saves a decision.
            let off = w::CapabilityGrant {
                device_id: "laptop".into(),
                name: "work.read".into(),
                granted: false,
                ..Default::default()
            };
            grants::set(actor, off).await?;
            // The eyes are switched on and a body loads, both declared now for
            // the first time.
            join(
                actor,
                vec![
                    default(capability("work.read")),
                    default(capability("body.motion")),
                    default(sense()),
                ],
            )
            .await?;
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
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;

    // The decision is what the next start reads, and the defaults stay defaults.
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    host.call(|actor| {
        Box::pin(async move {
            actor.managed_device = Some(ClientId::try_from("laptop".to_owned())?);
            let default = |capability: w::Capability| w::Capability {
                default_granted: true,
                ..capability
            };
            join(
                actor,
                vec![
                    default(capability("work.read")),
                    default(capability("body.motion")),
                ],
            )
            .await?;
            assert!(actor.devices["laptop"].offers("body.motion"));
            assert!(!actor.devices["laptop"].offers("work.read"));
            Ok(())
        })
    })
    .await?;
    host.shutdown.cancel();
    running.await?;
    Ok(())
}

/// The grants kept for a device are the person's decisions, by key: what a saved
/// list held is taken, and every key the device declared and the list did not
/// hold is recorded as switched off. That is what keeps a switch the person moved
/// off from coming back on: the key was granted by default here — through
/// `ENE_HOST_DEVICE_CAPABILITIES` or the managed body — and only its absence from
/// the list says the person moved it.
#[tokio::test]
async fn the_grant_migration_records_old_lists_as_decisions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (host, running) = Actor::start(root.path().to_owned()).await?;
    let (laptop, tablet) = host
        .call(|actor| {
            Box::pin(async move {
                // What each device declared: its body, its eyes, a tool of the
                // work folder, and two plugins' groups.
                let declared = json!([
                    ["body.motion", "{}"],
                    ["body.look_at", "{}"],
                    ["eye.watch", "{}"],
                    ["work.read", "{}"],
                    ["work.write", "{}"],
                    ["plugin.foo.click", "{}"],
                    ["plugin.foo.wave", "{}"],
                    ["plugin.bar.poke", "{}"],
                    ["plugin.baz.one", "{}"],
                    ["plugin.baz.two", "{}"],
                ])
                .to_string();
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
                let laptop = store::get::<std::collections::BTreeMap<String, bool>>(
                    &mut db,
                    "device_grant",
                    "laptop",
                )
                .await?
                .ok_or_else(|| anyhow::anyhow!("the record is kept"))?;
                // A device the person never switched anything on keeps no
                // decisions at all, so its defaults still decide.
                let tablet = store::get::<std::collections::BTreeMap<String, bool>>(
                    &mut db,
                    "device_grant",
                    "tablet",
                )
                .await?;
                Ok((laptop, tablet))
            })
        })
        .await?;
    host.shutdown.cancel();
    running.await?;
    let granted = |name: &str| laptop.get(name).copied();
    assert_eq!(granted("work.read"), Some(true), "what the list held");
    assert_eq!(granted("eye.sense"), Some(true), "the eyes, renamed");
    assert_eq!(granted("eye.watch"), None, "the old name is gone");
    assert_eq!(granted("plugin.baz"), Some(true), "a group of two tools");
    // A group granted by default, and switched off: the list holds none of its
    // tools, which is the whole of what says so.
    assert_eq!(
        granted("plugin.foo"),
        Some(false),
        "the group, switched off"
    );
    assert_eq!(granted("plugin.bar"), Some(false), "another group");
    for off in ["body.motion", "body.look_at", "work.write"] {
        assert_eq!(granted(off), Some(false), "{off} was switched off");
    }
    assert_eq!(
        tablet, None,
        "a device with nothing saved keeps no decision"
    );
    Ok(())
}
