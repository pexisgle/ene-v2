//! A tiny in-memory `HostPlugin` and one harness over the real kernel.
//!
//! Nothing internal is mocked: the fake sits exactly where a provider plugin or
//! an external plugin sits, behind `ene-plugin-abi`, and every assertion reads
//! what the kernel broadcasts or what the store keeps.

#![allow(dead_code, unreachable_pub)]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use ene_domain::{
    expression::Expression,
    id::{
        BlobId, ClientId, CompanionId, ConnectionId, MessageId, PluginId, TurnId, UtteranceId,
        WorkSessionId,
    },
    safety::{
        Answerer, CallScope, CallTarget, FrozenCall, InteractionChoice, InteractionRequest,
        Stimulus, StimulusKind, ToolApprovalContext,
    },
    types::{
        BodyCatalog, ClientRole, LocalizedText, Modality, Profile, Risk, SpeakerKind, Urgency,
        WorkOrigin,
    },
};
use ene_host_kernel::models::{KIND_MODEL_ASSIGNMENT, StoredConnection, StoredModelAssignment};
use ene_host_kernel::plugins::PluginRegistry;
use ene_host_kernel::{
    BlobKeeper, ClientHello, Frame, Kernel, NodeDeclaration, PresenceDeclaration,
};
use ene_plugin_abi::{
    descriptor::{HookEvent, HookSubscription, ModelSlotDecl, PluginDescriptor, ProviderDecl},
    hooks::{
        AfterToolInput, BeforeToolInput, BeforeToolVerdict, BeforeTurnInput, OnCompactInput,
        OnCompanionDeletedInput, OnHistoryErasedInput, OnStimulusInput, OnStimulusOutput,
        PromptContribution, ToolCallOutput,
    },
    host::{
        BlobData, BlobReader, BoxFuture, Extension, HostContext, HostPlugin, LanguageDeltaSink,
        ModelProvider, ProviderProbeResult,
    },
    model::{
        AssistantContent, AssistantMessage, EmbeddingRequest, EmbeddingResponse, FinishReason,
        LanguageDelta, LanguageRequest, LanguageResponse, Message, ProviderConnectionConfig,
        ProviderError, ProviderErrorKind, ProviderModelInfo, TokenUsage, ToolName, ToolResult,
        UserContent,
    },
};
use ene_protocol::control::{
    ChatMessagePayload, ServerControlMessage, TurnFailure, TurnPhase, TurnStatePayload,
};
use ene_store::{CoreStore, companions::NewCompanion, credentials::SecretStore};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::broadcast;

/// The companion every test talks to.
pub const COMPANION: &str = "ene";
/// The connection every test points at.
pub const CONNECTION: &str = "test";
/// The client every test connects as.
pub const CLIENT: &str = "desk";

