//! The safety invariants the kernel enforces: the strictest verdict wins, a
//! critical guard fails closed, the person's own answer is what lets a confirmed
//! call run, and the stimulus chain can neither forge nor swallow words.
//!
//! Every test drives the real registry or the real kernel and reads only what the
//! plugins were shown, so a widened boundary fails here.

#![expect(
    clippy::expect_used,
    reason = "test helpers outside #[test] bodies panic on setup failure"
)]

mod support;

use ene_domain::{
    id::{ClientId, CompanionId, PluginId},
    safety::{
        Answerer, ApprovalAnswer, InteractionChoice, InteractionChoiceStyle, Stimulus,
        StimulusKind, StimulusPatch, ToolApprovalContext,
    },
    types::{LocalizedText, Risk, ToolExposure, Urgency},
};
use ene_host_kernel::{
    BeforeToolDecision,
    models::ModelRouter,
    plugins::{
        EraseGeneration, KernelEnvironment, OnStimulusOutcome, PluginRegistry, StimulusHandle,
    },
};
use ene_plugin_abi::{
    descriptor::{HookEvent, HookSubscription, PluginDescriptor},
    hooks::{AskRequest, BeforeToolVerdict, OnStimulusOutput, ToolOutcome},
    host::{Extension, HostContext, HostPlugin, PluginHandle, RpcError, SessionExports},
};
use ene_protocol::control::TurnPhase;
use ene_store::{CoreStore, SettingsStore, credentials::SecretStore};
use serde_json::{Map, json};
use std::{collections::BTreeMap, sync::Arc};
use support::*;
use tokio_util::sync::CancellationToken;

/// A registry over a fresh in-memory store, with every plugin registered as
/// bundled, so its pinned tools start approved.
async fn registry(plugins: Vec<Arc<FakePlugin>>) -> Arc<PluginRegistry> {
    registry_with(plugins.into_iter().map(|plugin| (plugin, true)).collect()).await
}

/// A registry over a fresh in-memory store with the host surface a plugin session
/// is started around. These tests watch what the hooks answer, so they need the
/// sessions running, not a full kernel.
async fn registry_with(plugins: Vec<(Arc<FakePlugin>, bool)>) -> Arc<PluginRegistry> {
    let store = CoreStore::open_in_memory().await.expect("memory store");
    let settings = SettingsStore::memory();
    let registry = Arc::new(
        PluginRegistry::load(store.clone(), settings.clone(), SecretStore::memory())
            .await
            .expect("plugin registry"),
    );
    registry.attach_host(KernelEnvironment {
        store: store.clone(),
        settings: settings.clone(),
        router: Arc::new(ModelRouter::new(
            store,
            settings,
            SecretStore::memory(),
            Arc::clone(&registry),
            None,
        )),
        stimuli: StimulusHandle::default(),
        erasures: EraseGeneration::default(),
    });
    for (plugin, bundled) in plugins {
        registry
            .register(handle(&plugin), bundled)
            .await
            .expect("registered");
    }
    registry
}

/// One `Ask` a test hook answers with, and the choices it offers.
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

/// What the chain decides for one context.
async fn run(registry: &PluginRegistry, context: &ToolApprovalContext) -> BeforeToolDecision {
    registry
        .run_before_tool(&frozen_call(), context, &CancellationToken::new())
        .await
}

/// One observation, which a watcher may withhold but never forge.
fn observation(urgency: Urgency) -> Stimulus {
    Stimulus {
        kind: StimulusKind::PresenceObservation,
        urgency,
        target_companion_id: Some(CompanionId::from(COMPANION)),
        local_only: true,
        blob_ids: vec![ene_domain::id::BlobId::new_uuid()],
        ..typed("obs-1", "エディタに保存していない変更がある")
    }
}

/// A plugin that declares a critical `before_tool` hook and never implements it.
struct DeclaresOnly;

impl DeclaresOnly {
    /// What this plugin declares: one critical `before_tool` hook it never
    /// answers.
    fn descriptor() -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("a.declares"),
            LocalizedText::Plain("declares".to_owned()),
            "1.0.0",
            LocalizedText::Plain("a test plugin".to_owned()),
        );
        descriptor.hooks = vec![HookSubscription::critical(HookEvent::BeforeTool, 1_000)];
        descriptor
    }
}

impl HostPlugin for DeclaresOnly {
    fn descriptor(&self) -> PluginDescriptor {
        Self::descriptor()
    }

