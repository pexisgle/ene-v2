//! One in-memory plugin and one harness over the real kernel.
//!
//! The fake sits where a provider plugin or an external plugin sits, behind
//! `ene-plugin-abi`, and every assertion reads what the kernel broadcast or what
//! the store kept.

#![allow(
    clippy::allow_attributes,
    dead_code,
    reason = "shared integration test helpers are used unevenly across test binaries"
)]
#![expect(
    unreachable_pub,
    clippy::expect_used,
    reason = "shared integration test helpers are imported via private mod support and panic on setup failure"
)]

use ene_domain::{
    expression::Expression,
    id::{
        BlobId, ClientId, CompanionId, ConnectionId, MessageId, PluginId, TurnId, UtteranceId,
        WorkSessionId,
    },
    safety::{CallScope, CallTarget, FrozenCall, Stimulus, StimulusKind, ToolApprovalContext},
    settings::{SettingField, SettingType},
    types::{
        BodyCatalog, ClientRole, LocalizedText, Modality, Profile, Risk, SpeakerKind, ToolDef,
        Urgency, WorkOrigin,
    },
};
use ene_host_kernel::models::{StoredConnection, StoredModelAssignment};
use ene_host_kernel::plugins::{PluginHealth, PluginRegistry};
use ene_host_kernel::{BlobKeeper, ClientHello, Frame, Kernel, chat_payload};
use ene_plugin_abi::{
    actions::ActionError,
    descriptor::{DataClass, HookEvent, HookSubscription, PluginDescriptor, ProviderDecl},
    hooks::{
        AfterToolInput, BeforeToolInput, BeforeToolVerdict, BeforeTurnInput, OnCompactInput,
        OnCompanionDeletedInput, OnHistoryErasedInput, OnStimulusInput, OnStimulusOutput,
        PromptContribution, ToolCallOutput,
    },
    host::{
        BlobData, BlobReader, BoxFuture, Extension, HostContext, HostPlugin, IndexDocument,
        LanguageDeltaSink, ModelProvider, PluginToolCall, ProviderProbeResult,
    },
    model::{
        AssistantContent, AssistantMessage, DocumentSourceKind, EmbeddingRequest,
        EmbeddingResponse, FinishReason, LanguageRequest, LanguageResponse, Message,
        ProviderConnectionConfig, ProviderError, ProviderErrorKind, ProviderModelInfo, TokenUsage,
        ToolName, ToolResult, UserContent,
    },
};
use ene_protocol::control::{
    ChatMessagePayload, ServerControlMessage, TurnFailure, TurnPhase, TurnStatePayload,
};
use ene_store::{
    CoreStore, SettingsStore, companions::NewCompanion, credentials::SecretStore,
    inbox::InboxRecord, timeline::StoredMessage, turns::TurnRecord, turns::TurnStepRecord,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::broadcast;

pub const COMPANION: &str = "ene";
pub const CONNECTION: &str = "test";
pub const CLIENT: &str = "desk";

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
    /// Stream these pieces and then never answer, so only the kernel can end the
    /// turn.
    Hang(Vec<&'static str>),
    /// Answer with exactly this turn, origin and provider items included.
    Answer(AssistantMessage),
    /// Stop at the output-token limit without answering a word.
    OutOfTokens,
    /// Fail the call.
    Fail(&'static str),
    /// Fail the call with a typed provider failure.
    FailWith(ProviderErrorKind),
}

/// One gate that holds a single call until the test lets it go. It counts
/// permits rather than waiters, so a call cancelled while it waits leaves
/// nothing behind.
#[derive(Clone, Debug)]
pub struct Gates {
    started: Arc<tokio::sync::Semaphore>,
    proceed: Arc<tokio::sync::Semaphore>,
}

impl Gates {
    pub fn new() -> Self {
        Self {
            started: Arc::new(tokio::sync::Semaphore::new(0)),
            proceed: Arc::new(tokio::sync::Semaphore::new(0)),
        }
    }

    /// Waits until the held call has started.
    pub async fn wait_started(&self) {
        self.started.acquire().await.expect("open").forget();
    }

    /// Lets the held call go.
    pub async fn proceed(&self) {
        self.proceed.add_permits(1);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Held {
    Dialogue,
    Summary,
    Compact,
    Tool,
    Stimulus,
}

/// What each hook answers, in call order. A hook with no answer left answers
/// `Continue` / `Allow` / nothing.
#[derive(Clone, Default)]
pub struct Answers {
    stimuli: VecDeque<OnStimulusOutput>,
    before_tool: VecDeque<BeforeToolVerdict>,
    contributions: VecDeque<PromptContribution>,
    compacts: VecDeque<bool>,
    failures: VecDeque<bool>,
    all_fail: bool,
}

impl Answers {
    pub fn stimuli(mut self, replies: Vec<OnStimulusOutput>) -> Self {
        self.stimuli = replies.into();
        self
    }

    pub fn before_tool(mut self, replies: Vec<BeforeToolVerdict>) -> Self {
        self.before_tool = replies.into();
        self
    }

    pub fn contribution(mut self, contribution: PromptContribution) -> Self {
        self.contributions = [contribution].into();
        self
    }

    /// Answers `false` for the `on_compact` calls whose entry is `false`: a
    /// plugin that could not finish the chunk it was handed.
    pub fn compacts(mut self, replies: Vec<bool>) -> Self {
        self.compacts = replies.into();
        self
    }

    pub fn all_failing(mut self) -> Self {
        self.all_fail = true;
        self
    }

    /// Fails the hook calls whose entry is `true`, in call order.
    pub fn failing(mut self, order: Vec<bool>) -> Self {
        self.failures = order.into();
        self
    }

    fn fails(&mut self) -> bool {
        self.failures.pop_front().unwrap_or(false) || self.all_fail
    }
}

fn lock<T>(cell: &Mutex<T>) -> MutexGuard<'_, T> {
    cell.lock().expect("the test holds the lock")
}

fn seen<T: Clone>(cell: &Mutex<Vec<T>>) -> Vec<T> {
    lock(cell).clone()
}

pub struct FakePlugin {
    id: PluginId,
    adapter: Option<String>,
    hooks: Vec<HookSubscription>,
    tools: Vec<ToolDef>,
    settings: Vec<SettingField>,
    action_sets: BTreeMap<String, Vec<String>>,
    stimulus_sources: bool,
    script: Mutex<VecDeque<Step>>,
    cost: Option<(f64, bool)>,
    summaries_refused: AtomicBool,
    gates: Mutex<BTreeMap<Held, Gates>>,
    answers: Mutex<Answers>,
    action_failures: Mutex<BTreeMap<String, ActionError>>,
    broken_actions: Mutex<BTreeMap<String, String>>,
    contextual: bool,
    emits_on_erase: bool,
    hooks_seen: Mutex<Vec<HookEvent>>,
    calls_seen: Mutex<Vec<FrozenCall>>,
    approvals_seen: Mutex<Vec<ToolApprovalContext>>,
    stimuli_seen: Mutex<Vec<Stimulus>>,
    compacts_seen: Mutex<Vec<OnCompactInput>>,
    audited: Mutex<Vec<AfterToolInput>>,
    erasures_seen: Mutex<Vec<OnHistoryErasedInput>>,
    requests_seen: Mutex<Vec<LanguageRequest>>,
    tools_called: Mutex<Vec<PluginToolCall>>,
    emit_results: Mutex<Vec<String>>,
    embedding_models_seen: Mutex<Vec<String>>,
    started_with: Mutex<serde_json::Map<String, Value>>,
    pub refuse_start: AtomicBool,
    pub stops: AtomicUsize,
    host: Mutex<Option<Arc<dyn HostContext>>>,
}

impl FakePlugin {
    pub fn provider(id: &str, adapter: &str) -> Self {
        Self {
            id: PluginId::from(id),
            adapter: Some(adapter.to_owned()),
            hooks: Vec::new(),
            tools: Vec::new(),
            settings: Vec::new(),
            action_sets: BTreeMap::new(),
            stimulus_sources: false,
            script: Mutex::new(VecDeque::new()),
            cost: None,
            summaries_refused: AtomicBool::new(false),
            gates: Mutex::new(BTreeMap::new()),
            answers: Mutex::new(Answers::default()),
            action_failures: Mutex::new(BTreeMap::new()),
            broken_actions: Mutex::new(BTreeMap::new()),
            contextual: false,
            emits_on_erase: false,
            hooks_seen: Mutex::new(Vec::new()),
            calls_seen: Mutex::new(Vec::new()),
            approvals_seen: Mutex::new(Vec::new()),
            stimuli_seen: Mutex::new(Vec::new()),
            compacts_seen: Mutex::new(Vec::new()),
            audited: Mutex::new(Vec::new()),
            erasures_seen: Mutex::new(Vec::new()),
            requests_seen: Mutex::new(Vec::new()),
            tools_called: Mutex::new(Vec::new()),
            emit_results: Mutex::new(Vec::new()),
            embedding_models_seen: Mutex::new(Vec::new()),
            started_with: Mutex::new(serde_json::Map::new()),
            refuse_start: AtomicBool::new(false),
            stops: AtomicUsize::new(0),
            host: Mutex::new(None),
        }
    }

    pub fn hook(id: &str) -> Self {
        Self {
            adapter: None,
            ..Self::provider(id, "")
        }
    }

    /// Subscribes to `events`.
    pub fn hearing(mut self, events: &[HookEvent]) -> Self {
        self.hooks = self.hooks_for(events, &[]);
        self
    }

    /// Subscribes to `events`, asking for `on_stimulus` only on `kinds`.
    pub fn hearing_kinds(mut self, events: &[HookEvent], kinds: &[StimulusKind]) -> Self {
        self.hooks = self.hooks_for(events, kinds);
        self
    }

    /// Makes every subscription critical.
    pub fn critical(mut self) -> Self {
        for hook in &mut self.hooks {
            hook.critical = true;
        }
        self
    }

    /// Declares the order the host calls this plugin's hooks in.
    pub fn priority(mut self, priority: i32) -> Self {
        for hook in &mut self.hooks {
            hook.priority = priority;
        }
        self
    }

    /// Declares how long the host may wait for this plugin's hooks.
    pub fn timeout(mut self, timeout_ms: u32) -> Self {
        for hook in &mut self.hooks {
            hook.timeout_ms = timeout_ms;
        }
        self
    }

    fn hooks_for(&self, events: &[HookEvent], kinds: &[StimulusKind]) -> Vec<HookSubscription> {
        events
            .iter()
            .map(|event| HookSubscription {
                event: *event,
                kinds: kinds.to_vec(),
                critical: false,
                priority: 100,
                timeout_ms: 1_000,
            })
            .collect()
    }

    pub fn with_tools(mut self, tools: Vec<ToolDef>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_script(mut self, steps: Vec<Step>) -> Self {
        self.script = Mutex::new(steps.into());
        self
    }

    pub fn answering(mut self, answers: Answers) -> Self {
        self.answers = Mutex::new(answers);
        self
    }

    /// Declares the settings this plugin reads.
    pub fn with_settings(mut self, settings: Vec<SettingField>) -> Self {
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

    /// Reports this cost in the `TokenUsage` of every answer.
    pub fn costing(mut self, cost_usd: f64, is_estimate: bool) -> Self {
        self.cost = Some((cost_usd, is_estimate));
        self
    }

    /// Refuses every background summary.
    pub fn refusing_summaries(self) -> Self {
        self.summaries_refused.store(true, Ordering::SeqCst);
        self
    }

    /// Answers these actions with the typed failure a standard page returns.
    pub fn refusing_actions(mut self, failures: Vec<(&str, ActionError)>) -> Self {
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

    /// Wraps this plugin's typed action failures in `.context(...)`.
    pub fn with_context_on_failures(mut self) -> Self {
        self.contextual = true;
        self
    }

    /// Raises a stimulus from inside `on_history_erased`, keeping what it
    /// answered.
    pub fn emitting_on_erase(mut self) -> Self {
        self.emits_on_erase = true;
        self
    }

    /// Queues more scripted answers behind the ones already waiting.
    pub fn push_script(&self, steps: Vec<Step>) {
        lock(&self.script).extend(steps);
    }

    /// Holds one kind of call until the test lets it go.
    pub fn hold(&self, held: Held, gates: &Gates) {
        lock(&self.gates).insert(held, gates.clone());
    }

    /// Lets every later call of that kind through without waiting.
    pub fn release(&self, held: Held) {
        lock(&self.gates).remove(&held);
    }

    pub fn id(&self) -> PluginId {
        self.id.clone()
    }

    pub fn requests(&self) -> Vec<LanguageRequest> {
        seen(&self.requests_seen)
    }

    pub fn tool_calls(&self) -> Vec<PluginToolCall> {
        seen(&self.tools_called)
    }

    pub fn calls(&self) -> Vec<FrozenCall> {
        seen(&self.calls_seen)
    }

    pub fn approvals(&self) -> Vec<ToolApprovalContext> {
        seen(&self.approvals_seen)
    }

    pub fn stimuli(&self) -> Vec<Stimulus> {
        seen(&self.stimuli_seen)
    }

    pub fn compacts(&self) -> Vec<OnCompactInput> {
        seen(&self.compacts_seen)
    }

    pub fn audited(&self) -> Vec<AfterToolInput> {
        seen(&self.audited)
    }

    pub fn erasures(&self) -> Vec<OnHistoryErasedInput> {
        seen(&self.erasures_seen)
    }

    pub fn hooks(&self) -> Vec<HookEvent> {
        seen(&self.hooks_seen)
    }

    pub fn emit_results(&self) -> Vec<String> {
        seen(&self.emit_results)
    }

    pub fn embedding_models(&self) -> Vec<String> {
        seen(&self.embedding_models_seen)
    }

    pub fn started_with(&self) -> serde_json::Map<String, Value> {
        lock(&self.started_with).clone()
    }

    pub fn host(&self) -> Arc<dyn HostContext> {
        lock(&self.host).clone().expect("the plugin is running")
    }

    /// Shows the host that a hook was called, or fails the way a down plugin
    /// does.
    fn seen(&self, event: HookEvent) -> anyhow::Result<()> {
        lock(&self.hooks_seen).push(event);
        if lock(&self.answers).fails() {
            return Err(anyhow::anyhow!("the plugin is down"));
        }
        Ok(())
    }

    fn next_step(&self) -> Step {
        lock(&self.script)
            .pop_front()
            .unwrap_or_else(|| Step::Text(vec!["うん。"]))
    }

    /// Holds one call at its gate, so a race can be staged inside it.
    async fn at(&self, held: Held) {
        let gates = lock(&self.gates).get(&held).cloned();
        if let Some(gates) = gates {
            gates.started.add_permits(1);
            gates.proceed.acquire().await.expect("open").forget();
        }
    }

    /// Holds a background summary at its gate, and refuses it when the test
    /// asked for that.
    async fn hold_summary(&self, request: &LanguageRequest) -> Result<(), ProviderError> {
        let summarising = request
            .messages
            .first()
            .is_some_and(|message| message_text(message).contains("要約にしてください"));
        self.at(if summarising {
            Held::Summary
        } else {
            Held::Dialogue
        })
        .await;
        match summarising && self.summaries_refused.load(Ordering::SeqCst) {
            true => Err(ProviderError::new(
                ProviderErrorKind::Unreachable,
                "the summary cannot be written",
            )),
            false => Ok(()),
        }
    }
}

impl HostPlugin for FakePlugin {
    fn descriptor(&self) -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            self.id.clone(),
            LocalizedText::Plain(self.id.to_string()),
            "1.0.0",
            LocalizedText::Plain("an in-memory test plugin".to_owned()),
        );
        let mut descriptor = {
            descriptor.hooks = self.hooks.clone();
            descriptor.tools = self.tools.clone();
            descriptor.settings = self.settings.clone();
            descriptor.action_sets = self.action_sets.clone();
            descriptor.stimulus_sources = self.stimulus_sources;
            descriptor
        };
        if let Some(adapter) = &self.adapter {
            descriptor.providers = vec![ProviderDecl {
                id: adapter.clone(),
                label: LocalizedText::Plain(adapter.clone()),
                modalities: vec![Modality::Language, Modality::Embedding],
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
            *lock(&self.host) = Some(context);
            *lock(&self.started_with) = settings;
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.stops.fetch_add(1, Ordering::SeqCst);
            *lock(&self.host) = None;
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
            lock(&self.embedding_models_seen).push(request.model.clone());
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
            lock(&self.requests_seen).push(request.clone());
            self.hold_summary(&request).await?;
            let usage = Some(TokenUsage {
                input_tokens: 21,
                cached_input_tokens: 5,
                output_tokens: 8,
                cost_usd: self.cost.map(|(cost, _)| cost),
                cost_is_estimate: self.cost.is_some_and(|(_, estimate)| estimate),
            });
            let answer = |message: AssistantMessage, finish_reason| {
                Ok(LanguageResponse {
                    message,
                    usage,
                    finish_reason: Some(finish_reason),
                })
            };
            let say = |text: &str| {
                if let Some(sink) = &sink {
                    sink.on_text(text);
                }
            };
            match self.next_step() {
                Step::Text(pieces) => {
                    say(&pieces.concat());
                    let text = pieces.concat();
                    answer(
                        AssistantMessage::new(vec![AssistantContent::text(text)]),
                        FinishReason::Stop,
                    )
                }
                Step::Reasoned {
                    reasoning,
                    signature,
                    text,
                } => {
                    say(text);
                    answer(
                        AssistantMessage::new(vec![
                            AssistantContent::reasoning(reasoning.to_owned()).with_native(json!({
                                "type": "reasoning",
                                "signature": signature,
                            })),
                            AssistantContent::text(text.to_owned()),
                        ]),
                        FinishReason::Stop,
                    )
                }
                Step::Tool { name, arguments } => answer(
                    AssistantMessage::new(vec![tool_call(name, arguments)?]),
                    FinishReason::ToolCalls,
                ),
                Step::SayAndTool {
                    text,
                    name,
                    arguments,
                } => {
                    say(text);
                    answer(
                        AssistantMessage::new(vec![
                            AssistantContent::text(text.to_owned()),
                            tool_call(name, arguments)?,
                        ]),
                        FinishReason::ToolCalls,
                    )
                }
                Step::BreakOff(text) => {
                    say(text);
                    Err(ProviderError::new(
                        ProviderErrorKind::Unreachable,
                        "the stream broke off",
                    ))
                }
                // The stream stays open for ever: only the kernel ends the turn.
                Step::Hang(pieces) => {
                    say(&pieces.concat());
                    std::future::pending().await
                }
                Step::Answer(message) => {
                    say(&message.text());
                    answer(message, FinishReason::Stop)
                }
                Step::OutOfTokens => {
                    answer(AssistantMessage::new(Vec::new()), FinishReason::Length)
                }
                Step::Fail(reason) => Err(ProviderError::new(ProviderErrorKind::Other, reason)),
                Step::FailWith(kind) => Err(ProviderError::new(kind, "the fixture refused")),
            }
        })
    }
}

fn tool_call(name: &str, arguments: Value) -> Result<AssistantContent, ProviderError> {
    let name = ToolName::try_from(name)
        .map_err(|_| ProviderError::new(ProviderErrorKind::Other, "the tool name is not usable"))?;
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
            self.at(Held::Stimulus).await;
            lock(&self.stimuli_seen).push(input.stimulus);
            Ok(lock(&self.answers)
                .stimuli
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
            Ok(lock(&self.answers)
                .contributions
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
            lock(&self.calls_seen).push(input.call);
            lock(&self.approvals_seen).push(input.context);
            Ok(lock(&self.answers)
                .before_tool
                .pop_front()
                .unwrap_or(BeforeToolVerdict::Allow))
        })
    }

    fn after_tool(&self, input: AfterToolInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.seen(HookEvent::AfterTool)?;
            lock(&self.audited).push(input);
            Ok(())
        })
    }

    fn on_compact(&self, input: OnCompactInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            lock(&self.compacts_seen).push(input);
            self.seen(HookEvent::OnCompact)?;
            self.at(Held::Compact).await;
            match lock(&self.answers).compacts.pop_front().unwrap_or(true) {
                true => Ok(()),
                false => Err(anyhow::anyhow!("the chunk could not be folded")),
            }
        })
    }

    fn on_history_erased(&self, input: OnHistoryErasedInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.seen(HookEvent::OnHistoryErased)?;
            lock(&self.erasures_seen).push(input);
            if self.emits_on_erase {
                // The hook runs while the erasure holds the kernel's erasure
                // slot, so this must fail fast rather than wait for a paused
                // loop.
                let host = lock(&self.host)
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("the plugin was never started"))?;
                let recorded = match host.emit_stimulus(stimulus_of("sched:after-erase")).await {
                    Ok(()) => "accepted".to_owned(),
                    Err(error) => error.to_string(),
                };
                lock(&self.emit_results).push(recorded);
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

    fn call_tool(&self, call: PluginToolCall) -> BoxFuture<'_, anyhow::Result<ToolCallOutput>> {
        Box::pin(async move {
            lock(&self.tools_called).push(call.clone());
            self.at(Held::Tool).await;
            Ok(ToolCallOutput {
                text: format!("{} の結果", call.name),
                is_error: false,
                blob_ids: Vec::new(),
            })
        })
    }

    fn invoke_action(&self, action: &str, _params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        let typed = lock(&self.action_failures).get(action).cloned();
        let broken = lock(&self.broken_actions).get(action).cloned();
        let contextual = self.contextual;
        Box::pin(async move {
            if let Some(typed) = typed {
                return Err(if contextual {
                    anyhow::Error::new(typed).context("the page could not answer")
                } else {
                    typed.into()
                });
            }
            match broken {
                Some(broken) => Err(anyhow::anyhow!("{broken}")),
                None => Ok(json!({ "ok": true })),
            }
        })
    }
}