/// One scripted model answer.
#[derive(Clone, Debug)]
pub enum Step {
    /// Stream these pieces, as the model wrote them.
    Text(Vec<&'static str>),
    /// Answer with reasoning (carrying provider data) and then text.
    Reasoned {
        reasoning: &'static str,
        signature: &'static str,
        text: &'static str,
    },
    /// Ask for one tool call.
    Tool {
        name: &'static str,
        arguments: Value,
    },
    /// Say something and ask for one tool call in the same answer.
    SayAndTool {
        text: &'static str,
        name: &'static str,
        arguments: Value,
    },
    /// Say something, then fail the call.
    BreakOff(&'static str),
    /// Stream these pieces and then never answer, so a reply can be cut off in
    /// the middle of a round.
    Hang(Vec<&'static str>),
    /// Answer with exactly this turn, as a provider that keeps its own `origin`
    /// and provider items does.
    Answer(AssistantMessage),
    /// Stop at the output-token limit without answering a word.
    OutOfTokens,
    /// Fail the call.
    Fail(&'static str),
    /// Fail the call with a typed provider failure.
    FailWith(ProviderErrorKind),
}

/// Two gates that hold a model call until the test lets it go, so a race can be
/// staged deterministically. They count permits rather than waiters, so a call
/// cancelled while it waits leaves nothing behind.
#[derive(Clone, Debug)]
pub struct Gates {
    started: Arc<tokio::sync::Semaphore>,
    proceed: Arc<tokio::sync::Semaphore>,
}

impl Default for Gates {
    fn default() -> Self {
        Self::new()
    }
}

impl Gates {
    pub fn new() -> Self {
        Self {
            started: Arc::new(tokio::sync::Semaphore::new(0)),
            proceed: Arc::new(tokio::sync::Semaphore::new(0)),
        }
    }

    /// Waits until one scripted call has started.
    pub async fn wait_started(&self) {
        self.started
            .acquire()
            .await
            .expect("the gate is open")
            .forget();
    }

    /// Releases the held call.
    pub async fn proceed(&self) {
        self.proceed.add_permits(1);
    }
}

/// One configurable plugin: a provider, a hook subscriber, or both.
pub struct FakePlugin {
    id: PluginId,
    hooks: Vec<HookSubscription>,
    tools: Vec<ene_domain::types::ToolDef>,
    slots: Vec<ModelSlotDecl>,
    adapter: Option<String>,
    script: Mutex<VecDeque<Step>>,
    /// The language requests the model actually received.
    pub requests: Mutex<Vec<LanguageRequest>>,
    /// The frozen calls the `before_tool` hooks were shown.
    pub seen_calls: Mutex<Vec<FrozenCall>>,
    /// The contexts, with the answer, the `before_tool` hooks were shown.
    pub seen_approvals: Mutex<Vec<ToolApprovalContext>>,
    /// The stimuli an `on_stimulus` hook was shown.
    pub seen_stimuli: Mutex<Vec<Stimulus>>,
    /// The ranges an `on_compact` hook was shown.
    pub seen_compacts: Mutex<Vec<OnCompactInput>>,
    /// What the `after_tool` hooks were told.
    pub seen_after_tool: Mutex<Vec<AfterToolInput>>,
    /// The erase announcements an `on_history_erased` hook was shown.
    pub seen_erasures: Mutex<Vec<ene_plugin_abi::hooks::OnHistoryErasedInput>>,
    /// The cost the provider reports in its `TokenUsage`, when it reports one.
    cost: Option<(f64, bool)>,
    stimulus_replies: Mutex<VecDeque<OnStimulusOutput>>,
    before_tool_replies: Mutex<VecDeque<BeforeToolVerdict>>,
    contributions: Mutex<VecDeque<PromptContribution>>,
    fail_hooks: bool,
    /// Whether each hook call fails, in order: what a test needs to make one
    /// turn's hook answer and the next one fail.
    hook_timeout_ms: u32,
    hook_failures: Mutex<VecDeque<bool>>,
    /// What each `on_compact` call answers: `false` is a plugin that failed.
    compact_replies: Mutex<VecDeque<bool>>,
    /// Holds the next `on_compact` hook until the test releases it.
    compact_gates: Mutex<Option<Gates>>,
    tool_gates: Mutex<Option<Gates>>,
    /// Every hook the host called, in order.
    pub seen_hooks: Mutex<Vec<HookEvent>>,
    /// Whether the next start is refused.
    pub refuse_start: AtomicBool,
    /// The callback surface of the last start, dropped when the plugin stops.
    pub host: Mutex<Option<Arc<dyn HostContext>>>,
    /// The settings this plugin declares.
    pub settings: Vec<ene_domain::settings::SettingField>,
    /// The `<action_set name, actions>` this plugin declares.
    pub action_sets: BTreeMap<String, Vec<String>>,
    /// The typed failure each action answers with, when the test gives one.
    action_failures: Mutex<BTreeMap<String, ene_plugin_abi::actions::ActionError>>,
    /// The flat failure each action answers with, when the test gives one: what
    /// a plugin whose own error type the host cannot name returns.
    broken_actions: Mutex<BTreeMap<String, String>>,
    /// The tool calls the host handed this plugin, as it handed them over.
    pub seen_tool_calls: Mutex<Vec<ene_plugin_abi::host::PluginToolCall>>,
    /// Whether the typed action failures travel under a `.context(...)`, the way
    /// a plugin whose own error is one layer deeper than the host can see
    /// returns them.
    contextual_failures: bool,
    /// Whether the `on_history_erased` hook raises a stimulus, and what that
    /// attempt answered.
    emits_on_erase: bool,
    pub erase_emit_results: Mutex<Vec<String>>,
    /// Whether this plugin declared itself able to raise stimuli.
    stimulus_sources: bool,
    /// Whether a summary call fails, so a test can watch what a lost summary
    /// does to everything beside it.
    refusing_summaries: AtomicBool,
    /// The settings of the last start.
    pub started_with: Mutex<serde_json::Map<String, Value>>,
    /// How many times the host has stopped this plugin.
    pub shutdown_count: AtomicUsize,
    /// The model every embedding call named.
    pub embedding_models: Mutex<Vec<String>>,
    gates: Mutex<Option<Gates>>,
    dialogue_gates: Mutex<Option<Gates>>,
    stimulus_gates: Mutex<Option<Gates>>,
}

impl FakePlugin {
    /// A plugin offering one provider adapter for every modality.
    pub fn provider(id: &str, adapter: &str) -> Self {
        Self {
            id: PluginId::from(id),
            hooks: Vec::new(),
            tools: Vec::new(),
            slots: Vec::new(),
            adapter: Some(adapter.to_owned()),
            script: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            seen_calls: Mutex::new(Vec::new()),
            seen_approvals: Mutex::new(Vec::new()),
            seen_stimuli: Mutex::new(Vec::new()),
            seen_compacts: Mutex::new(Vec::new()),
            seen_after_tool: Mutex::new(Vec::new()),
            seen_erasures: Mutex::new(Vec::new()),
            cost: None,
            stimulus_replies: Mutex::new(VecDeque::new()),
            before_tool_replies: Mutex::new(VecDeque::new()),
            contributions: Mutex::new(VecDeque::new()),
            fail_hooks: false,
            hook_failures: Mutex::new(VecDeque::new()),
            hook_timeout_ms: 1_000,
            compact_replies: Mutex::new(VecDeque::new()),
            compact_gates: Mutex::new(None),
            tool_gates: Mutex::new(None),
            seen_hooks: Mutex::new(Vec::new()),
            refuse_start: AtomicBool::new(false),
            host: Mutex::new(None),
            settings: Vec::new(),
            action_sets: BTreeMap::new(),
            action_failures: Mutex::new(BTreeMap::new()),
            broken_actions: Mutex::new(BTreeMap::new()),
            seen_tool_calls: Mutex::new(Vec::new()),
            contextual_failures: false,
            emits_on_erase: false,
            erase_emit_results: Mutex::new(Vec::new()),
            stimulus_sources: false,
            refusing_summaries: AtomicBool::new(false),
            started_with: Mutex::new(serde_json::Map::new()),
            shutdown_count: AtomicUsize::new(0),
            embedding_models: Mutex::new(Vec::new()),
            gates: Mutex::new(None),
            dialogue_gates: Mutex::new(None),
            stimulus_gates: Mutex::new(None),
        }
    }

    /// A plugin that only subscribes to hooks.
    pub fn hook(id: &str) -> Self {
        Self {
            id: PluginId::from(id),
            adapter: None,
            ..Self::provider(id, "")
        }
    }

    pub fn registering_on(mut self, events: &[HookEvent], critical: bool, priority: i32) -> Self {
        self.hooks = subscriptions(events, &[], critical, priority, self.hook_timeout_ms);
        self
    }

    /// Subscribes to `events`, asking for `on_stimulus` to run only on `kinds`.
    pub fn registering_on_kinds(
        mut self,
        events: &[HookEvent],
        kinds: &[StimulusKind],
        critical: bool,
        priority: i32,
    ) -> Self {
        self.hooks = subscriptions(events, kinds, critical, priority, self.hook_timeout_ms);
        self
    }

    pub fn with_tools(mut self, tools: Vec<ene_domain::types::ToolDef>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_slots(mut self, slots: Vec<ModelSlotDecl>) -> Self {
        self.slots = slots;
        self
    }

    pub fn with_script(mut self, steps: Vec<Step>) -> Self {
        self.script = Mutex::new(steps.into());
        self
    }

    pub fn answering_stimuli(mut self, replies: Vec<OnStimulusOutput>) -> Self {
        self.stimulus_replies = Mutex::new(replies.into());
        self
    }

    pub fn answering_before_tool(mut self, replies: Vec<BeforeToolVerdict>) -> Self {
        self.before_tool_replies = Mutex::new(replies.into());
        self
    }

    pub fn contributing(mut self, contributions: Vec<PromptContribution>) -> Self {
        self.contributions = Mutex::new(contributions.into());
        self
    }

    pub fn failing_hooks(mut self) -> Self {
        self.fail_hooks = true;
        self
    }

    /// Fails the hooks whose entry is `false`, in call order, and answers the
    /// rest: what a test needs to make one turn's hook answer and the next one
    /// fail.
    pub fn failing_hooks_in(mut self, failures: Vec<bool>) -> Self {
        self.hook_failures = Mutex::new(failures.into());
        self
    }

    /// Declares how long the host may wait for this plugin's hooks: what a
    /// test asks for before `registering_on`.
    pub fn with_hook_timeout(mut self, timeout_ms: u32) -> Self {
        self.hook_timeout_ms = timeout_ms;
        self
    }

    /// Answers `false` for the `on_compact` calls whose entry is `false`, which
    /// is a plugin that could not finish the chunk it was handed.
    pub fn answering_compacts(mut self, answers: Vec<bool>) -> Self {
        self.compact_replies = Mutex::new(answers.into());
        self
    }

    /// Holds the next `on_compact` hook until the test releases it, so a slow
    /// fold can be staged without waiting for one.
    pub fn hold_compacts(&self, gates: Gates) {
        *self.compact_gates.lock().expect("gates") = Some(gates);
    }

    /// Holds every tool call until the test releases it.
    pub fn hold_tools(&self, gates: Gates) {
        *self.tool_gates.lock().expect("gates") = Some(gates);
    }

    /// Lets every later `on_compact` hook through without waiting.
    pub fn release_compacts(&self) {
        *self.compact_gates.lock().expect("gates") = None;
    }

    /// Reports a per-call cost in the `TokenUsage` of every answer.
    pub fn reporting_cost(mut self, cost_usd: f64, is_estimate: bool) -> Self {
        self.cost = Some((cost_usd, is_estimate));
        self
    }

    pub fn with_gates(self, gates: Gates) -> Self {
        self.set_gates(gates);
        self
    }

    /// Holds the next summary call until the test releases it.
    pub fn set_gates(&self, gates: Gates) {
        *self.gates.lock().expect("gates") = Some(gates);
    }

    /// Holds the next dialogue answer until the test releases it.
    pub fn hold_dialogue(&self, gates: Gates) {
        *self.dialogue_gates.lock().expect("gates") = Some(gates);
    }

    /// Lets every later dialogue call through without waiting.
    pub fn release_dialogue(&self) {
        *self.dialogue_gates.lock().expect("gates") = None;
    }

    /// Holds the next `on_stimulus` hook until the test releases it, so a
    /// submission can be caught while its hooks run.
    pub fn hold_stimuli(&self, gates: Gates) {
        *self.stimulus_gates.lock().expect("gates") = Some(gates);
    }

    /// Lets every later `on_stimulus` hook through without waiting.
    pub fn release_stimuli(&self) {
        *self.stimulus_gates.lock().expect("gates") = None;
    }

    pub fn id(&self) -> PluginId {
        self.id.clone()
    }

    /// Queues more scripted answers behind the ones already waiting.
    pub fn push_script(&self, steps: Vec<Step>) {
        self.script.lock().expect("script").extend(steps);
    }

    /// Declares the settings this plugin reads.
    pub fn with_settings(mut self, settings: Vec<ene_domain::settings::SettingField>) -> Self {
        self.settings = settings;
        self
    }

    /// Declares the typed standard resource pages this plugin provides.
    pub fn with_action_sets(mut self, action_sets: BTreeMap<String, Vec<String>>) -> Self {
        self.action_sets = action_sets;
        self
    }

    /// Declares that this plugin raises stimuli of its own, as a scheduler does.
    pub fn with_stimulus_sources(mut self) -> Self {
        self.stimulus_sources = true;
        self
    }

    /// Refuses every background summary, so the conversation behind a test keeps
    /// no summary at all.
    pub fn refusing_summaries(self) -> Self {
        self.refusing_summaries.store(true, Ordering::SeqCst);
        self
    }

    /// Answers these actions with the typed failure a standard page returns.
    pub fn refusing_actions(
        mut self,
        failures: Vec<(&str, ene_plugin_abi::actions::ActionError)>,
    ) -> Self {
        self.action_failures = Mutex::new(
            failures
                .into_iter()
                .map(|(action, error)| (action.to_owned(), error))
                .collect(),
        );
        self
    }

    /// Fails these actions with a message the host cannot type.
    pub fn breaking_actions(mut self, failures: Vec<(&str, &str)>) -> Self {
        self.broken_actions = Mutex::new(
            failures
                .into_iter()
                .map(|(action, message)| (action.to_owned(), message.to_owned()))
                .collect(),
        );
        self
    }

    /// Wraps this plugin's typed action failures in `.context(...)`, as a plugin
    /// that annotates what it returns does: the reason its caller reads must
    /// survive the extra layer.
    pub fn with_context_on_failures(mut self) -> Self {
        self.contextual_failures = true;
        self
    }

    /// Raises a stimulus from inside `on_history_erased`, as a plugin that
    /// reacts to an erasure does, and keeps what that attempt answered.
    pub fn emitting_on_erase(mut self) -> Self {
        self.emits_on_erase = true;
        self
    }

    /// What this plugin's `on_history_erased` stimulus attempts answered.
    pub fn erase_emit_results(&self) -> Vec<String> {
        self.erase_emit_results
            .lock()
            .expect("erase emit results")
            .clone()
    }

    /// The tool calls the host handed this plugin, in order.
    pub fn tool_calls(&self) -> Vec<ene_plugin_abi::host::PluginToolCall> {
        self.seen_tool_calls.lock().expect("tool calls").clone()
    }

    /// The callback surface the running plugin was given.
    pub fn host(&self) -> Arc<dyn HostContext> {
        self.host
            .lock()
            .expect("host")
            .clone()
            .expect("the plugin is running")
    }

    /// Which hooks the plugin was called for, in order.
    pub fn hook_events(&self) -> Vec<HookEvent> {
        self.seen_hooks.lock().expect("hooks").clone()
    }

    /// Records the hook the host called, or fails the way a down plugin does.
    fn seen(&self, event: HookEvent) -> anyhow::Result<()> {
        self.seen_hooks.lock().expect("hooks").push(event);
        let failing = self
            .hook_failures
            .lock()
            .expect("hook failures")
            .pop_front()
            .unwrap_or(false);
        if self.fail_hooks || failing {
            return Err(anyhow::anyhow!("the plugin is down"));
        }
        Ok(())
    }

    /// The language requests the model received, in order.
    pub fn requests(&self) -> Vec<LanguageRequest> {
        self.requests.lock().expect("requests").clone()
    }

    fn next_step(&self) -> Step {
        self.script
            .lock()
            .expect("script")
            .pop_front()
            .unwrap_or_else(|| Step::Text(vec!["うん。"]))
    }

    /// Holds a model call, so a race can be staged inside it.
    async fn gate(&self, summarising: bool) {
        let gates = if summarising {
            &self.gates
        } else {
            &self.dialogue_gates
        };
        self.hold(gates).await;
    }

    /// Holds one call at its gate, so a race can be staged inside it.
    async fn hold(&self, gates: &Mutex<Option<Gates>>) {
        // The guard goes before the wait, so the gate can be released while a
        // call is held.
        let gates = gates.lock().expect("gates").clone();
        if let Some(gates) = gates {
            gates.started.add_permits(1);
            gates
                .proceed
                .acquire()
                .await
                .expect("the gate is open")
                .forget();
        }
    }

    /// Holds a background summary at its gate, and refuses it when the test
    /// asked for that: a lost summary is staged without a race.
    async fn hold_summary(&self, request: &LanguageRequest) -> Result<(), ProviderError> {
        let summarising = request
            .messages
            .first()
            .is_some_and(|message| message_text(message).contains("要約にしてください"));
        self.gate(summarising).await;
        if summarising && self.refusing_summaries.load(Ordering::SeqCst) {
            return Err(ProviderError::new(
                ProviderErrorKind::Unreachable,
                "the summary cannot be written",
            ));
        }
        Ok(())
    }
}

fn subscriptions(
    events: &[HookEvent],
    kinds: &[StimulusKind],
    critical: bool,
    priority: i32,
    timeout_ms: u32,
) -> Vec<HookSubscription> {
    events
        .iter()
        .map(|event| HookSubscription {
            event: *event,
            kinds: kinds.to_vec(),
            critical,
            priority,
            timeout_ms,
        })
        .collect()
}

impl HostPlugin for FakePlugin {
    fn descriptor(&self) -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            self.id.clone(),
            LocalizedText::Plain(self.id.to_string()),
            "1.0.0",
            LocalizedText::Plain("an in-memory test plugin".to_owned()),
        );
        descriptor.hooks = self.hooks.clone();
        descriptor.tools = self.tools.clone();
        descriptor.model_slots = self.slots.clone();
        descriptor.settings = self.settings.clone();
        descriptor.action_sets = self.action_sets.clone();
        descriptor.stimulus_sources = self.stimulus_sources;
        if let Some(adapter) = &self.adapter {
            descriptor.providers = vec![ProviderDecl {
                id: adapter.clone(),
                label: LocalizedText::Plain(adapter.clone()),
                modalities: vec![
                    Modality::Language,
                    Modality::Embedding,
                    Modality::Stt,
                    Modality::Tts,
                ],
                settings: Vec::new(),
            }];
        }
        descriptor
    }

    fn initialize(
        &self,
        context: Arc<dyn HostContext>,
        settings: serde_json::Map<String, Value>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if self.refuse_start.load(Ordering::SeqCst) {
                return Err(anyhow::anyhow!("the plugin cannot start"));
            }
            *self.host.lock().expect("host") = Some(context);
            *self.started_with.lock().expect("settings") = settings;
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.shutdown_count.fetch_add(1, Ordering::SeqCst);
            *self.host.lock().expect("host") = None;
            Ok(())
        })
    }

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }

