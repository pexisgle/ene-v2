#![forbid(unsafe_code)]

//! Host microkernel: typed state machine, attention routing, the safety
//! pipeline, four-layer prompt assembly, model routing and dialogue execution.
//!
//! The kernel owns only what the target design gives the core: the continuous
//! timeline, the sliding summary, the immutable `Profile`, exclusive presence
//! residency, the unified tool safety pipeline, and the four-modality model
//! gateway. Memory, mind, approval policy, perception, work strategy and
//! providers are plugins, reachable only through `ene-plugin-abi`.
//!
//! [`CoreState`] is pure and synchronous: every rule about who is connected,
//! where a companion lives and which turn is running is decided in one place
//! and driven through typed [`CoreCommand`]s. [`Kernel`] is the thin async
//! shell around it: it runs jobs, stores rows and broadcasts events.

pub mod clock;
mod compact;
mod dialogue;
pub mod error;
pub mod models;
pub mod plugins;
pub mod prompt;
pub mod state;

use crate::{
    clock::now_iso8601,
    models::{
        ModelRouter, StoredConnection, StoredModelAssignment, delete_connection, list_connections,
        list_model_assignments, put_connection, put_model_assignments, query_usage,
    },
    plugins::{HostContextFactory, KernelHostContext, OnStimulusOutcome, PluginRegistry},
    state::CoreState,
};
use ene_domain::{
    character::BundledCharacter,
    id::{ClientId, CompanionId, ConnectionId, MessageId, PluginId, TurnId, UtteranceId},
    safety::{
        Answerer, FrozenCall, InteractionRequest, Stimulus, StimulusKind, ToolApprovalContext,
    },
    types::SpeakerKind,
};
use ene_plugin_abi::{
    host::{HostContext, HostPlugin, ProviderProbeResult},
    model::{ChatImage, ProviderModelInfo},
};
use ene_store::{
    CoreStore,
    companions::{NewCompanion, StoredCompanion},
    credentials::SecretStore,
    timeline::{HistoryPage, NewMessage, StoredMessage},
    usage::UsageRow,
};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub use error::{KernelError, KernelResult};
pub use models::{
    ModelCatalog, ResolvedModel, SlotRequest, is_slot_configured, resolve_model_slot,
};
pub use plugins::{BeforeToolDecision, PluginHealth, PluginView};
pub use prompt::{DialoguePrompt, PresenceView, PromptContext, build_dialogue_messages};
pub use state::{
    ActiveTurn, ClientHello, CompanionCall, CompanionResidency, CoreCommand, DeltaPhase,
    KernelEvent, NodeDeclaration, PresenceDeclaration, SequencedEvent, TurnFailure, TurnHandoff,
    TurnPhase,
};

/// How many events the broadcast channel keeps for slow subscribers.
const BROADCAST_CAPACITY: usize = 512;
/// How much history the interaction-answer check reads when looking for the
/// person's own words.
const EVIDENCE_PAGE: u32 = 200;

/// What the kernel is made of, shared by every job it runs.
pub(crate) struct KernelInner {
    pub(crate) store: CoreStore,
    secrets: SecretStore,
    pub(crate) state: Mutex<CoreState>,
    pub(crate) plugins: Arc<PluginRegistry>,
    pub(crate) router: Arc<ModelRouter>,
    turns: Mutex<BTreeMap<TurnId, RunningTurn>>,
    pub(crate) events: broadcast::Sender<SequencedEvent>,
    compacting: Mutex<BTreeSet<CompanionId>>,
    /// Counts every erase of conversation data, so a summary computed before one
    /// is thrown away instead of describing a history that no longer exists.
    erase_generation: AtomicU64,
    /// Held while one stimulus is accepted, and while the history is erased or a
    /// companion is deleted, so neither lands in the middle of the other.
    accepting: tokio::sync::Mutex<()>,
}

/// One dialogue turn in flight, and the token that stops it.
struct RunningTurn {
    companion_id: CompanionId,
    utterance_id: UtteranceId,
    cancel: CancellationToken,
}

impl KernelInner {
    /// Reads or changes the core state.
    pub(crate) fn with_state<T>(&self, run: impl FnOnce(&mut CoreState) -> T) -> T {
        let mut state = self.state.lock();
        run(&mut state)
    }

    /// Appends one event to the ring and passes it on.
    pub(crate) fn emit(&self, event: KernelEvent) {
        let sequenced = self.with_state(|state| state.push_event(event));
        self.publish(sequenced);
    }