/// The host's blob store for a test: bytes by id, and the set of blobs each
/// companion keeps alive. Nothing expires here, so a forgotten blob is the one
/// that "expired".
#[derive(Debug, Default)]
pub struct TestBlobs {
    bytes: Mutex<BTreeMap<BlobId, BlobData>>,
    kept: Mutex<BTreeMap<CompanionId, BTreeSet<BlobId>>>,
}

impl TestBlobs {
    /// Stores one image and answers the id it got.
    pub fn put(&self, media_type: &str, bytes: Vec<u8>) -> BlobId {
        let blob_id = BlobId::new_uuid();
        lock(&self.bytes).insert(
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
        lock(&self.bytes).remove(blob_id);
    }

    pub fn kept(&self, companion_id: &CompanionId) -> BTreeSet<BlobId> {
        lock(&self.kept)
            .get(companion_id)
            .cloned()
            .unwrap_or_default()
    }
}

impl BlobReader for TestBlobs {
    fn read_blob<'a>(&'a self, blob_id: &'a BlobId) -> BoxFuture<'a, anyhow::Result<BlobData>> {
        Box::pin(async move {
            lock(&self.bytes)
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
            lock(&self.kept).insert(companion_id.clone(), blob_ids);
            Ok(())
        })
    }
}

pub struct Harness {
    pub store: CoreStore,
    pub settings: SettingsStore,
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
        let settings = SettingsStore::memory();
        let blobs = Arc::new(TestBlobs::default());
        let (kernel, plugins) = open(&store, &settings, &blobs, plugins).await;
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
            settings,
            kernel,
            plugins,
            blobs,
            frames,
            pending: VecDeque::new(),
        }
    }

    /// Restarts the kernel over the same store and settings, as a new process would.
    pub async fn restart(&mut self, plugins: Vec<Arc<FakePlugin>>) {
        self.kernel.shutdown().await;
        let (kernel, registry) = open(&self.store, &self.settings, &self.blobs, plugins).await;
        kernel.connect_client(hello()).await.expect("connects");
        self.frames = kernel.subscribe().frames;
        self.pending.clear();
        self.plugins = registry;
        self.kernel = kernel;
    }

    /// Replaces the assignments at the revisions stored now, for tests that are
    /// not about a stale revision.
    pub async fn save_assignments(&self, assignments: Vec<StoredModelAssignment>) {
        let stored = self.kernel.list_model_assignments_versioned();
        let entries = assignments
            .into_iter()
            .map(|entry| {
                let revision = stored
                    .iter()
                    .find(|record| record.id == entry.key())
                    .map_or(0, |record| record.revision);
                (entry, revision)
            })
            .collect();
        self.kernel
            .put_model_assignments(entries)
            .await
            .expect("the assignments are saved");
    }

    /// Points the language slot at a small context window, so a compaction runs
    /// after a few exchanges.
    pub async fn small_context(&self) {
        let mut small = assignment("language", "test-model");
        small
            .settings
            .insert("context_length".to_owned(), json!(4_096));
        self.kernel
            .put_model_assignments(vec![(small, 1)])
            .await
            .expect("sets a small context window");
    }

    /// Sends one typed message as the person and answers its utterance id.
    pub async fn send(&mut self, text: &str) -> String {
        let utterance_id = UtteranceId::new_uuid();
        let took = self
            .kernel
            .submit_stimulus(
                &ClientId::from(CLIENT),
                Stimulus {
                    id: utterance_id.to_string(),
                    ..typed("", text)
                },
            )
            .await
            .expect("the stimulus is accepted");
        assert!(took, "the companion took the person's words up");
        utterance_id.to_string()
    }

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

    pub async fn events_until(&mut self, finished: impl Fn(&Frame) -> bool) -> Vec<Frame> {
        let mut frames = Vec::new();
        loop {
            let frame = match self.pending.pop_front() {
                Some(frame) => frame,
                None => self.recv_event().await,
            };
            let done = finished(&frame);
            frames.push(frame);
            if done {
                return frames;
            }
        }
    }

    /// The id of the turn that started, keeping its frames for `turn_events`.
    pub async fn turn_id(&mut self) -> TurnId {
        loop {
            if let Some(turn_id) = self.pending.iter().find_map(|frame| match &frame.message {
                ServerControlMessage::TurnState(state) => Some(state.turn_id.clone()),
                _ => None,
            }) {
                return turn_id;
            }
            let frame = self.recv_event().await;
            self.pending.push_back(frame);
        }
    }

    pub async fn exchange(&mut self, text: &str) -> Vec<Frame> {
        self.send(text).await;
        self.turn_events().await
    }

    pub fn waiting(&mut self) -> Vec<Frame> {
        let mut frames: Vec<Frame> = self.pending.drain(..).collect();
        while let Ok(frame) = self.frames.try_recv() {
            frames.push(frame);
        }
        frames
    }

    pub async fn history(&self) -> Vec<StoredMessage> {
        self.kernel
            .list_history(Some(&CompanionId::from(COMPANION)), None, 500)
            .await
            .expect("the history is readable")
            .messages
    }

    pub async fn texts(&self) -> Vec<String> {
        self.history()
            .await
            .iter()
            .map(|message| message.text.clone())
            .collect()
    }

    pub async fn inbox(&self) -> Vec<InboxRecord> {
        self.store
            .list_inbox(&CompanionId::from(COMPANION))
            .await
            .expect("the inbox is readable")
    }

    pub async fn summary(&self) -> Option<ene_store::timeline::SummaryRecord> {
        self.store
            .get_summary(&CompanionId::from(COMPANION))
            .await
            .expect("the summary is readable")
    }

    pub async fn turns(&self) -> Vec<(TurnRecord, Vec<TurnStepRecord>)> {
        self.store
            .list_turns_with_steps(&CompanionId::from(COMPANION), None)
            .await
            .expect("the turn records are readable")
    }

    async fn recv_event(&mut self) -> Frame {
        match tokio::time::timeout(Duration::from_secs(10), self.frames.recv()).await {
            Ok(Ok(frame)) => frame,
            Ok(Err(error)) => panic!("the frame channel closed: {error}"),
            Err(_) => panic!("no frame arrived"),
        }
    }
}