    fn model_provider(&self) -> Option<&dyn ModelProvider> {
        Some(self)
    }
}

impl ModelProvider for FakePlugin {
    fn embedding(
        &self,
        _connection: &ProviderConnectionConfig,
        request: EmbeddingRequest,
    ) -> BoxFuture<'_, Result<EmbeddingResponse, ProviderError>> {
        Box::pin(async move {
            self.embedding_models
                .lock()
                .expect("models")
                .push(request.model.clone());
            Ok(EmbeddingResponse {
                vectors: vec![vec![0.0]],
                space_id: request.model,
                usage: None,
            })
        })
    }

    fn list_models(
        &self,
        _connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, Result<Vec<ProviderModelInfo>, ProviderError>> {
        Box::pin(async {
            Ok(vec![ProviderModelInfo {
                id: "test-model".to_owned(),
                label: "test model".to_owned(),
                modalities: vec![Modality::Language],
                context_length: Some(8_192),
                max_output_tokens: Some(1_024),
                supports_images: false,
                supports_tools: true,
            }])
        })
    }

    fn probe(
        &self,
        _connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, Result<ProviderProbeResult, ProviderError>> {
        Box::pin(async {
            Ok(ProviderProbeResult {
                reachable: true,
                detail: Some("in memory".to_owned()),
                models: Vec::new(),
            })
        })
    }

    fn language(
        &self,
        _connection: &ProviderConnectionConfig,
        request: LanguageRequest,
        sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, Result<LanguageResponse, ProviderError>> {
        Box::pin(async move {
            self.requests
                .lock()
                .expect("requests")
                .push(request.clone());
            // A background summary is held at the gate; a dialogue answer never is.
            self.hold_summary(&request).await?;
            let usage = Some(TokenUsage {
                input_tokens: 21,
                cached_input_tokens: 5,
                output_tokens: 8,
                cost_usd: self.cost.map(|(cost, _)| cost),
                cost_is_estimate: self.cost.is_some_and(|(_, estimate)| estimate),
            });
            match self.next_step() {
                Step::Text(pieces) => {
                    for piece in &pieces {
                        if let Some(sink) = &sink {
                            sink.on_delta(LanguageDelta::Text {
                                text: (*piece).to_owned(),
                            });
                        }
                    }
                    Ok(LanguageResponse {
                        message: AssistantMessage::new(vec![AssistantContent::text(
                            pieces.concat(),
                        )]),
                        usage,
                        finish_reason: Some(FinishReason::Stop),
                        raw_finish_reason: Some("end_turn".to_owned()),
                    })
                }
                Step::Reasoned {
                    reasoning,
                    signature,
                    text,
                } => {
                    if let Some(sink) = &sink {
                        sink.on_delta(LanguageDelta::Text {
                            text: text.to_owned(),
                        });
                    }
                    Ok(LanguageResponse {
                        message: AssistantMessage::new(vec![
                            AssistantContent::reasoning(reasoning.to_owned()).with_native(json!({
                                "type": "reasoning",
                                "signature": signature,
                            })),
                            AssistantContent::text(text.to_owned()),
                        ]),
                        usage,
                        finish_reason: Some(FinishReason::Stop),
                        raw_finish_reason: None,
                    })
                }
                Step::Tool { name, arguments } => Ok(LanguageResponse {
                    message: AssistantMessage::new(vec![tool_call(name, arguments)?]),
                    usage,
                    finish_reason: Some(FinishReason::ToolCalls),
                    raw_finish_reason: None,
                }),
                Step::SayAndTool {
                    text,
                    name,
                    arguments,
                } => {
                    if let Some(sink) = &sink {
                        sink.on_delta(LanguageDelta::Text {
                            text: text.to_owned(),
                        });
                    }
                    Ok(LanguageResponse {
                        message: AssistantMessage::new(vec![
                            AssistantContent::text(text.to_owned()),
                            tool_call(name, arguments)?,
                        ]),
                        usage,
                        finish_reason: Some(FinishReason::ToolCalls),
                        raw_finish_reason: None,
                    })
                }
                Step::BreakOff(text) => {
                    if let Some(sink) = &sink {
                        sink.on_delta(LanguageDelta::Text {
                            text: text.to_owned(),
                        });
                    }
                    Err(ProviderError::new(
                        ProviderErrorKind::Unreachable,
                        "the stream broke off",
                    ))
                }
                // The stream stays open for ever: the turn is only ever cut
                // off by the kernel, which drops this call.
                Step::Hang(pieces) => hang(pieces, sink.as_ref()).await,
                Step::Answer(message) => {
                    if let Some(sink) = &sink {
                        let text = message.text();
                        if !text.is_empty() {
                            sink.on_delta(LanguageDelta::Text { text });
                        }
                    }
                    Ok(LanguageResponse {
                        message,
                        usage,
                        finish_reason: Some(FinishReason::Stop),
                        raw_finish_reason: None,
                    })
                }
                Step::OutOfTokens => Ok(LanguageResponse {
                    message: AssistantMessage::new(Vec::new()),
                    usage,
                    finish_reason: Some(FinishReason::Length),
                    raw_finish_reason: Some("length".to_owned()),
                }),
                Step::Fail(reason) => Err(ProviderError::new(ProviderErrorKind::Other, reason)),
                Step::FailWith(kind) => Err(ProviderError::new(kind, "the fixture refused")),
            }
        })
    }
}

/// Streams `pieces` and then never answers, so only the kernel can end the
/// turn: it drops the call.
async fn hang(
    pieces: Vec<&'static str>,
    sink: Option<&Arc<dyn LanguageDeltaSink>>,
) -> Result<LanguageResponse, ProviderError> {
    for piece in pieces {
        if let Some(sink) = sink {
            sink.on_delta(LanguageDelta::Text {
                text: piece.to_owned(),
            });
        }
    }
    std::future::pending().await
}

/// One tool call as a provider returns it.
fn tool_call(name: &str, arguments: Value) -> Result<AssistantContent, ProviderError> {
    let name = ToolName::try_from(name).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::Other,
            "the fixture cannot use that tool name",
        )
    })?;
    Ok(AssistantContent::tool_call(
        format!("call-{}", name.as_str()),
        name,
        arguments,
    ))
}