    /// A session offering the extension that never answers the hook it declared.
    fn start(
        &self,
        _context: HostContext,
        _settings: Map<String, serde_json::Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        std::future::ready(Ok(
            SessionExports::new().with_extension(Arc::new(DeclaresOnly))
        ))
    }
}

impl Extension for DeclaresOnly {}

/// One `before_tool` hook at a priority, answering one verdict.
fn guard(id: &str, priority: i32, verdict: Option<BeforeToolVerdict>) -> Arc<FakePlugin> {
    Arc::new(
        FakePlugin::hook(id)
            .hearing(&[HookEvent::BeforeTool])
            .priority(priority)
            .answering(Answers::default().before_tool(verdict.into_iter().collect())),
    )
}

/// A critical guard: a `before_tool` hook at a priority, answering in call order.
fn critical_guard(id: &str, priority: i32, verdicts: Vec<BeforeToolVerdict>) -> Arc<FakePlugin> {
    Arc::new(
        FakePlugin::hook(id)
            .hearing(&[HookEvent::BeforeTool])
            .critical()
            .priority(priority)
            .answering(Answers::default().before_tool(verdicts)),
    )
}

/// The chain answers a deny, and every hook answers how often it was asked.
async fn deny_wins(case: &str, first: Arc<FakePlugin>, later: Arc<FakePlugin>, spoken: [usize; 2]) {
    let registry = registry(vec![first.clone(), later.clone()]).await;

    assert_eq!(
        run(&registry, &approval_context()).await,
        BeforeToolDecision::Deny("決済は取り消せません".to_owned()),
        "{case}: one Deny is final"
    );
    assert_eq!(
        [first.calls().len(), later.calls().len()],
        spoken,
        "{case}: what each hook was asked"
    );
}

#[tokio::test]
async fn the_verdict_is_the_strictest_one_and_a_deny_ends_the_chain() {
    let deny = || {
        Some(BeforeToolVerdict::Deny {
            reason: "決済は取り消せません".to_owned(),
        })
    };

    deny_wins(
        "a later allow cannot overturn a deny",
        guard("a.allow", 100, None),
        guard("b.deny", 200, deny()),
        [1, 1],
    )
    .await;
    deny_wins(
        "a deny stops the rest of the chain",
        guard("a.deny", 100, deny()),
        guard("b.allow", 200, None),
        [1, 0],
    )
    .await;
    deny_wins(
        "an ask never hides a later deny",
        guard(
            "a.ask",
            100,
            Some(ask("メールを送ってよいか", Answerer::Companion, &[])),
        ),
        guard("b.deny", 200, deny()),
        [1, 1],
    )
    .await;
}

#[tokio::test]
async fn a_failing_critical_hook_refuses_and_an_advisory_one_does_not() {
    let cases = [
        ("b.critical", true, BeforeToolDecision::Deny(String::new())),
        ("c.advisory", false, BeforeToolDecision::Allow),
    ];
    for (id, critical, expected) in cases {
        let hook = FakePlugin::hook(id)
            .hearing(&[HookEvent::BeforeTool])
            .answering(Answers::default().all_failing());
        let hook = if critical { hook.critical() } else { hook };
        let registry = registry(vec![Arc::new(hook)]).await;

        let decision = run(&registry, &approval_context()).await;

        match expected {
            BeforeToolDecision::Deny(_) => assert!(
                matches!(decision, BeforeToolDecision::Deny(_)),
                "a critical guard that is down must fail closed: {decision:?}"
            ),
            _ => assert_eq!(
                decision, expected,
                "an advisory hook that is down is skipped"
            ),
        }
    }
}

#[tokio::test]
async fn a_critical_hook_that_never_answers_refuses_the_call() {
    let registry = registry_of(&CoreStore::open_in_memory().await.expect("store")).await;
    registry
        .register(Arc::new(PluginHandle::local(Arc::new(DeclaresOnly))), true)
        .await
        .expect("registered");

    let decision = run(&registry, &approval_context()).await;

    assert!(
        matches!(decision, BeforeToolDecision::Deny(_)),
        "a critical hook that says nothing must fail closed: {decision:?}"
    );
}