async fn open(
    store: &CoreStore,
    settings: &SettingsStore,
    blobs: &Arc<TestBlobs>,
    plugins: Vec<Arc<FakePlugin>>,
) -> (Kernel, Arc<PluginRegistry>) {
    let registry = registry_with(store, settings).await;
    let kernel = Kernel::new(
        store.clone(),
        settings.clone(),
        SecretStore::memory(),
        registry.clone(),
        Some(blobs.clone()),
    )
    .await
    .expect("kernel");
    for plugin in plugins {
        kernel
            .register_plugin(plugin, true)
            .await
            .expect("registers the plugin");
    }
    (kernel, registry)
}

pub async fn registry_of(store: &CoreStore) -> Arc<PluginRegistry> {
    registry_with(store, &SettingsStore::memory()).await
}

pub async fn registry_with(store: &CoreStore, settings: &SettingsStore) -> Arc<PluginRegistry> {
    Arc::new(
        PluginRegistry::load(store.clone(), settings.clone(), SecretStore::memory())
            .await
            .expect("plugin registry"),
    )
}

pub fn health(registry: &PluginRegistry, plugin_id: &PluginId) -> PluginHealth {
    registry
        .views()
        .into_iter()
        .find(|view| &view.descriptor.id == plugin_id)
        .map(|view| view.health)
        .expect("a registered plugin")
}