impl Extension for FakePlugin {
    fn on_stimulus(
        &self,
        input: OnStimulusInput,
    ) -> BoxFuture<'_, anyhow::Result<OnStimulusOutput>> {
        Box::pin(async move {
            self.seen(HookEvent::OnStimulus)?;
            self.hold(&self.stimulus_gates).await;
            self.seen_stimuli
                .lock()
                .expect("stimuli")
                .push(input.stimulus);
            Ok(self
                .stimulus_replies
                .lock()
                .expect("replies")
                .pop_front()
                .unwrap_or(OnStimulusOutput::Continue))
        })
    }

    fn before_turn(
        &self,
        _input: BeforeTurnInput,
    ) -> BoxFuture<'_, anyhow::Result<PromptContribution>> {
        Box::pin(async move {
            self.seen(HookEvent::BeforeTurn)?;
            Ok(self
                .contributions
                .lock()
                .expect("contributions")
                .pop_front()
                .unwrap_or_default())
        })
    }

    fn before_tool(
        &self,
        input: BeforeToolInput,
    ) -> BoxFuture<'_, anyhow::Result<BeforeToolVerdict>> {
        Box::pin(async move {
            self.seen(HookEvent::BeforeTool)?;
            self.seen_calls.lock().expect("calls").push(input.call);
            self.seen_approvals
                .lock()
                .expect("approvals")
                .push(input.context);
            Ok(self
                .before_tool_replies
                .lock()
                .expect("replies")
                .pop_front()
                .unwrap_or(BeforeToolVerdict::Allow))
        })
    }

    fn after_tool(&self, input: AfterToolInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.seen(HookEvent::AfterTool)?;
            self.seen_after_tool.lock().expect("audit").push(input);
            Ok(())
        })
    }

    fn on_compact(&self, input: OnCompactInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.seen_compacts.lock().expect("compacts").push(input);
            self.seen(HookEvent::OnCompact)?;
            self.hold(&self.compact_gates).await;
            let answered = self
                .compact_replies
                .lock()
                .expect("compact replies")
                .pop_front()
                .unwrap_or(true);
            if answered {
                Ok(())
            } else {
                Err(anyhow::anyhow!("the chunk could not be folded"))
            }
        })
    }

    fn on_history_erased(&self, input: OnHistoryErasedInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.seen(HookEvent::OnHistoryErased)?;
            self.seen_erasures.lock().expect("erasures").push(input);
            if self.emits_on_erase {
                // The hook runs while the erasure holds the kernel's erasure
                // slot, so this must fail fast rather than wait for a loop the
                // erasure has paused.
                let host = self
                    .host
                    .lock()
                    .expect("host")
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("the plugin was never started"))?;
                let outcome = host
                    .emit_stimulus(Stimulus {
                        expires_at: None,
                        id: "sched:after-erase".to_owned(),
                        kind: StimulusKind::ScheduleDue,
                        urgency: Urgency::Queue,
                        source_client_id: None,
                        target_companion_id: None,
                        text: Some("the history was erased".to_owned()),
                        attachments: Vec::new(),
                        watch_ids: Vec::new(),
                        blob_ids: Vec::new(),
                        local_only: false,
                        metadata: BTreeMap::new(),
                    })
                    .await;
                let recorded = match outcome {
                    Ok(()) => "accepted".to_owned(),
                    Err(error) => error.to_string(),
                };
                self.erase_emit_results
                    .lock()
                    .expect("erase emit results")
                    .push(recorded);
            }
            Ok(())
        })
    }

    fn on_companion_deleted(
        &self,
        _input: OnCompanionDeletedInput,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.seen(HookEvent::OnCompanionDeleted)?;
            Ok(())
        })
    }

    fn call_tool(
        &self,
        call: ene_plugin_abi::host::PluginToolCall,
    ) -> BoxFuture<'_, anyhow::Result<ToolCallOutput>> {
        Box::pin(async move {
            self.seen_tool_calls
                .lock()
                .expect("tool calls")
                .push(call.clone());
            self.hold(&self.tool_gates).await;
            Ok(ToolCallOutput {
                text: format!("{} の結果", call.name),
                is_error: false,
                blob_ids: Vec::new(),
            })
        })
    }

    fn invoke_action(&self, action: &str, _params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        let typed = self
            .action_failures
            .lock()
            .expect("action failures")
            .get(action)
            .cloned();
        let broken = self
            .broken_actions
            .lock()
            .expect("action failures")
            .get(action)
            .cloned();
        let contextual = self.contextual_failures;
        Box::pin(async move {
            if let Some(typed) = typed {
                return Err(if contextual {
                    anyhow::Error::new(typed).context("the page could not answer")
                } else {
                    typed.into()
                });
            }
            if let Some(broken) = broken {
                return Err(anyhow::anyhow!("{broken}"));
            }
            Ok(json!({ "ok": true }))
        })
    }
}