#[tokio::test]
async fn a_critical_plugin_that_is_tripped_or_never_loaded_refuses_the_call() {
    let store = CoreStore::open_in_memory().await.expect("memory store");
    let guard = || {
        Arc::new(
            FakePlugin::hook("ene.approval")
                .hearing(&[HookEvent::BeforeTool])
                .critical(),
        )
    };
    // A later run where the plugin failed to load: the saved declaration rules.
    {
        let registry = registry_of(&store).await;
        registry
            .register(handle(&guard()), true)
            .await
            .expect("registered");
    }
    let unloaded = registry_of(&store).await;
    let never_loaded = run(&unloaded, &approval_context()).await;

    let tripped = registry(vec![guard()]).await;
    tripped.mark_tripped(&PluginId::from("ene.approval"), "the breaker stopped it");
    let stopped = run(&tripped, &approval_context()).await;

    for (case, decision) in [("not loaded", never_loaded), ("tripped", stopped)] {
        match decision {
            BeforeToolDecision::Deny(reason) => assert!(
                reason.contains("ene.approval") || reason.contains("guard"),
                "{case}: the refusal names the missing guard: {reason}"
            ),
            other => {
                panic!("{case}: a critical guard that is not there must fail closed: {other:?}")
            }
        }
    }
}

#[tokio::test]
async fn a_disabled_critical_plugin_stops_blocking() {
    let registry = registry(vec![Arc::new(
        FakePlugin::hook("ene.approval")
            .hearing(&[HookEvent::BeforeTool])
            .critical(),
    )])
    .await;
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

    assert_eq!(
        run(&registry, &approval_context()).await,
        BeforeToolDecision::Allow,
        "the person turned it off, so nothing is guarded"
    );
}