    /// Passes on events a transition already appended.
    pub(crate) fn emit_all(&self, events: Vec<SequencedEvent>) {
        for event in events {
            self.publish(event);
        }
    }

    fn publish(&self, event: SequencedEvent) {
        if self.events.send(event).is_err() {
            tracing::debug!("no client is listening for kernel events");
        }
    }

    fn register_turn(
        &self,
        turn_id: &TurnId,
        companion_id: &CompanionId,
        utterance_id: &UtteranceId,
    ) -> CancellationToken {
        let cancel = CancellationToken::new();
        self.turns.lock().insert(
            turn_id.clone(),
            RunningTurn {
                companion_id: companion_id.clone(),
                utterance_id: utterance_id.clone(),
                cancel: cancel.clone(),
            },
        );
        cancel
    }

    /// Forgets a turn that ended, on the running map and in the core state, so a
    /// companion called afterwards is never handed the text of a turn that is
    /// already over.
    pub(crate) fn finish_turn(&self, turn_id: &TurnId) {
        self.turns.lock().remove(turn_id);
        self.with_state(|state| state.end_turn(turn_id));
    }

    /// Takes one turn out of the running ones and answers whether it was the
    /// last one its utterance had. Two turns failing together cannot both take
    /// the other for one that still answers.
    pub(crate) fn was_last_turn_of(&self, turn_id: &TurnId, utterance_id: &UtteranceId) -> bool {
        let mut turns = self.turns.lock();
        turns.remove(turn_id);
        !turns
            .values()
            .any(|turn| &turn.utterance_id == utterance_id)
    }

    /// Stops every turn the filter accepts and answers how many were stopped.
    fn stop_turns(&self, keep: impl Fn(&RunningTurn) -> bool) -> usize {
        let mut turns = self.turns.lock();
        let stopped: Vec<TurnId> = turns
            .iter()
            .filter(|(_, turn)| keep(turn))
            .map(|(turn_id, _)| turn_id.clone())
            .collect();
        for turn_id in &stopped {
            if let Some(turn) = turns.remove(turn_id) {
                turn.cancel.cancel();
            }
        }
        stopped.len()
    }

    fn claim_compaction(&self, companion_id: &CompanionId) -> bool {
        self.compacting.lock().insert(companion_id.clone())
    }

    fn release_compaction(&self, companion_id: &CompanionId) {
        self.compacting.lock().remove(companion_id);
    }

    /// The generation of the conversation data: every erase moves it on.
    pub(crate) fn erase_generation(&self) -> u64 {
        self.erase_generation.load(Ordering::SeqCst)
    }

    /// Records that conversation data was erased, so work computed over the old
    /// history discards itself.
    fn bump_erase_generation(&self) {
        self.erase_generation.fetch_add(1, Ordering::SeqCst);
    }
}

/// The host microkernel handle.
#[derive(Clone)]
pub struct Kernel {
    inner: Arc<KernelInner>,
}

impl std::fmt::Debug for Kernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kernel")
            .field(
                "session_id",
                &self.inner.with_state(|state| state.session_id().to_owned()),
            )
            .field("last_seq", &self.inner.with_state(|state| state.last_seq()))
            .finish()
    }
}

/// Where a reconnecting client is told to start.
#[derive(Clone, Debug, PartialEq)]
pub enum EventResume {
    /// The ring still covers `last_seq`.
    Resumed(Vec<SequencedEvent>),
    /// The client must take a fresh snapshot of this session.
    Snapshot { session_id: String },
}

/// What a stimulus became.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StimulusAccepted {
    pub utterance_id: UtteranceId,
    /// A hook dropped it, so no turn started.
    pub dropped: bool,
}

/// How a confirmation was answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InteractionAnswer {
    /// The person pressed a choice on the card.
    Card { choice_id: String },
    /// The head read the person's own words.
    Message { message_id: MessageId },
}

/// New plugin settings, the on/off switch and the pinned tools the person
/// approved.
#[derive(Clone, Debug, Default)]
pub struct PluginConfig {
    pub settings: Map<String, Value>,
    pub enabled: bool,
    pub approved_tools: Vec<String>,
}