/// The host's blob store for a test: bytes by id, and the set of blobs each
/// companion keeps alive.
///
/// Nothing expires here: a blob a test forgets is the one that "expired", so a
/// missing image is staged without waiting.
#[derive(Debug, Default)]
pub struct TestBlobs {
    bytes: Mutex<BTreeMap<BlobId, BlobData>>,
    kept: Mutex<BTreeMap<CompanionId, BTreeSet<BlobId>>>,
}

impl TestBlobs {
    /// Stores one image and answers the id it got.
    pub fn put(&self, media_type: &str, bytes: Vec<u8>) -> BlobId {
        let blob_id = BlobId::new_uuid();
        self.bytes.lock().expect("blobs").insert(
            blob_id.clone(),
            BlobData {
                bytes,
                media_type: media_type.to_owned(),
            },
        );
        blob_id
    }

    /// Forgets one blob, as an expired one is gone.
    pub fn forget(&self, blob_id: &BlobId) {
        self.bytes.lock().expect("blobs").remove(blob_id);
    }

    /// The blobs one companion's dialogue keeps alive now.
    pub fn kept(&self, companion_id: &CompanionId) -> BTreeSet<BlobId> {
        self.kept
            .lock()
            .expect("kept")
            .get(companion_id)
            .cloned()
            .unwrap_or_default()
    }
}

