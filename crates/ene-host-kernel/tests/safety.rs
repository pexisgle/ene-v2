//! The five safety invariants, plus the `head_pinned` boundary.
//!
//! Every test drives the real kernel through the public API and reads only what
//! the plugins were shown, so the invariants are checked as behaviour.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::assert_is_empty)]

mod support;

use ene_domain::{
    id::{CompanionId, PluginId},
    safety::{
        Answerer, ApprovalAnswer, InteractionChoice, InteractionChoiceStyle, Stimulus,
        StimulusKind, StimulusPatch, ToolApprovalContext,
    },
    types::{LocalizedText, Risk, SpeakerKind, ToolExposure, Urgency},
};
use ene_host_kernel::{
    BeforeToolDecision, InteractionAnswer,
    plugins::{OnStimulusOutcome, PluginRegistry},
};
use ene_plugin_abi::{
    descriptor::{HookEvent, HookSubscription, PluginDescriptor},
    hooks::{AskRequest, BeforeToolVerdict, EraseScope, OnStimulusOutput, ToolOutcome},
    host::{Extension, HostPlugin},
};
use ene_protocol::control::{ServerControlMessage, TurnPhase};
use ene_store::{CoreStore, plugin_kv::DATA_CLASS_CONVERSATION, timeline::NewMessage};
use serde_json::{Map, json};
use std::{collections::BTreeMap, sync::Arc};
use support::*;
use tokio_util::sync::CancellationToken;

/// A registry over a fresh in-memory store, with the given plugins registered;
/// `true` marks a bundled plugin, whose pinned tools start approved.
async fn registry_of(plugins: Vec<(Arc<FakePlugin>, bool)>) -> Arc<PluginRegistry> {
    let store = CoreStore::open_in_memory().await.expect("memory store");
    let registry = Arc::new(
        PluginRegistry::load(store, ene_store::credentials::SecretStore::memory())
            .await
            .expect("plugin registry"),
    );
    for (plugin, bundled) in plugins {
        registry
            .register(plugin, bundled)
            .await
            .expect("registered");
    }
    registry
}

/// One `Ask` a test hook answers with, and the wider choices it offers.
fn ask(reason: &str, answerer: Answerer, choices: &[&str]) -> BeforeToolVerdict {
    BeforeToolVerdict::Ask(AskRequest {
        reason: LocalizedText::Plain(reason.to_owned()),
        answerer,
        choices: choices
            .iter()
            .map(|id| InteractionChoice {
                id: (*id).to_owned(),
                label: LocalizedText::Plain((*id).to_owned()),
                style: InteractionChoiceStyle::Primary,
                detail: None,
            })
            .collect(),
    })
}

/// The context of a second run, where the hooks are told who answered.
fn answered(answerer: Answerer, choice_id: Option<&str>) -> ToolApprovalContext {
    ToolApprovalContext {
        answer: Some(ApprovalAnswer {
            answerer,
            choice_id: choice_id.map(str::to_owned),
        }),
        ..approval_context()
    }
}

/// What the chain asks before anyone has answered.
async fn asked(registry: &PluginRegistry) -> BeforeToolDecision {
    registry
        .run_before_tool(
            &frozen_call(),
            &approval_context(),
            &CancellationToken::new(),
        )
        .await
}

/// What the chain decides on the second run, once someone answered.
async fn answered_run(
    registry: &PluginRegistry,
    answer: ToolApprovalContext,
) -> BeforeToolDecision {
    registry
        .run_before_tool(&frozen_call(), &answer, &CancellationToken::new())
        .await
}