impl Kernel {
    /// Opens the kernel over one store, one secret store and one plugin
    /// registry, loading the companions that are already stored.
    pub async fn new(
        store: CoreStore,
        secrets: SecretStore,
        plugins: Arc<PluginRegistry>,
    ) -> KernelResult<Self> {
        let router = Arc::new(ModelRouter::new(
            store.clone(),
            secrets.clone(),
            plugins.clone(),
        ));
        plugins.attach_host(Arc::new(KernelEnvironment {
            store: store.clone(),
            router: router.clone(),
        }));
        let mut state = CoreState::new(uuid::Uuid::new_v4().to_string());
        for companion in store.list_companions().await? {
            state.set_residency(
                companion.id,
                companion.presence_client_id,
                companion.presence_epoch,
                companion.dismissed,
            );
        }
        // After a restart no turn can still be in flight, so the ones the last
        // run left open are closed as failed instead of hanging for ever.
        match store.mark_running_turns_failed(&now_iso8601()).await {
            Ok(0) => {}
            Ok(marked) => tracing::info!(marked, "turns of the previous run were closed"),
            Err(error) => tracing::warn!(%error, "the turns of the previous run stay open"),
        }
        let (events, _) = broadcast::channel(BROADCAST_CAPACITY);
        Ok(Self {
            inner: Arc::new(KernelInner {
                store,
                secrets,
                state: Mutex::new(state),
                plugins,
                router,
                turns: Mutex::new(BTreeMap::new()),
                events,
                compacting: Mutex::new(BTreeSet::new()),
                erase_generation: AtomicU64::new(0),
                accepting: tokio::sync::Mutex::new(()),
            }),
        })
    }

    /// The four-modality router, for the host app to reach directly.
    pub fn router(&self) -> Arc<ModelRouter> {
        self.inner.router.clone()
    }

    /// Registers one plugin. A bundled plugin starts with its `head_pinned`
    /// tools approved; an external one waits for the person.
    pub async fn register_plugin(
        &self,
        plugin: Arc<dyn HostPlugin>,
        bundled: bool,
    ) -> KernelResult<PluginId> {
        self.inner.plugins.register(plugin, bundled).await
    }

    /// Gives every bundled character a companion, leaving the ones already
    /// here untouched so a person's history is never reset by an update.
    pub async fn bootstrap_bundled_characters(
        &self,
        characters: Vec<BundledCharacter>,
    ) -> KernelResult<Vec<CompanionId>> {
        let mut created = Vec::new();
        for character in characters {
            if self
                .inner
                .store
                .get_companion(&character.id)
                .await?
                .is_some()
            {
                continue;
            }
            let new = NewCompanion {
                id: character.id.clone(),
                avatar_sha256: None,
                profile: character.profile,
                voices_json: "[]".to_owned(),
            };
            self.inner
                .store
                .put_companion(0, &new, &now_iso8601())
                .await?;
            let companion_id = character.id;
            self.inner
                .with_state(|state| state.set_residency(companion_id.clone(), None, 0, false));
            created.push(companion_id);
        }
        Ok(created)
    }

    /// Registers what a client declares and answers the companions it received.
    pub async fn connect_client(&self, hello: ClientHello) -> KernelResult<Vec<CompanionId>> {
        let client_id = hello.client_id.clone();
        let events = self.inner.with_state(|state| state.connect_client(&hello));
        let placed = placed_companions(&events);
        self.persist_residency(&placed, Some(&client_id), false)
            .await;
        self.inner.emit_all(events);
        Ok(placed)
    }

    /// Replaces what a connected client declares, without moving a companion.
    pub async fn update_client(&self, hello: ClientHello) -> KernelResult<()> {
        if self
            .inner
            .with_state(|state| state.roles_of(&hello.client_id))
            .is_empty()
        {
            return Err(KernelError::not_found(format!(
                "{} is not connected",
                hello.client_id
            )));
        }
        let events = self.inner.with_state(|state| state.update_client(&hello));
        self.inner.emit_all(events);
        Ok(())
    }

    /// Forgets a client and frees the companions that were on it.
    pub async fn disconnect_client(&self, client_id: &ClientId) -> KernelResult<()> {
        let freed = self
            .inner
            .with_state(|state| state.companions_on(client_id));
        let events = self
            .inner
            .with_state(|state| state.disconnect_client(client_id));
        self.persist_residency(&freed, None, false).await;
        self.inner.emit_all(events);
        Ok(())
    }