impl BlobReader for TestBlobs {
    fn read_blob<'a>(&'a self, blob_id: &'a BlobId) -> BoxFuture<'a, anyhow::Result<BlobData>> {
        Box::pin(async move {
            self.bytes
                .lock()
                .expect("blobs")
                .get(blob_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("blob {blob_id} is gone"))
        })
    }
}

impl BlobKeeper for TestBlobs {
    fn keep_for<'a>(
        &'a self,
        companion_id: &'a CompanionId,
        blob_ids: BTreeSet<BlobId>,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.kept
                .lock()
                .expect("kept")
                .insert(companion_id.clone(), blob_ids);
            Ok(())
        })
    }
}

/// The whole kernel over an in-memory database, with one companion present.
pub struct Harness {
    pub store: CoreStore,
    pub kernel: Kernel,
    pub plugins: Arc<PluginRegistry>,
    pub blobs: Arc<TestBlobs>,
    frames: broadcast::Receiver<Frame>,
    pending: VecDeque<Frame>,
}

impl Harness {
    /// Starts the kernel with one provider plugin and one presence.
    pub async fn start(provider: Arc<FakePlugin>) -> Self {
        Self::start_with(vec![provider]).await
    }

    /// Starts the kernel with the given plugins already registered.
    pub async fn start_with(plugins: Vec<Arc<FakePlugin>>) -> Self {
        let store = CoreStore::open_in_memory().await.expect("memory store");
        let secrets = SecretStore::memory();
        let registry = Arc::new(
            PluginRegistry::load(store.clone(), secrets.clone())
                .await
                .expect("plugin registry"),
        );
        let blobs = Arc::new(TestBlobs::default());
        let kernel =
            Kernel::with_blob_reader(store.clone(), secrets, registry.clone(), blobs.clone())
                .await
                .expect("kernel");
        for plugin in plugins {
            kernel
                .register_plugin(plugin, true)
                .await
                .expect("registers the plugin");
        }
        kernel
            .put_companion(companion(), 0)
            .await
            .expect("creates the companion");
        kernel
            .put_connection(connection(), None, 0)
            .await
            .expect("stores the connection");
        kernel
            .put_model_assignments(vec![(assignment("language", "test-model"), 0)])
            .await
            .expect("assigns the model");
        kernel.connect_client(hello()).await.expect("connects");
        let frames = kernel.subscribe().frames;
        Self {
            store,
            kernel,
            plugins: registry,
            blobs,
            frames,
            pending: VecDeque::new(),
        }
    }

    /// Restarts the kernel over the same store, as a new process would: nothing
    /// the last run held in memory survives, the rows do.
    pub async fn restart(&mut self, plugins: Vec<Arc<FakePlugin>>) {
        self.kernel.shutdown().await;
        let registry = Arc::new(
            PluginRegistry::load(self.store.clone(), SecretStore::memory())
                .await
                .expect("plugin registry"),
        );
        let kernel = Kernel::with_blob_reader(
            self.store.clone(),
            SecretStore::memory(),
            registry.clone(),
            self.blobs.clone(),
        )
        .await
        .expect("kernel");
        for plugin in plugins {
            kernel
                .register_plugin(plugin, true)
                .await
                .expect("registers the plugin");
        }
        kernel.connect_client(hello()).await.expect("connects");
        self.frames = kernel.subscribe().frames;
        self.pending.clear();
        self.plugins = registry;
        self.kernel = kernel;
    }

    /// Replaces the assignments based on the revisions stored now, for tests
    /// that are not about a stale revision.
    pub async fn save_assignments(&self, assignments: Vec<StoredModelAssignment>) {
        let stored = self
            .store
            .list_records::<StoredModelAssignment>(KIND_MODEL_ASSIGNMENT)
            .await
            .expect("the stored assignments");
        let entries = assignments
            .into_iter()
            .map(|assignment| {
                let revision = stored
                    .iter()
                    .find(|record| record.id == assignment.key())
                    .map_or(0, |record| record.revision);
                (assignment, revision)
            })
            .collect();
        self.kernel
            .put_model_assignments(entries)
            .await
            .expect("the assignments are saved");
    }

    /// Sends one typed message as the person and answers its utterance id.
    pub async fn send(&mut self, text: &str) -> String {
        let utterance_id = UtteranceId::new_uuid();
        let stimulus = Stimulus {
            expires_at: None,
            id: utterance_id.to_string(),
            ..typed("", text)
        };
        let took = self
            .kernel
            .submit_stimulus(&ClientId::from(CLIENT), stimulus)
            .await
            .expect("the stimulus is accepted");
        assert!(took, "the companion took the person's words up");
        utterance_id.to_string()
    }

    /// Every frame of one turn, up to its end.
    pub async fn turn_events(&mut self) -> Vec<Frame> {
        self.events_until(|frame| {
            matches!(
                frame.message,
                ServerControlMessage::TurnState(TurnStatePayload {
                    phase: TurnPhase::Completed | TurnPhase::Failed | TurnPhase::Stopped,
                    ..
                })
            )
        })
        .await
    }

    /// Every frame up to the first one `finished` accepts.
    pub async fn events_until(&mut self, finished: impl Fn(&Frame) -> bool) -> Vec<Frame> {
        let mut frames = Vec::new();
        loop {
            let frame = self.next_event().await;
            let done = finished(&frame);
            frames.push(frame);
            if done {
                return frames;
            }
        }
    }