/// Polls `check` until it answers, or panics naming what never happened. A race
/// is staged with gates; this is only for what the kernel settles behind a turn.
pub async fn until<T, F, Fut>(what: &str, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    for _ in 0..750 {
        if let Some(value) = check().await {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what} never happened");
}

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

pub fn latest_user_text(message: &Message) -> String {
    match message {
        Message::User { content } => content
            .iter()
            .rev()
            .find_map(|part| part.as_text().map(str::to_owned))
            .unwrap_or_default(),
        other => message_text(other),
    }
}

/// What one message is, as the model reads it: `system`, `user`, `tool` or
/// `assistant`.
pub fn message_role(message: &Message) -> &'static str {
    match message {
        Message::System { .. } => "system",
        Message::User { content } => match content
            .iter()
            .any(|part| matches!(part, UserContent::ToolResult(_)))
        {
            true => "tool",
            false => "user",
        },
        Message::Assistant(_) => "assistant",
    }
}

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

/// Everything one request showed the model, without its system layers, joined.
pub fn asked(request: &LanguageRequest) -> String {
    request
        .messages
        .iter()
        .filter(|message| message_role(message) != "system")
        .map(message_text)
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn request(provider: &FakePlugin, index: usize) -> LanguageRequest {
    provider
        .requests()
        .into_iter()
        .nth(index)
        .unwrap_or_else(|| panic!("request {index} was made"))
}

pub fn images(request: &LanguageRequest) -> Vec<(Vec<u8>, Option<String>)> {
    request
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::User { content } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|part| {
            let UserContent::Image(image) = part else {
                return None;
            };
            let bytes = match &image.data {
                DocumentSourceKind::Raw(bytes) => bytes.clone(),
                _ => Vec::new(),
            };
            let media_type = serde_json::to_value(&image.media_type)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned));
            Some((bytes, media_type))
        })
        .collect()
}