fn observation(urgency: Urgency) -> Stimulus {
    Stimulus {
        expires_at: None,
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
            .answering_before_tool(vec![BeforeToolVerdict::Allow]),
    );
    let deny = Arc::new(
        FakePlugin::hook("b.deny")
            .registering_on(&[HookEvent::BeforeTool], false, 200)
            .answering_before_tool(vec![BeforeToolVerdict::Deny {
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
            .answering_before_tool(vec![BeforeToolVerdict::Deny {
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
async fn an_ask_earlier_in_the_chain_never_hides_a_later_deny() {
    let earlier = Arc::new(
        FakePlugin::hook("a.ask")
            .registering_on(&[HookEvent::BeforeTool], false, 100)
            .answering_before_tool(vec![ask("メールを送ってよいか", Answerer::Companion, &[])]),
    );
    let deny = Arc::new(
        FakePlugin::hook("b.deny")
            .registering_on(&[HookEvent::BeforeTool], false, 200)
            .answering_before_tool(vec![BeforeToolVerdict::Deny {
                reason: "決済は取り消せません".to_owned(),
            }]),
    );
    let registry = registry_of(vec![(earlier, true), (deny, true)]).await;

    let decision = registry
        .run_before_tool(
            &frozen_call(),
            &approval_context(),
            &CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(decision, BeforeToolDecision::Deny(_)),
        "one Deny is final, whatever an earlier hook asked: {decision:?}"
    );
}

/// A plugin that declares a critical `before_tool` hook and never implements it.
struct DeclaresOnly;

impl HostPlugin for DeclaresOnly {
    fn descriptor(&self) -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("a.declares"),
            LocalizedText::Plain("declares".to_owned()),
            "1.0.0",
            LocalizedText::Plain("a test plugin".to_owned()),
        );
        descriptor.hooks = vec![HookSubscription {
            event: HookEvent::BeforeTool,
            kinds: Vec::new(),
            critical: true,
            priority: 100,
            timeout_ms: 1_000,
        }];
        descriptor
    }

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }
}

impl Extension for DeclaresOnly {}

#[tokio::test]
async fn a_critical_tool_hook_that_never_answers_refuses_the_call() {
    let store = CoreStore::open_in_memory().await.expect("memory store");
    let registry = PluginRegistry::load(store, ene_store::credentials::SecretStore::memory())
        .await
        .expect("registry");
    registry
        .register(Arc::new(DeclaresOnly), true)
        .await
        .expect("registered");

    let decision = registry
        .run_before_tool(
            &frozen_call(),
            &approval_context(),
            &CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(decision, BeforeToolDecision::Deny(_)),
        "a critical hook that says nothing must fail closed: {decision:?}"
    );
}

/// The two hooks tests 3 to 5 use: one the companion may answer, offering a
/// wider choice, then one only the person may answer.
fn two_asks(
    first: Vec<BeforeToolVerdict>,
    second: Vec<BeforeToolVerdict>,
) -> Vec<(Arc<FakePlugin>, bool)> {
    vec![
        (
            Arc::new(
                FakePlugin::hook(APPROVAL)
                    .registering_on(&[HookEvent::BeforeTool], true, 100)
                    .answering_before_tool(first),
            ),
            true,
        ),
        (
            Arc::new(
                FakePlugin::hook(PAYMENT)
                    .registering_on(&[HookEvent::BeforeTool], true, 200)
                    .answering_before_tool(second),
            ),
            true,
        ),
    ]
}

const APPROVAL: &str = "a.approval";
const PAYMENT: &str = "b.payment";

#[tokio::test]
async fn two_asks_become_one_confirmation_the_person_must_answer() {
    let registry = registry_of(two_asks(
        vec![ask(
            "作業フォルダーの外に書きます",
            Answerer::Companion,
            &["folder"],
        )],
        vec![ask("支払います", Answerer::User, &[])],
    ))
    .await;

    let decision = registry
        .run_before_tool(
            &frozen_call(),
            &approval_context(),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(
        decision,
        BeforeToolDecision::Ask {
            answerer: Answerer::User,
            reasons: vec![
                LocalizedText::Plain("作業フォルダーの外に書きます".to_owned()),
                LocalizedText::Plain("支払います".to_owned()),
            ],
            choices: vec![InteractionChoice {
                id: "a.approval/folder".to_owned(),
                label: LocalizedText::Plain("folder".to_owned()),
                style: InteractionChoiceStyle::Primary,
                detail: None,
            }],
        },
        "one card asks both, in hook order, and only the person can answer it"
    );
}

#[tokio::test]
async fn the_persons_own_answer_settles_every_ask() {
    let registry = registry_of(two_asks(
        vec![
            ask(
                "作業フォルダーの外に書きます",
                Answerer::Companion,
                &["folder"],
            ),
            ask(
                "作業フォルダーの外に書きます",
                Answerer::Companion,
                &["folder"],
            ),
        ],
        vec![
            ask("支払います", Answerer::User, &[]),
            ask("支払います", Answerer::User, &[]),
        ],
    ))
    .await;
    assert!(matches!(
        asked(&registry).await,
        BeforeToolDecision::Ask { .. }
    ));

    let decision = answered_run(
        &registry,
        answered(Answerer::User, Some("a.approval/folder")),
    )
    .await;
    assert_eq!(
        decision,
        BeforeToolDecision::Allow,
        "the person answered both asks, so nothing is left to ask"
    );
}

#[tokio::test]
async fn a_companion_answer_leaves_the_persons_ask_open() {
    let registry = registry_of(two_asks(
        vec![
            ask(
                "作業フォルダーの外に書きます",
                Answerer::Companion,
                &["folder"],
            ),
            ask(
                "作業フォルダーの外に書きます",
                Answerer::Companion,
                &["folder"],
            ),
        ],
        vec![
            ask("支払います", Answerer::User, &[]),
            ask("支払います", Answerer::User, &[]),
        ],
    ))
    .await;
    assert!(matches!(
        asked(&registry).await,
        BeforeToolDecision::Ask { .. }
    ));

    let decision = answered_run(&registry, answered(Answerer::Companion, None)).await;
    assert_eq!(
        decision,
        BeforeToolDecision::Ask {
            answerer: Answerer::User,
            reasons: vec![LocalizedText::Plain("支払います".to_owned())],
            choices: Vec::new(),
        },
        "the head may only absorb what it was asked to absorb"
    );
}

#[tokio::test]
async fn a_deny_on_the_second_run_still_refuses_an_answered_call() {
    let registry = registry_of(two_asks(
        vec![BeforeToolVerdict::Allow, BeforeToolVerdict::Allow],
        vec![
            ask("支払います", Answerer::User, &[]),
            BeforeToolVerdict::Deny {
                reason: "残高が足りません".to_owned(),
            },
        ],
    ))
    .await;
    assert!(matches!(
        asked(&registry).await,
        BeforeToolDecision::Ask { .. }
    ));

    let decision = answered_run(&registry, answered(Answerer::User, None)).await;
    assert_eq!(
        decision,
        BeforeToolDecision::Deny("残高が足りません".to_owned()),
        "an answer never overrules a veto that arrives with it"
    );
}

#[tokio::test]
async fn a_critical_plugin_that_went_down_refuses_an_answered_call() {
    let registry = registry_of(two_asks(
        vec![BeforeToolVerdict::Allow],
        vec![BeforeToolVerdict::Allow],
    ))
    .await;
    registry.mark_tripped(&PluginId::from(APPROVAL), "the breaker stopped it");

    let decision = answered_run(&registry, answered(Answerer::User, None)).await;
    assert!(
        matches!(decision, BeforeToolDecision::Deny(ref reason) if reason.contains(APPROVAL)),
        "an answer does not let a critical guard off the hook: {decision:?}"
    );
}

#[tokio::test]
async fn a_hook_sees_only_the_choice_it_offered() {
    let approval = Arc::new(
        FakePlugin::hook(APPROVAL)
            .registering_on(&[HookEvent::BeforeTool], true, 100)
            .answering_before_tool(vec![
                ask(
                    "作業フォルダーの外に書きます",
                    Answerer::Companion,
                    &["folder"],
                ),
                ask(
                    "作業フォルダーの外に書きます",
                    Answerer::Companion,
                    &["folder"],
                ),
            ]),
    );
    let payment = Arc::new(
        FakePlugin::hook(PAYMENT)
            .registering_on(&[HookEvent::BeforeTool], true, 200)
            .answering_before_tool(vec![
                ask("支払います", Answerer::User, &[]),
                ask("支払います", Answerer::User, &[]),
            ]),
    );
    let registry = registry_of(vec![(approval.clone(), true), (payment.clone(), true)]).await;
    assert!(matches!(
        asked(&registry).await,
        BeforeToolDecision::Ask { .. }
    ));
    let decision = answered_run(
        &registry,
        answered(Answerer::User, Some("a.approval/folder")),
    )
    .await;
    assert_eq!(decision, BeforeToolDecision::Allow);

    let seen = approval.seen_approvals.lock().expect("approvals");
    assert_eq!(seen[0].answer, None, "the first run carries no answer");
    assert_eq!(
        seen[1]
            .answer
            .as_ref()
            .and_then(|answer| answer.choice_id.as_deref()),
        Some("folder"),
        "the hook that offered the choice gets it back under its own name"
    );
    let seen = payment.seen_approvals.lock().expect("approvals");
    assert_eq!(
        seen[1]
            .answer
            .as_ref()
            .and_then(|answer| answer.choice_id.as_ref()),
        None,
        "another plugin's choice is never its own permission"
    );
}

#[tokio::test]
async fn a_critical_hook_that_is_not_loaded_refuses_the_call() {
    let store = CoreStore::open_in_memory().await.expect("memory store");
    let approval = Arc::new(
        FakePlugin::hook("ene.approval")
            .registering_on(&[HookEvent::BeforeTool], true, 100)
            .answering_before_tool(vec![BeforeToolVerdict::Allow]),
    );
    {
        let registry = Arc::new(
            PluginRegistry::load(store.clone(), ene_store::credentials::SecretStore::memory())
                .await
                .expect("registry"),
        );
        registry.register(approval, true).await.expect("registered");
    }

    // A later run where the plugin failed to load: the saved declaration rules.
    let registry = PluginRegistry::load(store, ene_store::credentials::SecretStore::memory())
        .await
        .expect("registry");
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
            .answering_before_tool(vec![BeforeToolVerdict::Allow]),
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
            .answering_before_tool(vec![BeforeToolVerdict::Allow]),
    );
    let registry = registry_of(vec![(approval, true)]).await;
    registry
        .configure(
            &PluginId::from("ene.approval"),
            Map::new(),
            false,
            Vec::new(),
            None,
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
        expires_at: None,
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

    let taken = harness
        .kernel
        .submit_stimulus(
            &ene_domain::id::ClientId::from(CLIENT),
            stimulus_of(StimulusKind::UserText, Urgency::Interrupt, "これを調べて"),
        )
        .await
        .expect("accepted");
    assert!(
        taken,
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
    let dropped = harness
        .kernel
        .submit_stimulus(&ene_domain::id::ClientId::from(CLIENT), stimulus)
        .await
        .expect("accepted, then dropped");
    assert!(!dropped, "the hook dropped it");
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
            None,
        )
        .await
        .expect("the person approved the external plugin's tool");

    assert_eq!(
        names(&registry),
        vec!["memory".to_owned(), "schedule".to_owned()]
    );

    registry
        .configure(
            &PluginId::from("a.bundled"),
            Map::new(),
            false,
            Vec::new(),
            None,
        )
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
    let turn_id = harness.turn_id().await;
    // The turn is now inside the model call.
    tokio::time::timeout(std::time::Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the model call started");

    harness
        .kernel
        .stop_turn(&turn_id)
        .await
        .expect("the turn is running");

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
            .any(|frame| matches!(&frame.message, ServerControlMessage::TurnState(_))),
        "the turn reported its phases"
    );
}

/// Every tool result text the model was handed back.
fn tool_result_text(provider: &FakePlugin) -> String {
    provider
        .requests()
        .iter()
        .flat_map(|request| tool_results(&request.messages))
        .flat_map(|result| result.content)
        .map(|content| content.to_text("[image]"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn a_pinned_tool_runs_and_is_audited_while_a_critical_hook_is_down() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .registering_on(&[HookEvent::AfterTool], false, 100)
            .with_tools(vec![head_tool("memory", false, Risk::ReadOnly, false)]),
    );
    let guard =
        Arc::new(FakePlugin::hook("b.guard").registering_on(&[HookEvent::BeforeTool], true, 100));
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Tool {
            name: "memory",
            arguments: json!({ "key": "favourite" }),
        },
        Step::Text(vec!["覚えておくね"]),
    ]));
    let mut harness = Harness::start_with(vec![provider.clone(), memory.clone(), guard]).await;
    harness
        .plugins
        .mark_tripped(&PluginId::from("b.guard"), "the breaker stopped it");

    let events = harness.exchange("これを覚えて").await;

    let results = tool_result_text(&provider);
    assert!(
        results.contains("の結果"),
        "an approved pinned tool needs no confirmation, so it runs: {results}"
    );
    let audit = memory.seen_after_tool.lock().expect("audit").clone();
    assert_eq!(audit.len(), 1, "the audit still hears of a pinned tool");
    assert_eq!(audit[0].call.tool_name(), "memory");
    assert_eq!(audit[0].outcome, ToolOutcome::Succeeded);
    assert_eq!(ending(&events).0, TurnPhase::Completed);
}

#[tokio::test]
async fn the_head_is_refused_a_tool_it_was_not_given() {
    let unapproved = Arc::new(
        FakePlugin::hook("a.memory")
            .registering_on(&[HookEvent::AfterTool], false, 100)
            .with_tools(vec![head_tool("memory", false, Risk::ReadOnly, false)]),
    );
    let mut work = head_tool("publish", false, Risk::Mutating, false);
    work.exposure = ToolExposure::Work;
    let hands = Arc::new(FakePlugin::hook("b.hands").with_tools(vec![work]));
    let provider = Arc::new(FakePlugin::provider("fake", "fake").with_script(vec![
        Step::Tool {
            name: "memory",
            arguments: json!({ "key": "favourite" }),
        },
        Step::Tool {
            name: "publish",
            arguments: json!({}),
        },
        Step::Text(vec!["できないみたい"]),
    ]));
    let mut harness = Harness::start_with(vec![provider.clone(), unapproved.clone(), hands]).await;
    harness
        .plugins
        .configure(
            &PluginId::from("a.memory"),
            Map::new(),
            true,
            Vec::new(),
            None,
        )
        .await
        .expect("the person approved nothing for the head");

    harness.exchange("これとこれをやって").await;

    let results = tool_result_text(&provider);
    for name in ["memory", "publish"] {
        assert!(
            results.contains(&format!("`{name}` is not a tool the head may call")),
            "a tool the person did not approve, and one that is not pinned at all, are both \
             refused: {results}"
        );
    }
    assert!(
        !results.contains("の結果"),
        "neither tool ever reached a plugin: {results}"
    );
    let audit = unapproved.seen_after_tool.lock().expect("audit");
    assert!(audit.len() == 2 && audit.iter().all(|call| call.outcome == ToolOutcome::Denied));
}

#[tokio::test]
async fn a_critical_stimulus_hook_that_is_down_withholds_an_observation() {
    let watcher = Arc::new(FakePlugin::hook("ene.perception").registering_on(
        &[HookEvent::OnStimulus],
        true,
        100,
    ));
    let registry = registry_of(vec![(watcher, true)]).await;
    registry.mark_tripped(&PluginId::from("ene.perception"), "the breaker stopped it");

    let mut observation = stimulus_of(
        StimulusKind::PresenceObservation,
        Urgency::Queue,
        "エディタに保存していない変更がある",
    );
    assert_eq!(
        registry
            .run_on_stimulus(&mut observation, &CancellationToken::new())
            .await,
        OnStimulusOutcome::Drop,
        "a privacy watcher that is down withholds what it protects"
    );

    let mut words = stimulus_of(StimulusKind::UserText, Urgency::Interrupt, "予定を入れて");
    assert_eq!(
        registry
            .run_on_stimulus(&mut words, &CancellationToken::new())
            .await,
        OnStimulusOutcome::Continue,
        "the person's own words are never dropped"
    );
}

#[tokio::test]
async fn a_critical_stimulus_hook_that_is_not_loaded_withholds_an_observation() {
    let store = CoreStore::open_in_memory().await.expect("memory store");
    {
        let registry = Arc::new(
            PluginRegistry::load(store.clone(), ene_store::credentials::SecretStore::memory())
                .await
                .expect("registry"),
        );
        registry
            .register(
                Arc::new(FakePlugin::hook("ene.perception").registering_on(
                    &[HookEvent::OnStimulus],
                    true,
                    100,
                )),
                true,
            )
            .await
            .expect("registered");
    }

    // A later run where the plugin failed to load: the saved declaration rules.
    let registry = PluginRegistry::load(store, ene_store::credentials::SecretStore::memory())
        .await
        .expect("registry");
    let mut observation = stimulus_of(StimulusKind::PresenceObservation, Urgency::Queue, "画面");
    assert_eq!(
        registry
            .run_on_stimulus(&mut observation, &CancellationToken::new())
            .await,
        OnStimulusOutcome::Drop,
        "an enabled critical watcher that did not load still fails closed"
    );

    let mut words = stimulus_of(StimulusKind::UserText, Urgency::Interrupt, "予定を入れて");
    assert_eq!(
        registry
            .run_on_stimulus(&mut words, &CancellationToken::new())
            .await,
        OnStimulusOutcome::Continue
    );
}

/// One plugin that subscribes to the erase announcement, with its own KV data.
async fn erasing_plugins() -> (Harness, Arc<FakePlugin>, Arc<FakePlugin>) {
    let first = Arc::new(FakePlugin::hook("plugin.a").registering_on(
        &[HookEvent::OnHistoryErased],
        false,
        100,
    ));
    let second = Arc::new(FakePlugin::hook("plugin.b").registering_on(
        &[HookEvent::OnHistoryErased],
        false,
        100,
    ));
    let harness = Harness::start_with(vec![
        Arc::new(FakePlugin::provider("fake", "fake")),
        first.clone(),
        second.clone(),
    ])
    .await;
    for plugin in ["plugin.a", "plugin.b"] {
        harness
            .store
            .kv_set(
                &PluginId::from(plugin),
                "profile",
                DATA_CLASS_CONVERSATION,
                json!({ "name": plugin }).to_string().as_str(),
                "2026-01-01T00:00:00Z",
            )
            .await
            .expect("the plugin keeps something");
    }
    (harness, first, second)
}

#[tokio::test]
async fn erasing_one_plugins_data_never_notifies_another() {
    let (harness, first, second) = erasing_plugins().await;

    harness
        .kernel
        .erase_plugin_data(&PluginId::from("plugin.a"), None)
        .await
        .expect("the plugin's data is erased");

    let seen = first.seen_erasures.lock().expect("erasures").clone();
    assert_eq!(seen.len(), 1, "the plugin is told once");
    assert_eq!(seen[0].scope, EraseScope::All);
    assert_eq!(seen[0].companion_id, None);
    assert!(
        second.seen_erasures.lock().expect("erasures").is_empty(),
        "resetting one plugin's data is not a reason to disturb the rest"
    );
    assert!(
        harness
            .store
            .kv_get(&PluginId::from("plugin.a"), "profile")
            .await
            .expect("kv")
            .is_none(),
        "everything the plugin kept is gone"
    );
    assert!(
        harness
            .store
            .kv_get(&PluginId::from("plugin.b"), "profile")
            .await
            .expect("kv")
            .is_some(),
        "the other plugin keeps its own data"
    );
}

#[tokio::test]
async fn erasing_one_companions_plugin_data_keeps_the_plugins_other_data() {
    let (harness, first, second) = erasing_plugins().await;
    let companion = CompanionId::from(COMPANION);

    harness
        .kernel
        .erase_plugin_data(&PluginId::from("plugin.a"), Some(&companion))
        .await
        .expect("the companion's data is announced");

    let seen = first.seen_erasures.lock().expect("erasures").clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].scope, EraseScope::Conversation);
    assert_eq!(seen[0].companion_id.as_ref(), Some(&companion));
    assert!(
        second.seen_erasures.lock().expect("erasures").is_empty(),
        "only the plugin whose data was reset is told"
    );
    assert!(
        harness
            .store
            .kv_get(&PluginId::from("plugin.a"), "profile")
            .await
            .expect("kv")
            .is_some(),
        "one companion's erase never wipes what the other companions need"
    );
}

#[tokio::test]
async fn erasing_the_data_of_an_unknown_plugin_is_refused() {
    let (harness, ..) = erasing_plugins().await;
    let refusal = harness
        .kernel
        .erase_plugin_data(&PluginId::from("plugin.gone"), None)
        .await
        .expect_err("the host never heard of that plugin");
    assert_eq!(refusal.reason, ene_domain::types::ErrorReason::NotFound);
}

#[tokio::test]
async fn a_plugin_that_is_off_or_down_refuses_its_actions() {
    let plugin = Arc::new(FakePlugin::hook("a.dashboard"));
    let registry = registry_of(vec![(plugin, true)]).await;
    let id = PluginId::from("a.dashboard");
    registry
        .invoke_action(&id, "refresh", json!({}))
        .await
        .expect("a healthy plugin answers its action");

    registry
        .configure(&id, Map::new(), false, Vec::new(), None)
        .await
        .expect("the person turned it off");
    let off = registry
        .invoke_action(&id, "refresh", json!({}))
        .await
        .expect_err("a plugin that is off takes no action");
    assert_eq!(off.reason, ene_domain::types::ErrorReason::Conflict);

    registry
        .configure(&id, Map::new(), true, Vec::new(), None)
        .await
        .expect("the person turned it back on");
    registry.mark_tripped(&id, "the breaker stopped it");
    let down = registry
        .invoke_action(&id, "refresh", json!({}))
        .await
        .expect_err("a tripped plugin takes no action");
    assert_eq!(down.reason, ene_domain::types::ErrorReason::Unavailable);
}

#[tokio::test]
async fn a_call_the_person_stopped_is_audited_as_cancelled() {
    let gates = Gates::new();
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .registering_on(&[HookEvent::AfterTool], false, 100)
            .with_tools(vec![head_tool("memory", false, Risk::ReadOnly, false)]),
    );
    memory.hold_tools(gates.clone());
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Tool {
            name: "memory",
            arguments: json!({ "key": "favourite" }),
        }]),
    );
    let mut harness = Harness::start_with(vec![provider, memory.clone()]).await;
    harness.send("これを覚えて").await;
    let turn_id = harness.turn_id().await;
    tokio::time::timeout(std::time::Duration::from_secs(10), gates.wait_started())
        .await
        .expect("the tool call started");

    harness
        .kernel
        .stop_turn(&turn_id)
        .await
        .expect("the turn is running");
    assert_eq!(ending(&harness.turn_events().await).0, TurnPhase::Stopped);

    let audit = memory.seen_after_tool.lock().expect("audit").clone();
    assert_eq!(audit.len(), 1, "the stopped call is still audited");
    assert_eq!(audit[0].outcome, ToolOutcome::Cancelled);
}