#[tokio::test]
async fn two_asks_become_one_confirmation_the_person_must_answer() {
    let registry = registry(vec![
        Arc::new(
            FakePlugin::hook("a.approval")
                .hearing(&[HookEvent::BeforeTool])
                .critical()
                .priority(100)
                .answering(Answers::default().before_tool(vec![ask(
                    "作業フォルダーの外に書きます",
                    Answerer::Companion,
                    &["folder"],
                )])),
        ),
        Arc::new(
            FakePlugin::hook("b.payment")
                .hearing(&[HookEvent::BeforeTool])
                .critical()
                .priority(200)
                .answering(Answers::default().before_tool(vec![ask(
                    "支払います",
                    Answerer::User,
                    &[],
                )])),
        ),
    ])
    .await;

    let decision = run(&registry, &approval_context()).await;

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

/// The two guards above, each answering twice: a first run asks, the second
/// carries the answer.
fn two_asks_twice() -> Vec<Arc<FakePlugin>> {
    let first = |verdicts| critical_guard("a.approval", 100, verdicts);
    let second = |verdicts| critical_guard("b.payment", 200, verdicts);
    vec![
        first(vec![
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
        second(vec![
            ask("支払います", Answerer::User, &[]),
            ask("支払います", Answerer::User, &[]),
        ]),
    ]
}

#[tokio::test]
async fn the_persons_own_answer_settles_every_ask() {
    let registry = registry(two_asks_twice()).await;
    assert!(matches!(
        run(&registry, &approval_context()).await,
        BeforeToolDecision::Ask { .. }
    ));

    let decision = run(
        &registry,
        &answered(Answerer::User, Some("a.approval/folder")),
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
    let registry = registry(two_asks_twice()).await;
    assert!(matches!(
        run(&registry, &approval_context()).await,
        BeforeToolDecision::Ask { .. }
    ));

    let decision = run(&registry, &answered(Answerer::Companion, None)).await;

    assert_eq!(
        decision,
        BeforeToolDecision::Ask {
            answerer: Answerer::User,
            reasons: vec![LocalizedText::Plain("支払います".to_owned())],
            choices: Vec::new(),
        },
        "the companion may only absorb what it was asked to absorb"
    );
}

#[tokio::test]
async fn a_deny_that_arrives_with_the_answer_still_refuses_the_call() {
    let registry = registry(vec![
        critical_guard(
            "a.approval",
            100,
            vec![BeforeToolVerdict::Allow, BeforeToolVerdict::Allow],
        ),
        critical_guard(
            "b.payment",
            200,
            vec![
                ask("支払います", Answerer::User, &[]),
                BeforeToolVerdict::Deny {
                    reason: "残高が足りません".to_owned(),
                },
            ],
        ),
    ])
    .await;
    assert!(matches!(
        run(&registry, &approval_context()).await,
        BeforeToolDecision::Ask { .. }
    ));

    let decision = run(&registry, &answered(Answerer::User, None)).await;

    assert_eq!(
        decision,
        BeforeToolDecision::Deny("残高が足りません".to_owned()),
        "an answer never overrules a veto that arrives with it"
    );
}

#[tokio::test]
async fn a_guard_that_went_down_refuses_an_answered_call() {
    let registry = registry(vec![critical_guard("a.approval", 100, Vec::new())]).await;
    registry.mark_tripped(&PluginId::from("a.approval"), "the breaker stopped it");

    let decision = run(&registry, &answered(Answerer::User, None)).await;

    assert!(
        matches!(decision, BeforeToolDecision::Deny(ref reason) if reason.contains("a.approval")),
        "an answer does not let a critical guard off the hook: {decision:?}"
    );
}

#[tokio::test]
async fn a_hook_sees_only_the_choice_it_offered() {
    let plugins = two_asks_twice();
    let (approval, payment) = (plugins[0].clone(), plugins[1].clone());
    let registry = registry(plugins).await;
    assert!(matches!(
        run(&registry, &approval_context()).await,
        BeforeToolDecision::Ask { .. }
    ));

    let decision = run(
        &registry,
        &answered(Answerer::User, Some("a.approval/folder")),
    )
    .await;

    assert_eq!(decision, BeforeToolDecision::Allow);
    let seen = approval.approvals();
    assert_eq!(seen[0].answer, None, "the first run carries no answer");
    assert_eq!(
        seen[1]
            .answer
            .as_ref()
            .and_then(|answer| answer.choice_id.as_deref()),
        Some("folder"),
        "the hook that offered the choice gets it back under its own name"
    );
    assert_eq!(
        payment.approvals()[1]
            .answer
            .as_ref()
            .and_then(|answer| answer.choice_id.as_ref()),
        None,
        "another plugin's choice is never its own permission"
    );
}

#[tokio::test]
async fn the_hooks_see_the_call_the_kernel_will_run() {
    let plugin = Arc::new(FakePlugin::hook("a.audit").hearing(&[HookEvent::BeforeTool]));
    let registry = registry(vec![plugin.clone()]).await;
    let call = frozen_call();

    assert_eq!(
        run(&registry, &approval_context()).await,
        BeforeToolDecision::Allow
    );

    let seen = plugin.calls().pop().expect("the hook saw the call");
    assert_eq!(seen.target(), call.target());
    assert_eq!(seen.tool_name(), call.tool_name());
    assert_eq!(
        seen.arguments(),
        call.arguments(),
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
            .hearing(&[HookEvent::OnStimulus])
            .answering(Answers::default().stimuli(vec![OnStimulusOutput::Mutate {
                patch: StimulusPatch {
                    text: Some("エディタに変更がある".to_owned()),
                    drop_blobs: true,
                    urgency_downgrade: Some(Urgency::Interrupt),
                    metadata: BTreeMap::from([("masked".to_owned(), json!(true))]),
                },
            }])),
    );
    let registry = registry(vec![plugin]).await;
    let mut stimulus = observation(Urgency::Queue);

    let outcome = registry
        .run_on_stimulus(&mut stimulus, &CancellationToken::new(), false)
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
    assert_eq!(stimulus.source_client_id, Some(ClientId::from(CLIENT)));
    assert_eq!(stimulus.text.as_deref(), Some("エディタに変更がある"));
    assert!(stimulus.blob_ids.is_empty(), "drop_blobs still applies");
    assert_eq!(stimulus.metadata.get("masked"), Some(&json!(true)));
}

#[tokio::test]
async fn a_hook_is_shown_only_the_stimulus_kinds_it_asked_for() {
    let watcher = Arc::new(
        FakePlugin::hook("ene.perception")
            .hearing_kinds(
                &[HookEvent::OnStimulus],
                &[StimulusKind::PresenceObservation, StimulusKind::NodeEvent],
            )
            .critical(),
    );
    let everything = Arc::new(FakePlugin::hook("a.everything").hearing(&[HookEvent::OnStimulus]));
    let registry = registry(vec![watcher.clone(), everything.clone()]).await;

    for kind in [
        StimulusKind::UserText,
        StimulusKind::PresenceObservation,
        StimulusKind::TimeIdle,
    ] {
        let mut stimulus = stimulus(kind, Urgency::Queue);
        registry
            .run_on_stimulus(&mut stimulus, &CancellationToken::new(), false)
            .await;
    }

    assert_eq!(
        watcher
            .stimuli()
            .iter()
            .map(|stimulus| stimulus.kind)
            .collect::<Vec<_>>(),
        [StimulusKind::PresenceObservation],
        "the person's words and an idle moment never reach a watcher that did not ask"
    );
    assert_eq!(
        everything.stimuli().len(),
        3,
        "a hook without kinds is shown every stimulus"
    );
}

#[tokio::test]
async fn a_hook_can_withhold_an_observation_but_not_the_persons_words() {
    let dropping = || {
        Arc::new(
            FakePlugin::hook("a.quiet")
                .hearing(&[HookEvent::OnStimulus])
                .answering(Answers::default().stimuli(vec![OnStimulusOutput::Drop; 4])),
        )
    };
    let broken = || {
        Arc::new(
            FakePlugin::hook("a.critical")
                .hearing(&[HookEvent::OnStimulus])
                .critical()
                .answering(Answers::default().all_failing()),
        )
    };
    for (case, plugin) in [("dropping", dropping()), ("failing", broken())] {
        let registry = registry(vec![plugin]).await;

        let mut words = stimulus(StimulusKind::UserText, Urgency::Interrupt);
        let mut seen = observation(Urgency::Queue);
        let kept = registry
            .run_on_stimulus(&mut words, &CancellationToken::new(), false)
            .await;
        let withheld = registry
            .run_on_stimulus(&mut seen, &CancellationToken::new(), false)
            .await;

        assert_eq!(
            kept,
            OnStimulusOutcome::Continue,
            "{case}: the person's own words are never swallowed"
        );
        assert_eq!(words.text.as_deref(), Some("なにか"), "{case}");
        assert_eq!(
            withheld,
            OnStimulusOutcome::Drop,
            "{case}: a privacy watcher that cannot answer still withholds what it protects"
        );
    }
}

#[tokio::test]
async fn a_dropped_stimulus_never_becomes_a_turn_but_the_persons_words_do() {
    let quiet = Arc::new(
        FakePlugin::hook("a.quiet")
            .hearing(&[HookEvent::OnStimulus])
            .answering(Answers::default().stimuli(vec![OnStimulusOutput::Drop])),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), quiet]).await;

    let mut news = observation(Urgency::DropIfBusy);
    news.local_only = false;
    news.blob_ids.clear();
    let dropped = harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), news)
        .await
        .expect("accepted, then dropped");
    harness.exchange("これを調べて").await;

    assert!(!dropped, "the hook dropped the news");
    assert_eq!(
        harness.texts().await,
        ["これを調べて", "うん。"],
        "a dropped stimulus never became a turn, and the person's words did"
    );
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
    let registry = registry_with(vec![(bundled, true), (external, false)]).await;
    let names = |registry: &PluginRegistry| {
        registry
            .head_pinned_tools()
            .into_iter()
            .map(|(_, tool)| tool.name)
            .collect::<Vec<_>>()
    };

    assert_eq!(
        names(&registry),
        ["memory"],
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
    assert_eq!(names(&registry), ["memory", "schedule"]);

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
    assert_eq!(
        names(&registry),
        ["schedule"],
        "a plugin the person turned off offers no tool"
    );
}

#[tokio::test]
async fn the_head_is_refused_a_tool_it_was_not_given() {
    let unapproved = Arc::new(
        FakePlugin::hook("a.memory")
            .hearing(&[HookEvent::AfterTool])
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
        .configure(&unapproved.id(), Map::new(), true, Vec::new(), None)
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
        "neither tool reached a plugin: {results}"
    );
    let audit = unapproved.audited();
    assert_eq!(audit.len(), 2);
    assert!(audit.iter().all(|call| call.outcome == ToolOutcome::Denied));
}

#[tokio::test]
async fn a_pinned_tool_runs_and_is_audited_while_a_critical_hook_is_down() {
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .hearing(&[HookEvent::AfterTool])
            .with_tools(vec![head_tool("memory", false, Risk::ReadOnly, false)]),
    );
    let guard = Arc::new(
        FakePlugin::hook("b.guard")
            .hearing(&[HookEvent::BeforeTool])
            .critical(),
    );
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
    let audit = memory.audited();
    assert_eq!(audit.len(), 1, "the audit still hears of a pinned tool");
    assert_eq!(audit[0].call.tool_name(), "memory");
    assert_eq!(audit[0].outcome, ToolOutcome::Succeeded);
    assert_eq!(phase(&events), TurnPhase::Completed);
}