pub fn tool_result_text(provider: &FakePlugin) -> String {
    provider
        .requests()
        .iter()
        .flat_map(|request| tool_results(&request.messages))
        .flat_map(|result| result.content)
        .map(|content| content.to_text("[image]"))
        .collect::<Vec<_>>()
        .join("\n")
}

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
        blob_ids: Vec::new(),
        local_only: false,
        metadata: BTreeMap::new(),
    }
}

pub fn stimulus_of(id: &str) -> Stimulus {
    Stimulus {
        kind: StimulusKind::ScheduleDue,
        urgency: Urgency::Queue,
        ..typed(id, "It is standup time.")
    }
}

pub fn stimulus(kind: StimulusKind, urgency: Urgency) -> Stimulus {
    Stimulus {
        kind,
        urgency,
        ..typed("stimulus-1", "なにか")
    }
}

pub async fn said(store: &CoreStore, text: &str) -> MessageId {
    append(store, SpeakerKind::User, None, "ユーザー", text).await
}

pub async fn heard_from(store: &CoreStore, companion: &str, text: &str) -> MessageId {
    append(
        store,
        SpeakerKind::Companion,
        Some(CompanionId::from(companion)),
        "ミオ",
        text,
    )
    .await
}

async fn append(
    store: &CoreStore,
    speaker_kind: SpeakerKind,
    companion_id: Option<CompanionId>,
    speaker_name: &str,
    text: &str,
) -> MessageId {
    store
        .append_message(
            &ene_store::timeline::NewMessage {
                id: MessageId::new_uuid(),
                speaker_kind,
                companion_id,
                speaker_name: speaker_name.to_owned(),
                turn_id: None,
                origin_utterance_id: None,
                origin_client_id: None,
                input: None,
                text: text.to_owned(),
                attachments_json: "[]".to_owned(),
                interrupted: false,
                internal_tool_json: None,
                created_at: "2026-01-02T00:00:00Z".to_owned(),
            },
            &[CompanionId::from(COMPANION)],
        )
        .await
        .expect("the message is stored")
        .id
}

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