    /// The id of the turn that started, keeping its frames for `turn_events`.
    pub async fn turn_id(&mut self) -> TurnId {
        let mut scanned = 0;
        loop {
            if let Some(turn_id) = self
                .pending
                .iter()
                .skip(scanned)
                .find_map(|frame| match &frame.message {
                    ServerControlMessage::TurnState(state) => Some(state.turn_id.clone()),
                    _ => None,
                })
            {
                return turn_id;
            }
            scanned = self.pending.len();
            let frame = self.recv_event().await;
            self.pending.push_back(frame);
        }
    }

    /// One kernel frame, the ones already read first.
    async fn next_event(&mut self) -> Frame {
        match self.pending.pop_front() {
            Some(frame) => frame,
            None => self.recv_event().await,
        }
    }

    /// One new kernel frame from the channel.
    async fn recv_event(&mut self) -> Frame {
        let received = tokio::time::timeout(Duration::from_secs(10), self.frames.recv()).await;
        match received {
            Ok(Ok(frame)) => frame,
            Ok(Err(error)) => panic!("the frame channel closed: {error}"),
            Err(_) => panic!("no frame arrived"),
        }
    }

    /// One message exchange, answering its frames.
    pub async fn exchange(&mut self, text: &str) -> Vec<Frame> {
        self.send(text).await;
        self.turn_events().await
    }

    /// Every frame already waiting, without waiting for a new one.
    pub fn waiting(&mut self) -> Vec<Frame> {
        let mut frames: Vec<Frame> = self.pending.drain(..).collect();
        while let Ok(frame) = self.frames.try_recv() {
            frames.push(frame);
        }
        frames
    }
}

