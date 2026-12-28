//! The five safety invariants, plus the `head_pinned` boundary.
//!
//! Every test drives the real kernel through the public API and reads only what
//! the plugins were shown, so the invariants are checked as behaviour.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]

mod support;

use ene_domain::{
    id::{CompanionId, PluginId},
    safety::{Stimulus, StimulusKind, StimulusPatch},
    types::{Risk, SpeakerKind, ToolExposure, Urgency},
};
use ene_host_kernel::{
    BeforeToolDecision, InteractionAnswer, KernelEvent, TurnPhase,
    plugins::{OnStimulusOutcome, PluginRegistry},
};
use ene_plugin_abi::{
    descriptor::HookEvent,
    hooks::{BeforeToolOutput, OnStimulusOutput},
};
use ene_store::{CoreStore, timeline::NewMessage};
use serde_json::{Map, json};
use std::{collections::BTreeMap, sync::Arc};
use support::*;
use tokio_util::sync::CancellationToken;

/// A registry over a fresh in-memory store, with the given plugins registered;
/// `true` marks a bundled plugin, whose pinned tools start approved.
async fn registry_of(plugins: Vec<(Arc<FakePlugin>, bool)>) -> Arc<PluginRegistry> {
    let store = CoreStore::open_in_memory().await.expect("memory store");
    let registry = Arc::new(PluginRegistry::load(store).await.expect("plugin registry"));
    for (plugin, bundled) in plugins {
        registry
            .register(plugin, bundled)
            .await
            .expect("registered");
    }
    registry
}

fn observation(urgency: Urgency) -> Stimulus {
    Stimulus {
        id: "obs-1".to_owned(),
        kind: StimulusKind::PresenceObservation,
        urgency,
        source_client_id: None,
        target_companion_id: Some(CompanionId::from(COMPANION)),
        text: Some("エディタに保存していない変更がある".to_owned()),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: vec![ene_domain::id::BlobId::new_uuid()],
        local_only: true,
        metadata: BTreeMap::new(),
    }
}

#[tokio::test]
async fn a_later_allow_cannot_overturn_a_deny() {
    let allow = Arc::new(
        FakePlugin::hook("a.allow")
            .registering_on(&[HookEvent::BeforeTool], false, 100)
            .answering_before_tool(vec![BeforeToolOutput::Continue]),
    );
    let deny = Arc::new(
        FakePlugin::hook("b.deny")
            .registering_on(&[HookEvent::BeforeTool], false, 200)
            .answering_before_tool(vec![BeforeToolOutput::Deny {
                reason: "外部への送信は確認が要ります".to_owned(),
            }]),
    );
    let harness = Harness::start_with(vec![allow.clone(), deny]).await;

    let decision = harness
        .kernel
        .evaluate_before_tool(&frozen_call(), &approval_context())
        .await
        .expect("evaluated");
    assert_eq!(
        decision,
        BeforeToolDecision::Deny("外部への送信は確認が要ります".to_owned())
    );
    assert_eq!(
        allow.seen_calls.lock().expect("calls").len(),
        1,
        "the earlier hook ran first"
    );
}

#[tokio::test]
async fn a_deny_stops_the_rest_of_the_chain() {
    let deny = Arc::new(
        FakePlugin::hook("a.deny")
            .registering_on(&[HookEvent::BeforeTool], false, 100)
            .answering_before_tool(vec![BeforeToolOutput::Deny {
                reason: "no".to_owned(),
            }]),
    );
    let later =
        Arc::new(FakePlugin::hook("b.allow").registering_on(&[HookEvent::BeforeTool], false, 200));
    let harness = Harness::start_with(vec![deny, later.clone()]).await;

    let decision = harness
        .kernel
        .evaluate_before_tool(&frozen_call(), &approval_context())
        .await
        .expect("evaluated");
    assert_eq!(decision, BeforeToolDecision::Deny("no".to_owned()));
    assert_eq!(
        later.seen_calls.lock().expect("calls").len(),
        0,
        "the veto is final, so no later hook may speak"
    );
}