pub fn companion() -> NewCompanion {
    companion_named(COMPANION)
}

pub fn companion_named(id: &str) -> NewCompanion {
    NewCompanion {
        id: CompanionId::from(id),
        avatar_sha256: None,
        profile: profile(),
    }
}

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

pub fn local_connection() -> StoredConnection {
    StoredConnection {
        id: ConnectionId::from("here"),
        adapter: "local".to_owned(),
        label: "this machine".to_owned(),
        is_local: true,
        ..connection()
    }
}

pub fn assignment(slot: &str, model: &str) -> StoredModelAssignment {
    StoredModelAssignment {
        slot: slot.to_owned(),
        companion_id: None,
        connection_id: ConnectionId::from(CONNECTION),
        model_id: model.to_owned(),
        settings: serde_json::Map::new(),
    }
}

pub fn assignment_on(connection: &str, slot: &str, model: &str) -> StoredModelAssignment {
    StoredModelAssignment {
        connection_id: ConnectionId::from(connection),
        ..assignment(slot, model)
    }
}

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

pub fn hello() -> ClientHello {
    ClientHello {
        client_id: ClientId::from(CLIENT),
        label: "ユーザー".to_owned(),
        roles: vec![ClientRole::Presence],
        presence: Some(body_catalog()),
        node: false,
    }
}