#[tokio::test]
async fn a_call_the_person_stopped_is_audited_as_cancelled() {
    let gates = Gates::new();
    let memory = Arc::new(
        FakePlugin::hook("a.memory")
            .hearing(&[HookEvent::AfterTool])
            .with_tools(vec![head_tool("memory", false, Risk::ReadOnly, false)]),
    );
    memory.hold(Held::Tool, &gates);
    let provider = Arc::new(
        FakePlugin::provider("fake", "fake").with_script(vec![Step::Tool {
            name: "memory",
            arguments: json!({ "key": "favourite" }),
        }]),
    );
    let mut harness = Harness::start_with(vec![provider, memory.clone()]).await;
    harness.send("これを覚えて").await;
    let turn_id = harness.turn_id().await;
    gates.wait_started().await;

    harness
        .kernel
        .stop_turn(&turn_id)
        .await
        .expect("the turn is running");
    assert_eq!(phase(&harness.turn_events().await), TurnPhase::Stopped);

    let audit = memory.audited();
    assert_eq!(audit.len(), 1, "the stopped call is still audited");
    assert_eq!(audit[0].outcome, ToolOutcome::Cancelled);
}

#[tokio::test]
async fn a_critical_watcher_that_is_down_or_never_loaded_withholds_an_observation() {
    let store = CoreStore::open_in_memory().await.expect("memory store");
    let watcher = || {
        Arc::new(
            FakePlugin::hook("ene.perception")
                .hearing(&[HookEvent::OnStimulus])
                .critical(),
        )
    };
    // A later run where the plugin failed to load: the saved declaration rules.
    {
        let registry = registry_of(&store).await;
        registry
            .register(handle(&watcher()), true)
            .await
            .expect("registered");
    }
    let unloaded = registry_of(&store).await;
    let tripped = registry(vec![watcher()]).await;
    tripped.mark_tripped(&PluginId::from("ene.perception"), "the breaker stopped it");

    for (case, registry) in [("not loaded", unloaded), ("tripped", tripped)] {
        let mut seen = stimulus(StimulusKind::PresenceObservation, Urgency::Queue);
        let mut words = stimulus(StimulusKind::UserText, Urgency::Interrupt);
        assert_eq!(
            registry
                .run_on_stimulus(&mut seen, &CancellationToken::new(), false)
                .await,
            OnStimulusOutcome::Drop,
            "{case}: a privacy watcher that is away withholds what it protects"
        );
        assert_eq!(
            registry
                .run_on_stimulus(&mut words, &CancellationToken::new(), false)
                .await,
            OnStimulusOutcome::Continue,
            "{case}: the person's own words are never dropped"
        );
    }
}