    /// Moves a companion to the presence the person just called it to, and
    /// answers the new presence generation.
    ///
    /// A reply already in flight is not cut short: use
    /// [`Kernel::call_companion_with_handoff`] to also learn how much of it the
    /// new presence must draw.
    pub async fn call_companion(
        &self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<u64> {
        Ok(self
            .call_companion_with_handoff(client_id, companion_id)
            .await?
            .presence_epoch)
    }

    /// Moves a companion and answers the events it emitted, the new presence
    /// generation, and the turn that moved with it when the companion was
    /// mid-reply. The turn keeps running; the new presence clears what it shows
    /// and redraws the buffered text.
    pub async fn call_companion_with_handoff(
        &self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<CompanionCall> {
        let call = self
            .inner
            .with_state(|state| state.call_companion(client_id, companion_id))?;
        self.persist_residency(std::slice::from_ref(companion_id), Some(client_id), false)
            .await;
        self.inner.emit_all(call.events.clone());
        Ok(call)
    }

    /// Puts a companion to rest until it is called again.
    pub async fn dismiss_companion(
        &self,
        client_id: &ClientId,
        companion_id: &CompanionId,
    ) -> KernelResult<u64> {
        let events = self
            .inner
            .with_state(|state| state.dismiss_companion(client_id, companion_id))?;
        self.persist_residency(std::slice::from_ref(companion_id), None, true)
            .await;
        self.inner.emit_all(events);
        Ok(self.inner.with_state(|state| {
            state
                .residency_of(companion_id)
                .map_or(0, |residency| residency.presence_epoch)
        }))
    }

    /// The kernel's events, for the host app to fan out to its clients.
    pub fn subscribe_events(&self) -> broadcast::Receiver<SequencedEvent> {
        self.inner.events.subscribe()
    }

    /// The events a reconnecting client still needs, or the snapshot it must
    /// take instead.
    pub fn resume_or_snapshot(&self, session_id: &str, last_seq: u64) -> EventResume {
        match self
            .inner
            .with_state(|state| state.events_since(session_id, last_seq))
        {
            Some(events) => EventResume::Resumed(events),
            None => EventResume::Snapshot {
                session_id: self.inner.with_state(|state| state.session_id().to_owned()),
            },
        }
    }

    async fn persist_residency(
        &self,
        companions: &[CompanionId],
        client_id: Option<&ClientId>,
        dismissed: bool,
    ) {
        for companion_id in companions {
            if let Err(error) = self
                .inner
                .store
                .set_companion_presence(companion_id, client_id, dismissed, &now_iso8601())
                .await
            {
                // The in-memory state stays authoritative; the row is a mirror.
                tracing::warn!(%error, companion = %companion_id, "the companion presence was not saved");
            }
        }
    }

    /// Every companion, in id order.
    pub async fn list_companions(&self) -> KernelResult<Vec<StoredCompanion>> {
        Ok(self.inner.store.list_companions().await?)
    }

    /// Creates or re-profiles a companion and answers its new revision.
    pub async fn put_companion(
        &self,
        companion: NewCompanion,
        expected_revision: u64,
    ) -> KernelResult<u64> {
        let companion_id = companion.id.clone();
        let revision = self
            .inner
            .store
            .put_companion(expected_revision, &companion, &now_iso8601())
            .await?;
        if expected_revision == 0 {
            self.inner
                .with_state(|state| state.set_residency(companion_id, None, 0, false));
        }
        Ok(revision)
    }

    /// Deletes a companion, its timeline and what only it remembered.
    pub async fn delete_companion(
        &self,
        companion_id: &CompanionId,
        delete_shared_messages: bool,
    ) -> KernelResult<()> {
        self.stop_turn(companion_id).await;
        let _accepting = self.inner.accepting.lock().await;
        // A turn still finishing, and a summary being written, must not write
        // into the data that is about to go: the generation moves first.
        self.inner.bump_erase_generation();
        self.inner
            .store
            .delete_companion(companion_id, delete_shared_messages, &now_iso8601())
            .await?;
        self.inner
            .with_state(|state| state.forget_companion(companion_id));
        let unfinished = self
            .inner
            .plugins
            .run_on_companion_deleted(companion_id, &CancellationToken::new())
            .await;
        if unfinished.is_empty() {
            Ok(())
        } else {
            Err(KernelError::partial_erase(format!(
                "{companion_id} is gone, but these plugins did not confirm: {}",
                plugin_list(&unfinished)
            )))
        }
    }

    /// Every provider connection, in id order.
    pub async fn list_connections(&self) -> KernelResult<Vec<StoredConnection>> {
        list_connections(&self.inner.store).await
    }

    /// Writes one connection, keeping its secret out of the database.
    pub async fn put_connection(
        &self,
        connection: StoredConnection,
        secret: Option<&str>,
        expected_revision: u64,
    ) -> KernelResult<u64> {
        put_connection(
            &self.inner.store,
            &self.inner.secrets,
            &connection,
            secret,
            expected_revision,
        )
        .await
    }

    /// Removes a connection and its secret.
    pub async fn delete_connection(&self, connection_id: &ConnectionId) -> KernelResult<()> {
        delete_connection(&self.inner.store, &self.inner.secrets, connection_id).await
    }

    /// Asks one connection whether it answers.
    pub async fn probe_connection(
        &self,
        connection_id: &ConnectionId,
    ) -> KernelResult<ProviderProbeResult> {
        self.inner.router.probe(connection_id).await
    }

    /// The models one connection offers.
    pub async fn list_provider_models(
        &self,
        connection_id: &ConnectionId,
    ) -> KernelResult<Vec<ProviderModelInfo>> {
        self.inner.router.list_models(connection_id).await
    }

    /// Every model assignment, in record id order.
    pub async fn list_model_assignments(&self) -> KernelResult<Vec<StoredModelAssignment>> {
        list_model_assignments(&self.inner.store).await
    }

    /// Replaces the assignments with exactly these.
    pub async fn put_model_assignments(
        &self,
        assignments: Vec<StoredModelAssignment>,
    ) -> KernelResult<()> {
        put_model_assignments(&self.inner.store, &assignments).await
    }

    /// The daily usage rows in one day range.
    pub async fn query_usage(
        &self,
        from_day: Option<&str>,
        to_day: Option<&str>,
    ) -> KernelResult<Vec<UsageRow>> {
        query_usage(&self.inner.store, from_day, to_day).await
    }

    /// Every plugin and the state the person gave it.
    pub fn list_plugins(&self) -> Vec<PluginView> {
        self.inner.plugins.views()
    }

    /// Applies new plugin settings and the on/off switch.
    pub async fn configure_plugin(
        &self,
        plugin_id: &PluginId,
        config: PluginConfig,
    ) -> KernelResult<()> {
        self.inner
            .plugins
            .configure(
                plugin_id,
                config.settings,
                config.enabled,
                config.approved_tools,
            )
            .await
    }

    /// Runs one `POST /v1/plugins/{id}/action` action.
    pub async fn invoke_plugin_action(
        &self,
        plugin_id: &PluginId,
        action: &str,
        params: Value,
    ) -> KernelResult<Value> {
        self.inner
            .plugins
            .invoke_action(plugin_id, action, params)
            .await
    }

    /// Erases one plugin's own data and tells that plugin about it.
    ///
    /// With no companion, everything the plugin kept goes and it is told so with
    /// `EraseScope::All`. With one, only that companion's conversation data is
    /// announced: the plugin's KV and data directory have no companion column,
    /// so wiping them would erase the other companions' data too.
    pub async fn erase_plugin_data(
        &self,
        plugin_id: &PluginId,
        companion_id: Option<&CompanionId>,
    ) -> KernelResult<()> {
        if !self.inner.plugins.knows(plugin_id) {
            return Err(KernelError::not_found(format!("plugin {plugin_id}")));
        }
        let input = match companion_id {
            Some(companion_id) => ene_plugin_abi::hooks::OnHistoryErasedInput {
                scope: ene_plugin_abi::hooks::EraseScope::Conversation,
                companion_id: Some(companion_id.clone()),
            },
            None => {
                self.inner.plugins.erase_data(plugin_id).await?;
                ene_plugin_abi::hooks::OnHistoryErasedInput {
                    scope: ene_plugin_abi::hooks::EraseScope::All,
                    companion_id: None,
                }
            }
        };
        let unfinished = self
            .inner
            .plugins
            .run_on_history_erased_for(plugin_id, &input, &CancellationToken::new())
            .await;
        if unfinished.is_empty() {
            Ok(())
        } else {
            Err(KernelError::partial_erase(format!(
                "{plugin_id} data is gone, but these plugins did not confirm: {}",
                plugin_list(&unfinished)
            )))
        }
    }

    /// Accepts one stimulus, records the person's words and starts the turns
    /// that answer it.
    ///
    /// Only `user.text` is the person speaking: it is saved as typed, before any
    /// hook, and counts as received once it is saved. Nothing else enters the
    /// history as their words, which could answer a confirmation.
    ///
    /// `images` are the contents of the stimulus's blobs.
    pub async fn submit_stimulus(
        &self,
        client_id: &ClientId,
        mut stimulus: Stimulus,
        images: Vec<ChatImage>,
    ) -> KernelResult<StimulusAccepted> {
        let roles = self.inner.with_state(|state| state.roles_of(client_id));
        self.inner
            .with_state(|state| state.validate_client_stimulus(client_id, &roles, &stimulus))?;
        // Held while this one is accepted, so the same message sent twice at once
        // is still saved once.
        let accepting = self.inner.accepting.lock().await;
        if let Some(utterance_id) = self
            .inner
            .with_state(|state| state.utterance(&stimulus.id).cloned())
        {
            return Ok(StimulusAccepted {
                utterance_id,
                dropped: false,
            });
        }
        let utterance_id = UtteranceId::new_uuid();
        let targets = self.targets(client_id, &stimulus)?;
        let said = if stimulus.kind == StimulusKind::UserText {
            Some(
                self.save_user_words(client_id, &stimulus, &utterance_id, &targets)
                    .await?,
            )
        } else {
            None
        };
        self.inner
            .with_state(|state| state.remember_utterance(&stimulus.id, &utterance_id));
        drop(accepting);
        let cancel = CancellationToken::new();
        if self
            .inner
            .plugins
            .run_on_stimulus(&mut stimulus, &cancel)
            .await
            == OnStimulusOutcome::Drop
        {
            return Ok(StimulusAccepted {
                utterance_id,
                dropped: true,
            });
        }
        if stimulus.urgency >= ene_domain::types::Urgency::Interrupt {
            for companion_id in &targets {
                self.stop_turn(companion_id).await;
            }
        }
        let context = StimulusRecord {
            client_id,
            stimulus: &stimulus,
            utterance_id: &utterance_id,
            said: said.as_ref(),
            // A hook may have dropped the blobs.
            images: if stimulus.blob_ids.is_empty() {
                Vec::new()
            } else {
                images
            },
        };
        for companion_id in targets {
            self.spawn_turn(context.plan(&self.inner, companion_id));
        }
        Ok(StimulusAccepted {
            utterance_id,
            dropped: false,
        })
    }

    /// Writes what the person said into the timeline of everyone present.
    async fn save_user_words(
        &self,
        client_id: &ClientId,
        stimulus: &Stimulus,
        utterance_id: &UtteranceId,
        targets: &[CompanionId],
    ) -> KernelResult<StoredMessage> {
        let message = NewMessage {
            id: MessageId::new_uuid(),
            speaker_kind: SpeakerKind::User,
            companion_id: None,
            speaker_name: prompt::USER_NAME.to_owned(),
            turn_id: None,
            origin_utterance_id: Some(utterance_id.clone()),
            origin_client_id: Some(client_id.clone()),
            input: message_input(stimulus),
            text: stimulus.text.clone().unwrap_or_default(),
            attachments_json: serde_json::to_string(&stimulus.attachments)
                .unwrap_or_else(|_| "[]".to_owned()),
            interrupted: false,
            client_message_id: Some(stimulus.id.clone()),
            internal_tool_json: None,
            created_at: now_iso8601(),
        };
        let witnesses = self.witnesses(client_id, targets);
        Ok(self
            .inner
            .store
            .append_message(&message, &witnesses)
            .await?)
    }

    /// Stops whatever one companion is answering.
    pub async fn stop_turn(&self, companion_id: &CompanionId) {
        self.inner
            .stop_turns(|turn| &turn.companion_id == companion_id);
    }

    /// Stops the turns one client message started.
    pub async fn stop_utterance(&self, client_msg_id: &str) -> KernelResult<()> {
        let utterance_id = self
            .inner
            .with_state(|state| state.utterance(client_msg_id).cloned())
            .ok_or_else(|| KernelError::not_found(format!("message {client_msg_id}")))?;
        self.inner
            .stop_turns(|turn| turn.utterance_id == utterance_id);
        Ok(())
    }

    /// One page of a companion's timeline, or of the person's whole log.
    pub async fn list_history(
        &self,
        companion_id: Option<&CompanionId>,
        before_seq: Option<i64>,
        limit: u32,
    ) -> KernelResult<HistoryPage> {
        Ok(self
            .inner
            .store
            .list_history(companion_id, before_seq, None, limit)
            .await?)
    }

    /// Erases conversation data everywhere, keeping settings and usage.
    pub async fn erase_history(&self, companion_id: Option<&CompanionId>) -> KernelResult<()> {
        match companion_id {
            Some(companion_id) => self.stop_turn(companion_id).await,
            None => {
                self.inner.stop_turns(|_| true);
            }
        }
        let _accepting = self.inner.accepting.lock().await;
        // A compaction already running, and a reply that is still finishing,
        // must not write back the history that was just erased.
        self.inner.bump_erase_generation();
        self.inner
            .store
            .erase_conversation_history(companion_id)
            .await?;
        let unfinished = self
            .inner
            .plugins
            .run_on_history_erased(
                &ene_plugin_abi::hooks::OnHistoryErasedInput {
                    scope: ene_plugin_abi::hooks::EraseScope::Conversation,
                    companion_id: companion_id.cloned(),
                },
                &CancellationToken::new(),
            )
            .await;
        self.inner.emit(KernelEvent::HistoryErased {
            companion_id: companion_id.cloned(),
        });
        if unfinished.is_empty() {
            Ok(())
        } else {
            Err(KernelError::partial_erase(format!(
                "the history is gone, but these plugins did not confirm: {}",
                plugin_list(&unfinished)
            )))
        }
    }

    /// Runs the tool safety pipeline for one frozen call.
    pub async fn evaluate_before_tool(
        &self,
        call: &FrozenCall,
        approval: &ToolApprovalContext,
    ) -> KernelResult<BeforeToolDecision> {
        Ok(self
            .inner
            .plugins
            .run_before_tool(call, approval, &CancellationToken::new())
            .await)
    }

    /// Whether one answer to a confirmation may pass. A `user` confirmation
    /// needs the person's own card answer, or their own words sent after it was
    /// asked.
    pub async fn validate_user_interaction_answer(
        &self,
        request: &InteractionRequest,
        opened_at: &str,
        answer: &InteractionAnswer,
    ) -> KernelResult<()> {
        if request.answerer == Answerer::Companion {
            // The head may absorb what the conversation already authorizes.
            return Ok(());
        }
        match answer {
            InteractionAnswer::Card { choice_id } => {
                let offered = request.choices.is_empty()
                    || request.choices.iter().any(|choice| &choice.id == choice_id);
                if offered {
                    Ok(())
                } else {
                    Err(KernelError::invalid(
                        "choice_id",
                        "the confirmation does not offer that choice",
                    ))
                }
            }
            InteractionAnswer::Message { message_id } => {
                self.check_user_words(opened_at, message_id).await
            }
        }
    }

    /// Confirms the cited message is the person's own, and newer than the
    /// confirmation.
    async fn check_user_words(&self, opened_at: &str, message_id: &MessageId) -> KernelResult<()> {
        let asked = parse_instant(opened_at)?;
        let page = self
            .inner
            .store
            .list_history(None, None, None, EVIDENCE_PAGE)
            .await?;
        let evidence = page
            .messages
            .iter()
            .find(|message| &message.id == message_id)
            .ok_or_else(|| {
                KernelError::forbidden(format!(
                    "{message_id} is not in the recent history, so it cannot be the answer"
                ))
            })?;
        if evidence.speaker_kind != SpeakerKind::User {
            return Err(KernelError::forbidden(
                "only the person's own words may answer this confirmation",
            ));
        }
        let said = parse_instant(&evidence.created_at)?;
        if said <= asked {
            return Err(KernelError::forbidden(
                "that message was sent before the confirmation was asked",
            ));
        }
        Ok(())
    }

    fn targets(&self, client_id: &ClientId, stimulus: &Stimulus) -> KernelResult<Vec<CompanionId>> {
        if let Some(companion_id) = &stimulus.target_companion_id {
            return Ok(vec![companion_id.clone()]);
        }
        let present = self
            .inner
            .with_state(|state| state.companions_on(client_id));
        if present.is_empty() {
            return Err(KernelError::conflict(format!(
                "no companion is present on {client_id}"
            )));
        }
        Ok(present)
    }

    fn witnesses(&self, client_id: &ClientId, targets: &[CompanionId]) -> Vec<CompanionId> {
        let mut witnesses = self
            .inner
            .with_state(|state| state.companions_on(client_id));
        for target in targets {
            if !witnesses.contains(target) {
                witnesses.push(target.clone());
            }
        }
        witnesses
    }

    fn spawn_turn(&self, plan: dialogue::TurnPlan) {
        let turn_id = TurnId::new_uuid();
        let cancel = self
            .inner
            .register_turn(&turn_id, &plan.companion_id, &plan.utterance_id);
        let inner = self.inner.clone();
        tokio::spawn(async move {
            dialogue::run_turn(inner, plan, turn_id, cancel).await;
        });
    }
}

/// What one accepted stimulus is made of, so one plan per answering companion
/// can be fixed from it.
struct StimulusRecord<'a> {
    client_id: &'a ClientId,
    stimulus: &'a Stimulus,
    utterance_id: &'a UtteranceId,
    /// The person's own message, or nothing when something else woke the
    /// companion.
    said: Option<&'a StoredMessage>,
    images: Vec<ChatImage>,
}

impl StimulusRecord<'_> {
    fn plan(&self, inner: &Arc<KernelInner>, companion_id: CompanionId) -> dialogue::TurnPlan {
        let presence_epoch = inner.with_state(|state| {
            state
                .residency_of(&companion_id)
                .map_or(0, |residency| residency.presence_epoch)
        });
        let mut text = self.stimulus.text.clone().unwrap_or_default();
        for file in &self.stimulus.attachments {
            text.push_str(&format!(
                "\n\n（添付ファイル: {}）\n{}",
                file.name, file.content
            ));
        }
        dialogue::TurnPlan {
            companion_id,
            client_id: self.client_id.clone(),
            presence_epoch,
            utterance_id: self.utterance_id.clone(),
            said: self.said.cloned(),
            text: if self.said.is_some() {
                text
            } else {
                format!(
                    "（{:?} の知らせ。ユーザーの発言ではありません）\n{text}",
                    self.stimulus.kind
                )
            },
            images: self.images.clone(),
            local_only: self.stimulus.local_only,
            cause_kind: stimulus_kind_name(self.stimulus.kind).to_owned(),
            cause_label: stimulus_label(self.stimulus),
        }
    }
}