pub fn phone_hello() -> ClientHello {
    ClientHello {
        client_id: ClientId::from("phone"),
        ..hello()
    }
}

pub fn node_hello(client_id: &str) -> ClientHello {
    ClientHello {
        client_id: ClientId::from(client_id),
        label: client_id.to_owned(),
        roles: vec![ClientRole::Node],
        presence: None,
        node: true,
    }
}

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

pub fn approval_context() -> ToolApprovalContext {
    ToolApprovalContext {
        work_session_id: WorkSessionId::new_uuid(),
        goal: "調べものを済ませる".to_owned(),
        origin: WorkOrigin::User,
        recent_observation_text: Some("検索結果の一覧".to_owned()),
        recent_turns: Vec::new(),
        answer: None,
        tool: None,
        work_folders: Vec::new(),
    }
}

pub fn head_tool(name: &str, external_io: bool, risk: Risk, command: bool) -> ToolDef {
    ToolDef {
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

pub fn delta_text(frames: &[Frame]) -> String {
    frames
        .iter()
        .filter_map(|frame| match &frame.message {
            ServerControlMessage::TurnDelta(delta) => Some(delta.text.as_str()),
            _ => None,
        })
        .collect()
}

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

pub fn phase(frames: &[Frame]) -> TurnPhase {
    ending(frames).0
}

pub fn phases(frames: &[Frame]) -> Vec<TurnPhase> {
    frames
        .iter()
        .filter_map(|frame| match &frame.message {
            ServerControlMessage::TurnState(state) => Some(state.phase),
            _ => None,
        })
        .collect()
}

pub fn field(key: &str, kind: SettingType, required: bool) -> SettingField {
    SettingField {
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

pub fn settings(values: Value) -> serde_json::Map<String, Value> {
    match values {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

pub fn document(id: &str, class: DataClass, text: &str) -> IndexDocument {
    IndexDocument {
        id: id.to_owned(),
        companion_id: Some(CompanionId::from(COMPANION)),
        data_class: class,
        text: text.to_owned(),
        metadata: json!({ "kind": id }),
        embedding: None,
        embedding_space_id: None,
    }
}

pub fn stored_payload(message: &StoredMessage) -> ChatMessagePayload {
    chat_payload(message)
}