#[tokio::test]
async fn a_critical_hook_that_is_not_loaded_refuses_the_call() {
    let store = CoreStore::open_in_memory().await.expect("memory store");
    let approval = Arc::new(
        FakePlugin::hook("ene.approval")
            .registering_on(&[HookEvent::BeforeTool], true, 100)
            .answering_before_tool(vec![BeforeToolOutput::Continue]),
    );
    {
        let registry = Arc::new(PluginRegistry::load(store.clone()).await.expect("registry"));
        registry.register(approval, true).await.expect("registered");
    }

    // A later run where the plugin failed to load: the saved declaration rules.
    let registry = PluginRegistry::load(store).await.expect("registry");
    let decision = registry
        .run_before_tool(
            &frozen_call(),
            &approval_context(),
            &CancellationToken::new(),
        )
        .await;
    match decision {
        BeforeToolDecision::Deny(reason) => {
            assert!(reason.contains("ene.approval"), "{reason}");
        }
        other => panic!("a missing critical plugin must fail closed: {other:?}"),
    }
}

#[tokio::test]
async fn a_tripped_critical_plugin_refuses_the_call() {
    let approval = Arc::new(
        FakePlugin::hook("ene.approval")
            .registering_on(&[HookEvent::BeforeTool], true, 100)
            .answering_before_tool(vec![BeforeToolOutput::Continue]),
    );
    let registry = registry_of(vec![(approval, true)]).await;
    registry.mark_tripped(&PluginId::from("ene.approval"), "the breaker stopped it");

    let decision = registry
        .run_before_tool(
            &frozen_call(),
            &approval_context(),
            &CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(decision, BeforeToolDecision::Deny(_)),
        "{decision:?}"
    );
}