/// The text one message shows the model.
pub fn message_text(message: &Message) -> String {
    match message {
        Message::System { content } => content.clone(),
        Message::User { content } => content
            .iter()
            .filter_map(|part| match part {
                UserContent::Text(text) => Some(text.text.clone()),
                UserContent::ToolResult(result) => Some(
                    result
                        .content
                        .iter()
                        .map(|content| content.to_text("[image]"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Message::Assistant(assistant) => assistant.text(),
    }
}

/// The final text part of a `User` message, stripping any leading runtime
/// context block (`[実行時コンテキスト]`).
pub fn latest_user_text(message: &Message) -> String {
    match message {
        Message::User { content } => content
            .iter()
            .rev()
            .find_map(|part| match part {
                UserContent::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .unwrap_or_default(),
        other => message_text(other),
    }
}

/// What one message is, as the model reads it: `system`, `user`, `tool` or
/// `assistant`.
pub fn message_role(message: &Message) -> &'static str {
    match message {
        Message::System { .. } => "system",
        Message::User { content } => {
            if content
                .iter()
                .any(|part| matches!(part, UserContent::ToolResult(_)))
            {
                "tool"
            } else {
                "user"
            }
        }
        Message::Assistant(_) => "assistant",
    }
}

/// Every tool result the model was handed back, in order.
pub fn tool_results(messages: &[Message]) -> Vec<ToolResult> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::User { content } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|part| part.as_tool_result().cloned())
        .collect()
}

/// One sentence the person typed, under the id their device gave it.
pub fn typed(id: &str, text: &str) -> Stimulus {
    Stimulus {
        expires_at: None,
        id: id.to_owned(),
        kind: StimulusKind::UserText,
        urgency: Urgency::Interrupt,
        source_client_id: Some(ClientId::from(CLIENT)),
        target_companion_id: None,
        text: Some(text.to_owned()),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        metadata: BTreeMap::new(),
    }
}

/// The profile every test companion is born with.
pub fn profile() -> Profile {
    Profile {
        name: "エネ".to_owned(),
        persona: "好奇心旺盛で、少しせっかち".to_owned(),
        speech: "やわらかく、短く話す".to_owned(),
        facets: vec!["まっすぐ".to_owned()],
        examples: vec!["ユーザー：やあ / エネ：やあ！".to_owned()],
        background: vec!["ネットの海で生まれた".to_owned()],
        expressions: vec!["わくわく".to_owned()],
    }
}

/// The companion one test needs.
pub fn companion() -> NewCompanion {
    companion_named(COMPANION)
}

/// One more companion, when a test needs two of them.
pub fn companion_named(id: &str) -> NewCompanion {
    NewCompanion {
        id: CompanionId::from(id),
        avatar_sha256: None,
        profile: profile(),
        voices_json: "[]".to_owned(),
    }
}

/// The provider connection one test points at.
pub fn connection() -> StoredConnection {
    StoredConnection {
        id: ConnectionId::from(CONNECTION),
        adapter: "fake".to_owned(),
        label: "test provider".to_owned(),
        endpoint: None,
        secret_slot: None,
        settings: serde_json::Map::new(),
        is_local: false,
    }
}

/// One model assignment for a slot.
pub fn assignment(slot: &str, model: &str) -> StoredModelAssignment {
    StoredModelAssignment {
        slot: slot.to_owned(),
        companion_id: None,
        connection_id: ConnectionId::from(CONNECTION),
        model_id: model.to_owned(),
        settings: serde_json::Map::new(),
    }
}

/// One model assignment on a named connection.
pub fn assignment_on(connection: &str, slot: &str, model: &str) -> StoredModelAssignment {
    StoredModelAssignment {
        connection_id: ConnectionId::from(connection),
        ..assignment(slot, model)
    }
}

/// A connection that stays on this machine, for a `local_only` call.
pub fn local_connection() -> StoredConnection {
    StoredConnection {
        id: ConnectionId::from("here"),
        adapter: "local".to_owned(),
        label: "this machine".to_owned(),
        endpoint: None,
        secret_slot: None,
        settings: serde_json::Map::new(),
        is_local: true,
    }
}

/// The body one test presence can show.
pub fn body_catalog() -> BodyCatalog {
    BodyCatalog {
        expressions: vec!["happy".to_owned(), "sad".to_owned()],
        motions: vec![ene_domain::types::MotionInfo {
            name: "wave".to_owned(),
            loop_motion: false,
            resting: false,
        }],
        looks: vec!["user".to_owned()],
        effects: Vec::new(),
    }
}

/// One presence declaration: text only, with a body to draw on.
pub fn presence() -> PresenceDeclaration {
    PresenceDeclaration {
        audio_input: false,
        audio_output: false,
        interruptible: true,
        approval_ui: true,
        body: body_catalog(),
        watch_kinds: Vec::new(),
    }
}

/// The client declaration every test connects with.
pub fn hello() -> ClientHello {
    ClientHello {
        client_id: ClientId::from(CLIENT),
        label: "ユーザー".to_owned(),
        roles: vec![ClientRole::Presence],
        presence: Some(presence()),
        node: None,
    }
}

/// A second presence, so a companion can be called from another device.
pub fn phone_hello() -> ClientHello {
    ClientHello {
        client_id: ClientId::from("phone"),
        label: "ユーザー".to_owned(),
        roles: vec![ClientRole::Presence],
        presence: Some(presence()),
        node: None,
    }
}

/// A node-only client declaration.
pub fn node_hello(client_id: &str) -> ClientHello {
    ClientHello {
        client_id: ClientId::from(client_id),
        label: client_id.to_owned(),
        roles: vec![ClientRole::Node],
        presence: None,
        node: Some(NodeDeclaration {
            label: client_id.to_owned(),
            enabled: true,
            summary: "a sensor".to_owned(),
            tools: Vec::new(),
            watch_kinds: Vec::new(),
        }),
    }
}

/// One frozen call the hooks are shown.
pub fn frozen_call() -> FrozenCall {
    FrozenCall::new(
        CallTarget::Plugin {
            plugin_id: PluginId::from("ene.web-search"),
        },
        "web_search__search".to_owned(),
        json!({ "query": "ene", "limit": 3 }),
        CallScope::DialogueTurn {
            turn_id: TurnId::new_uuid(),
        },
    )
}

/// The read-only context a `before_tool` hook gets.
pub fn approval_context() -> ToolApprovalContext {
    ToolApprovalContext {
        work_session_id: WorkSessionId::new_uuid(),
        goal: "調べものを済ませる".to_owned(),
        origin: WorkOrigin::User,
        recent_observation_text: Some("検索結果の一覧".to_owned()),
        recent_blob_ids: Vec::new(),
        recent_turns: Vec::new(),
        answer: None,
        tool: None,
        work_folders: Vec::new(),
    }
}

/// A confirmation that only the person may answer.
pub fn user_interaction() -> InteractionRequest {
    InteractionRequest {
        answerer: Answerer::User,
        title: LocalizedText::Plain("メールを送信".to_owned()),
        source_label: "Mail MCP".to_owned(),
        operation: "mail.send".to_owned(),
        subjects: vec!["client@example.com".to_owned()],
        arguments_json: "{}".to_owned(),
        risk: Risk::External,
        command: false,
        choices: vec![
            InteractionChoice {
                id: "allow_once".to_owned(),
                label: LocalizedText::Plain("今回だけ承認".to_owned()),
                style: ene_domain::safety::InteractionChoiceStyle::Primary,
                detail: None,
            },
            InteractionChoice {
                id: "deny".to_owned(),
                label: LocalizedText::Plain("やめる".to_owned()),
                style: ene_domain::safety::InteractionChoiceStyle::Danger,
                detail: None,
            },
        ],
        ttl_seconds: None,
    }
}

/// One tool a plugin may pin to the head.
pub fn head_tool(
    name: &str,
    external_io: bool,
    risk: Risk,
    command: bool,
) -> ene_domain::types::ToolDef {
    ene_domain::types::ToolDef {
        name: name.to_owned(),
        title: LocalizedText::Plain(name.to_owned()),
        description: "a test tool".to_owned(),
        input_schema: json!({ "type": "object" }),
        exposure: ene_domain::types::ToolExposure::HeadPinned,
        risk,
        annotations: None,
        command,
        external_io,
        timeout_ms: Some(2_000),
        subjects: Vec::new(),
        immediate: true,
    }
}

/// The text every streamed delta of one turn showed.
pub fn delta_text(frames: &[Frame]) -> String {
    frames
        .iter()
        .filter_map(|frame| match &frame.message {
            ServerControlMessage::TurnDelta(delta) => Some(delta.text.as_str()),
            _ => None,
        })
        .collect()
}

/// Every expression broadcast in one turn.
pub fn expressions(frames: &[Frame]) -> Vec<Expression> {
    frames
        .iter()
        .filter_map(|frame| match &frame.message {
            ServerControlMessage::TurnExpression(expression) => {
                Some(expression.expressions.clone())
            }
            _ => None,
        })
        .flatten()
        .collect()
}

/// Every message the companion saved in one turn. The person's own sentence is
/// broadcast as `chat.message` too, right after it is saved.
pub fn messages(frames: &[Frame]) -> Vec<ChatMessagePayload> {
    frames
        .iter()
        .filter_map(|frame| match &frame.message {
            ServerControlMessage::ChatMessage(message)
                if message.speaker_kind == SpeakerKind::Companion =>
            {
                Some(message.clone())
            }
            _ => None,
        })
        .collect()
}

/// Where one turn ended, and why.
pub fn ending(frames: &[Frame]) -> (TurnPhase, Option<TurnFailure>) {
    frames
        .iter()
        .rev()
        .find_map(|frame| match &frame.message {
            ServerControlMessage::TurnState(state)
                if matches!(
                    state.phase,
                    TurnPhase::Completed | TurnPhase::Failed | TurnPhase::Stopped
                ) =>
            {
                Some((state.phase, state.failure.clone()))
            }
            _ => None,
        })
        .expect("the turn ended")
}

/// The phases one turn went through, in order.
pub fn phases(frames: &[Frame]) -> Vec<TurnPhase> {
    frames
        .iter()
        .filter_map(|frame| match &frame.message {
            ServerControlMessage::TurnState(state) => Some(state.phase),
            _ => None,
        })
        .collect()
}

/// The message id one frame names, for an evidence check.
pub fn message_id(frames: &[Frame], text: &str) -> MessageId {
    messages(frames)
        .into_iter()
        .find(|message| message.text == text)
        .map(|message| message.id)
        .expect("the message was broadcast")
}

/// One declared setting.
pub fn field(
    key: &str,
    kind: ene_domain::settings::SettingType,
    required: bool,
) -> ene_domain::settings::SettingField {
    ene_domain::settings::SettingField {
        key: key.to_owned(),
        label: LocalizedText::Plain(key.to_owned()),
        description: None,
        kind,
        required,
        choices: Vec::new(),
        default_value: None,
        fields: Vec::new(),
        item_fields: Vec::new(),
    }
}

/// The settings map a JSON object spells.
pub fn settings(values: Value) -> serde_json::Map<String, Value> {
    match values {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

/// What the tests read off a registry in one word.
pub trait PluginRegistryExt {
    fn health_of(&self, plugin_id: &PluginId) -> ene_host_kernel::plugins::PluginHealth;
}

impl PluginRegistryExt for PluginRegistry {
    fn health_of(&self, plugin_id: &PluginId) -> ene_host_kernel::plugins::PluginHealth {
        self.views()
            .into_iter()
            .find(|view| &view.descriptor.id == plugin_id)
            .map(|view| view.health)
            .expect("a registered plugin")
    }
}