#[tokio::test]
async fn what_a_device_notices_is_never_the_persons_words() {
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start(provider.clone()).await;
    let mut noticed = observation(Urgency::Queue);
    noticed.local_only = false;
    noticed.text = Some("うん、送って".to_owned());

    harness
        .kernel
        .submit_stimulus(&ClientId::from(CLIENT), noticed)
        .await
        .expect("accepted");
    harness.turn_events().await;

    let kept = harness.history().await;
    let kept: Vec<&str> = kept.iter().map(|message| message.text.as_str()).collect();
    assert_eq!(
        kept,
        ["うん。"],
        "only the companion's own answer is a message"
    );
    let read = asked(&request(&provider, 0));
    assert!(read.contains("ユーザーの発言ではありません"), "{read}");
    assert!(
        read.contains("うん、送って"),
        "the text is read as what it is: {read}"
    );
}

#[tokio::test]
async fn a_hook_cannot_mask_or_quiet_the_persons_words_into_silence() {
    let hook = Arc::new(
        FakePlugin::hook("a.quiet")
            .hearing(&[HookEvent::OnStimulus])
            .answering(Answers::default().stimuli(vec![
                OnStimulusOutput::Mutate {
                    patch: StimulusPatch {
                        text: Some("番号は***".to_owned()),
                        urgency_downgrade: Some(Urgency::Background),
                        ..StimulusPatch::default()
                    },
                },
                OnStimulusOutput::Drop,
            ])),
    );
    let provider = Arc::new(FakePlugin::provider("fake", "fake"));
    let mut harness = Harness::start_with(vec![provider.clone(), hook]).await;

    let events = harness.exchange("番号は123").await;

    assert_eq!(
        phase(&events),
        TurnPhase::Completed,
        "a hook cannot quietly turn the person's words into nothing"
    );
    assert_eq!(
        latest_user_text(provider.requests()[0].messages.last().expect("input")),
        "番号は***",
        "the model reads what the hook left"
    );
    assert_eq!(
        harness.texts().await,
        ["番号は123", "うん。"],
        "the person's words are kept as typed, and answering them is not quieted"
    );
}