/// How the person's words arrived, when the stimulus declares it.
fn message_input(stimulus: &Stimulus) -> Option<String> {
    stimulus
        .metadata
        .get("input")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The small heading a turn is shown under, when its cause carries one.
fn stimulus_label(stimulus: &Stimulus) -> Option<String> {
    stimulus
        .metadata
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The stored name of one stimulus kind, as the turn record keeps it.
fn stimulus_kind_name(kind: StimulusKind) -> &'static str {
    match kind {
        StimulusKind::UserText => "user.text",
        StimulusKind::PresenceTouch => "presence.touch",
        StimulusKind::PresenceObservation => "presence.observation",
        StimulusKind::PresenceReturned => "presence.returned",
        StimulusKind::NodeEvent => "node.event",
        StimulusKind::TimeIdle => "time.idle",
        StimulusKind::ScheduleDue => "schedule.due",
        StimulusKind::WorkFinished => "work.finished",
        StimulusKind::WorkProgress => "work.progress",
        StimulusKind::WorkAsked => "work.asked",
        StimulusKind::InteractionOpened => "interaction.opened",
        StimulusKind::CompanionRelay => "companion.relay",
        StimulusKind::PluginEvent => "plugin.event",
    }
}

/// The companions a transition placed onto one client.
fn placed_companions(events: &[SequencedEvent]) -> Vec<CompanionId> {
    events
        .iter()
        .filter_map(|event| match &event.event {
            KernelEvent::CompanionPlaced { companion_id, .. } => Some(companion_id.clone()),
            _ => None,
        })
        .collect()
}

fn plugin_list(plugins: &[PluginId]) -> String {
    plugins
        .iter()
        .map(PluginId::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_instant(text: &str) -> KernelResult<jiff::Timestamp> {
    text.parse()
        .map_err(|_| KernelError::invalid("opened_at", format!("{text} is not an ISO instant")))
}

/// Builds one plugin's callback surface without knowing which plugin it is.
struct KernelEnvironment {
    store: CoreStore,
    router: Arc<ModelRouter>,
}

impl HostContextFactory for KernelEnvironment {
    fn context_for(&self, plugin_id: &PluginId) -> Arc<dyn HostContext> {
        Arc::new(KernelHostContext::new(
            self.store.clone(),
            self.router.clone(),
            plugin_id.clone(),
        ))
    }
}