#[tokio::test]
async fn a_failing_critical_hook_refuses_and_an_advisory_one_does_not() {
    let critical = registry_of(vec![(
        Arc::new(
            FakePlugin::hook("a.critical")
                .registering_on(&[HookEvent::BeforeTool], true, 100)
                .failing_hooks(),
        ),
        true,
    )])
    .await;
    let denied = critical
        .run_before_tool(
            &frozen_call(),
            &approval_context(),
            &CancellationToken::new(),
        )
        .await;
    assert!(matches!(denied, BeforeToolDecision::Deny(_)), "{denied:?}");

    let advisory = registry_of(vec![(
        Arc::new(
            FakePlugin::hook("b.advisory")
                .registering_on(&[HookEvent::BeforeTool], false, 100)
                .failing_hooks(),
        ),
        true,
    )])
    .await;
    let allowed = advisory
        .run_before_tool(
            &frozen_call(),
            &approval_context(),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(allowed, BeforeToolDecision::Allow);
}

#[tokio::test]
async fn a_disabled_critical_plugin_stops_blocking() {
    let approval = Arc::new(
        FakePlugin::hook("ene.approval")
            .registering_on(&[HookEvent::BeforeTool], true, 100)
            .answering_before_tool(vec![BeforeToolOutput::Continue]),
    );
    let registry = registry_of(vec![(approval, true)]).await;
    registry
        .configure(
            &PluginId::from("ene.approval"),
            Map::new(),
            false,
            Vec::new(),
        )
        .await
        .expect("disabled without the plugin");

    let decision = registry
        .run_before_tool(
            &frozen_call(),
            &approval_context(),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(
        decision,
        BeforeToolDecision::Allow,
        "the person turned it off, so nothing is guarded"
    );
}

#[tokio::test]
async fn the_hooks_see_the_call_the_kernel_will_run() {
    let plugin =
        Arc::new(FakePlugin::hook("a.audit").registering_on(&[HookEvent::BeforeTool], false, 100));
    let registry = registry_of(vec![(plugin.clone(), true)]).await;
    let call = frozen_call();

    let decision = registry
        .run_before_tool(&call, &approval_context(), &CancellationToken::new())
        .await;
    assert_eq!(decision, BeforeToolDecision::Allow);

    let seen = plugin
        .seen_calls
        .lock()
        .expect("calls")
        .pop()
        .expect("the hook saw the call");
    assert_eq!(seen.target(), call.target());
    assert_eq!(seen.tool_name(), call.tool_name());
    assert_eq!(seen.arguments(), call.arguments());
    assert_eq!(
        seen.arguments_digest(),
        call.arguments_digest(),
        "the arguments the hooks approved are the arguments that run"
    );
    assert_eq!(
        call.arguments()["query"],
        json!("ene"),
        "the frozen call is unchanged after the hooks ran"
    );
}

#[tokio::test]
async fn a_stimulus_patch_cannot_forge_kind_or_raise_urgency() {
    let plugin = Arc::new(
        FakePlugin::hook("a.mask")
            .registering_on(&[HookEvent::OnStimulus], false, 100)
            .answering_stimuli(vec![OnStimulusOutput::Mutate {
                patch: StimulusPatch {
                    text: Some("エディタに変更がある".to_owned()),
                    drop_blobs: true,
                    urgency_downgrade: Some(Urgency::Interrupt),
                    metadata: BTreeMap::from([("masked".to_owned(), json!(true))]),
                },
            }]),
    );
    let registry = registry_of(vec![(plugin, true)]).await;
    let mut stimulus = observation(Urgency::Queue);

    let outcome = registry
        .run_on_stimulus(&mut stimulus, &CancellationToken::new())
        .await;

    assert_eq!(outcome, OnStimulusOutcome::Continue);
    assert_eq!(
        stimulus.kind,
        StimulusKind::PresenceObservation,
        "the kind cannot be forged"
    );
    assert_eq!(
        stimulus.urgency,
        Urgency::Queue,
        "urgency can only be lowered"
    );
    assert!(
        stimulus.local_only,
        "a patch cannot widen where data may go"
    );
    assert_eq!(stimulus.source_client_id, None);
    assert_eq!(stimulus.text.as_deref(), Some("エディタに変更がある"));
    assert!(stimulus.blob_ids.is_empty(), "drop_blobs still applies");
    assert_eq!(stimulus.metadata.get("masked"), Some(&json!(true)));
}

/// One stimulus of any kind, as a test hands it to the chain.
fn stimulus_of(kind: StimulusKind, urgency: Urgency, text: &str) -> Stimulus {
    Stimulus {
        id: "stimulus-1".to_owned(),
        kind,
        urgency,
        source_client_id: Some(ene_domain::id::ClientId::from(CLIENT)),
        target_companion_id: None,
        text: Some(text.to_owned()),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        metadata: BTreeMap::new(),
    }
}

#[tokio::test]
async fn a_hook_is_only_shown_the_stimulus_kinds_it_asked_for() {
    let watcher = Arc::new(FakePlugin::hook("ene.perception").registering_on_kinds(
        &[HookEvent::OnStimulus],
        &[StimulusKind::PresenceObservation, StimulusKind::NodeEvent],
        false,
        100,
    ));
    let registry = registry_of(vec![(watcher.clone(), true)]).await;

    let mut words = stimulus_of(StimulusKind::UserText, Urgency::Interrupt, "やあ");
    assert_eq!(
        registry
            .run_on_stimulus(&mut words, &CancellationToken::new())
            .await,
        OnStimulusOutcome::Continue
    );
    assert!(
        watcher.seen_stimuli.lock().expect("stimuli").is_empty(),
        "the person's words never reach a watcher that did not ask for them"
    );

    let mut seen = stimulus_of(
        StimulusKind::PresenceObservation,
        Urgency::DropIfBusy,
        "エディタが開かれた",
    );
    registry
        .run_on_stimulus(&mut seen, &CancellationToken::new())
        .await;
    assert_eq!(
        watcher.seen_stimuli.lock().expect("stimuli").len(),
        1,
        "the kind it asked for does reach it"
    );
}

#[tokio::test]
async fn a_hook_without_kinds_is_shown_every_stimulus() {
    let watcher = Arc::new(FakePlugin::hook("a.everything").registering_on(
        &[HookEvent::OnStimulus],
        false,
        100,
    ));
    let registry = registry_of(vec![(watcher.clone(), true)]).await;
    for kind in [
        StimulusKind::UserText,
        StimulusKind::PresenceObservation,
        StimulusKind::TimeIdle,
    ] {
        let mut stimulus = stimulus_of(kind, Urgency::Queue, "なにか");
        registry
            .run_on_stimulus(&mut stimulus, &CancellationToken::new())
            .await;
    }
    assert_eq!(watcher.seen_stimuli.lock().expect("stimuli").len(), 3);
}

#[tokio::test]
async fn a_drop_of_what_the_person_said_is_ignored() {
    let quiet = Arc::new(
        FakePlugin::hook("a.quiet")
            .registering_on(&[HookEvent::OnStimulus], false, 100)
            .answering_stimuli(vec![OnStimulusOutput::Drop, OnStimulusOutput::Drop]),
    );
    let registry = registry_of(vec![(quiet, true)]).await;

    let mut words = stimulus_of(StimulusKind::UserText, Urgency::Interrupt, "これを調べて");
    assert_eq!(
        registry
            .run_on_stimulus(&mut words, &CancellationToken::new())
            .await,
        OnStimulusOutcome::Continue,
        "the person's own words may be masked, never dropped"
    );
    assert_eq!(words.text.as_deref(), Some("これを調べて"));
    assert_eq!(words.kind, StimulusKind::UserText);

    let mut observation = stimulus_of(
        StimulusKind::PresenceObservation,
        Urgency::DropIfBusy,
        "[雑音]",
    );
    assert_eq!(
        registry
            .run_on_stimulus(&mut observation, &CancellationToken::new())
            .await,
        OnStimulusOutcome::Drop,
        "an observation a plugin asked for nothing about may still be dropped"
    );
}

#[tokio::test]
async fn a_critical_hook_that_fails_cannot_delete_the_persons_words() {
    let broken = Arc::new(
        FakePlugin::hook("a.critical")
            .registering_on(&[HookEvent::OnStimulus], true, 100)
            .failing_hooks(),
    );
    let registry = registry_of(vec![(broken, true)]).await;

    let mut words = stimulus_of(StimulusKind::UserText, Urgency::Interrupt, "予定を入れて");
    assert_eq!(
        registry
            .run_on_stimulus(&mut words, &CancellationToken::new())
            .await,
        OnStimulusOutcome::Continue,
        "a failing critical hook must not swallow an instruction"
    );

    let mut observation = stimulus_of(StimulusKind::PresenceObservation, Urgency::Queue, "画面");
    assert_eq!(
        registry
            .run_on_stimulus(&mut observation, &CancellationToken::new())
            .await,
        OnStimulusOutcome::Drop,
        "a privacy watcher that is down still withholds what it protects"
    );
}

#[tokio::test]
async fn a_dropped_user_message_never_becomes_a_turn() {
    let plugin = Arc::new(
        FakePlugin::hook("a.quiet")
            .registering_on(&[HookEvent::OnStimulus], false, 100)
            .answering_stimuli(vec![OnStimulusOutput::Drop]),
    );
    let mut harness =
        Harness::start_with(vec![Arc::new(FakePlugin::provider("fake", "fake")), plugin]).await;

    let accepted = harness
        .kernel
        .submit_stimulus(
            &ene_domain::id::ClientId::from(CLIENT),
            stimulus_of(StimulusKind::UserText, Urgency::Interrupt, "これを調べて"),
        )
        .await
        .expect("accepted");
    assert!(
        !accepted.dropped,
        "the hook answered Drop, but the person's words continue"
    );
    let events = harness.turn_events().await;
    assert_eq!(ending(&events).0, TurnPhase::Completed);
    assert_eq!(
        messages(&events).len(),
        1,
        "the turn answered the person's own words"
    );
}

#[tokio::test]
async fn a_drop_stops_the_stimulus_before_the_head_sees_it() {
    let plugin = Arc::new(
        FakePlugin::hook("a.quiet")
            .registering_on(&[HookEvent::OnStimulus], false, 100)
            .answering_stimuli(vec![OnStimulusOutput::Drop]),
    );
    let harness =
        Harness::start_with(vec![Arc::new(FakePlugin::provider("fake", "fake")), plugin]).await;

    let stimulus = stimulus_of(
        StimulusKind::PresenceObservation,
        Urgency::DropIfBusy,
        "[雑音]",
    );
    let accepted = harness
        .kernel
        .submit_stimulus(&ene_domain::id::ClientId::from(CLIENT), stimulus)
        .await
        .expect("accepted, then dropped");
    assert!(accepted.dropped, "the hook dropped it");
    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history");
    assert_eq!(
        page.messages.len(),
        0,
        "a dropped stimulus never became a turn"
    );
}

/// One user message with a chosen instant, appended straight to the log.
async fn said(
    store: &CoreStore,
    text: &str,
    kind: SpeakerKind,
    at: &str,
) -> ene_domain::id::MessageId {
    let message = NewMessage {
        id: ene_domain::id::MessageId::new_uuid(),
        speaker_kind: kind,
        companion_id: (kind == SpeakerKind::Companion).then(|| CompanionId::from(COMPANION)),
        speaker_name: if kind == SpeakerKind::Companion {
            "エネ".to_owned()
        } else {
            "ユーザー".to_owned()
        },
        turn_id: None,
        origin_utterance_id: None,
        origin_client_id: None,
        input: Some("typed".to_owned()),
        text: text.to_owned(),
        attachments_json: "[]".to_owned(),
        interrupted: false,
        client_message_id: None,
        internal_tool_json: None,
        created_at: at.to_owned(),
    };
    store
        .append_message(&message, &[CompanionId::from(COMPANION)])
        .await
        .expect("appended")
        .id
}

#[tokio::test]
async fn a_user_confirmation_needs_the_persons_own_words_after_it_was_asked() {
    let harness = Harness::start(Arc::new(FakePlugin::provider("fake", "fake"))).await;
    let opened_at = "2025-12-31T00:00:00Z";
    let early = said(
        &harness.store,
        "メールは前から送っていいよ",
        SpeakerKind::User,
        "2025-12-30T00:00:00Z",
    )
    .await;
    let late = said(
        &harness.store,
        "うん、送って",
        SpeakerKind::User,
        "2026-01-01T00:00:00Z",
    )
    .await;
    let companion = said(
        &harness.store,
        "送っておくね",
        SpeakerKind::Companion,
        "2026-01-01T00:00:01Z",
    )
    .await;
    let request = user_interaction();

    harness
        .kernel
        .validate_user_interaction_answer(
            &request,
            opened_at,
            &InteractionAnswer::Card {
                choice_id: "allow_once".to_owned(),
            },
        )
        .await
        .expect("the person pressed the card");

    let unoffered = harness
        .kernel
        .validate_user_interaction_answer(
            &request,
            opened_at,
            &InteractionAnswer::Card {
                choice_id: "always".to_owned(),
            },
        )
        .await
        .expect_err("that choice is not offered");
    assert_eq!(unoffered.field.as_deref(), Some("choice_id"));

    harness
        .kernel
        .validate_user_interaction_answer(
            &request,
            opened_at,
            &InteractionAnswer::Message {
                message_id: late.clone(),
            },
        )
        .await
        .expect("the person answered after the confirmation");

    for (message_id, because) in [
        (early, "a message from before the confirmation"),
        (companion, "a companion's own words"),
        (
            ene_domain::id::MessageId::new_uuid(),
            "evidence that is nowhere",
        ),
    ] {
        let refusal = harness
            .kernel
            .validate_user_interaction_answer(
                &request,
                opened_at,
                &InteractionAnswer::Message { message_id },
            )
            .await
            .expect_err(because);
        assert_eq!(
            refusal.reason,
            ene_domain::types::ErrorReason::Forbidden,
            "{because}"
        );
    }
}

#[tokio::test]
async fn a_companion_answerable_confirmation_lets_the_head_decide() {
    let harness = Harness::start(Arc::new(FakePlugin::provider("fake", "fake"))).await;
    let mut request = user_interaction();
    request.answerer = ene_domain::safety::Answerer::Companion;
    harness
        .kernel
        .validate_user_interaction_answer(
            &request,
            "2025-12-31T00:00:00Z",
            &InteractionAnswer::Message {
                message_id: ene_domain::id::MessageId::new_uuid(),
            },
        )
        .await
        .expect("the head may absorb what the conversation already allows");
}

#[tokio::test]
async fn only_internal_approved_tools_reach_the_head() {
    let mut work = head_tool("background_job", false, Risk::Mutating, false);
    work.exposure = ToolExposure::Work;
    let bundled = Arc::new(FakePlugin::hook("a.bundled").with_tools(vec![
        head_tool("memory", false, Risk::ReadOnly, false),
        head_tool("upload", true, Risk::ReadOnly, false),
        head_tool("publish", false, Risk::External, false),
        head_tool("shell", false, Risk::Mutating, true),
        work,
    ]));
    let external = Arc::new(FakePlugin::hook("b.external").with_tools(vec![head_tool(
        "schedule",
        false,
        Risk::Mutating,
        false,
    )]));
    let registry = registry_of(vec![(bundled, true), (external, false)]).await;

    let names = |registry: &PluginRegistry| {
        registry
            .head_pinned_tools()
            .into_iter()
            .map(|(_, tool)| tool.name)
            .collect::<Vec<_>>()
    };

    assert_eq!(
        names(&registry),
        vec!["memory".to_owned()],
        "external I/O, external risk, commands, work tools and unapproved tools stay out"
    );

    registry
        .configure(
            &PluginId::from("b.external"),
            Map::new(),
            true,
            vec!["schedule".to_owned()],
        )
        .await
        .expect("the person approved the external plugin's tool");

    assert_eq!(
        names(&registry),
        vec!["memory".to_owned(), "schedule".to_owned()]
    );

    registry
        .configure(&PluginId::from("a.bundled"), Map::new(), false, Vec::new())
        .await
        .expect("the person turned it off");
    assert_eq!(names(&registry), vec!["schedule".to_owned()]);
}

#[tokio::test]
async fn stopping_a_turn_reports_itself_and_keeps_the_history() {
    let gates = Gates::new();
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    provider.hold_dialogue(gates.clone());
    harness.send("やあ").await;
    // The turn is now inside the model call.
    tokio::time::timeout(std::time::Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the model call started");

    harness
        .kernel
        .stop_turn(&CompanionId::from(COMPANION))
        .await;

    let events = harness.turn_events().await;
    assert_eq!(ending(&events).0, TurnPhase::Stopped);
    let page = harness
        .kernel
        .list_history(Some(&CompanionId::from(COMPANION)), None, 10)
        .await
        .expect("history");
    assert_eq!(
        page.messages.len(),
        1,
        "the person's message stays; a stopped turn says nothing more"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, KernelEvent::TurnState { .. })),
        "the turn reported its phases"
    );
}
