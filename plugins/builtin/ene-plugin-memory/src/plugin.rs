//! The memory Host plugin itself: the [`HostPlugin`] factory, the
//! [`MemorySession`] it starts, the [`Extension`] surface the host drives, and
//! the descriptor that declares its settings, model slots, action sets, hooks
//! and tools.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use ene_domain::id::{CompanionId, PluginId};
use ene_domain::types::{LocalizedText, Modality, Risk, ToolDef, ToolExposure};
use ene_plugin_abi::actions::{MEMORY_V1, SKILL_V1, memory_actions, skill_actions};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, ModelSlotDecl, PluginDescriptor};
use ene_plugin_abi::hooks::{
    BeforeTurnInput, OnCompactInput, OnCompanionDeletedInput, OnHistoryErasedInput,
    PromptContribution, ToolCallOutput,
};
use ene_plugin_abi::host::{
    ActionRpcError, Extension, HostContext, HostPlugin, PluginToolCall, RpcError, SessionExports,
};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::settings::{Settings, setting_fields};
use crate::storage::{self, Premise};
use crate::{EMBEDDING_SLOT, PLUGIN_ID, REFLECTION_SLOT};
use crate::{actions, compact, recall};

/// How many recalled memory ids one companion keeps until a compaction settles
/// them, so a long range stays bounded.
const MAX_INJECTED_IDS: usize = 256;

/// What one companion's prompt snapshot remembers between turns.
///
/// `prefix` is `None` until the cached head is read. The premise edits that head
/// has not picked up yet are kept per memo, so correcting the shared memo and
/// then the companion memo both ride in the tail. `injected` accumulates across
/// turns instead of being overwritten, so a memory recalled two turns ago stays
/// eligible for `used_memory_ids` until a compaction settles it.
#[derive(Clone, Debug, Default)]
pub(crate) struct CompanionState {
    prefix: Option<Option<String>>,
    pending: BTreeMap<Premise, String>,
    injected: VecDeque<String>,
}

impl CompanionState {
    /// The cached head, when it has been read already.
    pub(crate) fn prefix(&self) -> Option<Option<String>> {
        self.prefix.clone()
    }

    /// Remembers the head read from the store.
    pub(crate) fn store_prefix(&mut self, head: Option<String>) {
        self.prefix = Some(head);
    }

    /// The premise edits the cached head has not picked up yet, each already a
    /// line of the tail.
    pub(crate) fn pending_lines(&self) -> Vec<String> {
        self.pending
            .iter()
            .map(|(premise, text)| pending_line(premise.label(), text))
            .collect()
    }

    /// Records the edit of one premise memo the next tail carries.
    pub(crate) fn set_pending(&mut self, premise: Premise, text: &str) {
        self.pending.insert(premise, text.to_owned());
    }

    /// Drops the carried premise edits, which a rebuilt head now holds.
    pub(crate) fn clear_pending(&mut self) {
        self.pending.clear();
    }

    /// The memory ids injected since the last compaction of this companion.
    pub(crate) fn injected(&self) -> BTreeSet<String> {
        self.injected.iter().cloned().collect()
    }

    /// Remembers the memories this turn was shown, keeping the newest ones.
    pub(crate) fn add_injected(&mut self, ids: impl IntoIterator<Item = String>) {
        for id in ids {
            if !self.injected.contains(&id) {
                self.injected.push_back(id);
            }
        }
        while self.injected.len() > MAX_INJECTED_IDS {
            self.injected.pop_front();
        }
    }

    /// Forgets the ids a compaction settled, keeping any newer turn's own.
    pub(crate) fn clear_injected(&mut self, settled: &BTreeSet<String>) {
        self.injected.retain(|id| !settled.contains(id));
    }
}

/// The standard built-in memory and mind Host plugin.
///
/// A thin factory: it declares itself once and starts a fresh [`MemorySession`]
/// every time the host enables it or changes its settings. It owns no database
/// and no transport — everything a session keeps goes through the [`HostContext`]
/// the host hands it, so turning the plugin off takes all of it out of the
/// prompt at once.
#[derive(Debug, Default)]
pub struct MemoryPlugin;

impl MemoryPlugin {
    /// A plugin that starts sessions with the settings the host saves.
    pub fn new() -> Self {
        Self
    }

    /// The declaration the host registers at startup: the settings, model
    /// slots, action sets, hooks and tools this plugin offers.
    pub fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    /// Starts one session around `host` with `settings`, the same way
    /// [`HostPlugin::start`] does, so a test drives the session itself instead
    /// of the wire.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the host hands the settings map by value and the session keeps what it decodes from it"
    )]
    #[must_use]
    pub fn start_session(&self, host: HostContext, settings: Map<String, Value>) -> MemorySession {
        MemorySession::new(host, Settings::from_map(&settings))
    }
}

impl HostPlugin for MemoryPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn start(
        &self,
        context: HostContext,
        settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        let session = self.start_session(context, settings);
        std::future::ready(Ok(SessionExports::new().extension(Arc::new(session))))
    }
}

/// One started session: the host surface it reaches, the settings it was
/// started with, and the per-companion prompt snapshots it remembers between
/// calls. Nothing else holds the [`HostContext`], so a session that ends takes
/// its reach into the host with it.
#[derive(Debug)]
pub struct MemorySession {
    host: HostContext,
    settings: Settings,
    companions: Mutex<BTreeMap<CompanionId, CompanionState>>,
    /// How many times this session's own records were erased. An erase and a
    /// compaction's writes each hold it to the end, so a compaction that read
    /// the records before an erase never writes any of them back.
    pub(crate) erasures: tokio::sync::Mutex<u64>,
}

impl MemorySession {
    /// A session around `host` with `settings`.
    fn new(host: HostContext, settings: Settings) -> Self {
        Self {
            host,
            settings,
            companions: Mutex::new(BTreeMap::new()),
            erasures: tokio::sync::Mutex::new(0),
        }
    }

    /// The host callback surface this session was started with.
    pub(crate) fn host(&self) -> &HostContext {
        &self.host
    }

    /// The settings the host saved for this plugin.
    pub(crate) fn settings(&self) -> Settings {
        self.settings
    }

    /// What the session remembers about one companion between turns.
    pub(crate) fn companion_state(&self, companion: &CompanionId) -> CompanionState {
        self.companions
            .lock()
            .get(companion)
            .cloned()
            .unwrap_or_default()
    }

    /// Changes what the session remembers about one companion.
    pub(crate) fn update_companion(
        &self,
        companion: &CompanionId,
        change: impl FnOnce(&mut CompanionState),
    ) {
        let mut companions = self.companions.lock();
        change(companions.entry(companion.clone()).or_default());
    }

    /// Changes what the session remembers about every companion it has seen.
    pub(crate) fn update_every_companion(&self, change: impl Fn(&mut CompanionState)) {
        let mut companions = self.companions.lock();
        for companion in companions.values_mut() {
            change(companion);
        }
    }

    /// Carries a premise memo's new text in every prompt's tail until that
    /// companion's own compaction rebuilds the head from the record.
    pub(crate) fn carry_premise(&self, premise: &Premise, text: &str) {
        match premise {
            Premise::Shared => {
                self.update_every_companion(|state| state.set_pending(Premise::Shared, text));
            }
            Premise::Companion(companion) => self.update_companion(companion, |state| {
                state.set_pending(premise.clone(), text);
            }),
        }
    }

    /// Forgets everything about one companion.
    pub(crate) fn forget_companion(&self, companion: &CompanionId) {
        self.companions.lock().remove(companion);
    }

    /// Forgets every companion's prompt snapshot.
    pub(crate) fn forget_every_companion(&self) {
        self.companions.lock().clear();
    }
}

impl Extension for MemorySession {
    async fn before_turn(&self, input: BeforeTurnInput) -> Result<PromptContribution, RpcError> {
        Ok(recall::before_turn(self, input).await?)
    }

    async fn on_compact(&self, input: OnCompactInput) -> Result<(), RpcError> {
        Ok(compact::on_compact(self, input).await?)
    }

    async fn on_history_erased(&self, input: OnHistoryErasedInput) -> Result<(), RpcError> {
        Ok(storage::on_history_erased(self, input).await?)
    }

    async fn on_companion_deleted(&self, input: OnCompanionDeletedInput) -> Result<(), RpcError> {
        Ok(storage::on_companion_deleted(self, input).await?)
    }

    async fn call_tool(&self, call: PluginToolCall) -> Result<ToolCallOutput, RpcError> {
        Ok(actions::call_tool(self, call).await?)
    }

    async fn invoke_action(&self, action: String, params: Value) -> Result<Value, ActionRpcError> {
        Ok(actions::invoke_action(self, &action, params).await?)
    }
}

/// The single declaration the host registers at startup.
fn descriptor() -> PluginDescriptor {
    let mut descriptor = PluginDescriptor::new(
        PluginId::from(PLUGIN_ID),
        LocalizedText::ja_en("記憶と心", "Memory and mind"),
        env!("CARGO_PKG_VERSION"),
        LocalizedText::ja_en(
            "成長・前提メモ・心・思い出・スキル手順書を、コンパニオンごとに覚えておきます。",
            "Keeps growth, premise memos, mind, memories and skill notes for each companion.",
        ),
    );
    descriptor.settings = setting_fields();
    descriptor.model_slots = model_slots();
    descriptor.action_sets = action_sets();
    descriptor.hooks = hook_subscriptions();
    descriptor.tools = tools();
    descriptor.stores_conversation_data = true;
    descriptor.stimulus_sources = false;
    descriptor
}

/// The line the tail carries for a premise memo the cached head has not picked
/// up yet, since the head may not change before the next compaction.
pub(crate) fn pending_line(label: &str, text: &str) -> String {
    if text.trim().is_empty() {
        format!("- {label}: （空にしました）\n")
    } else {
        format!("- {label}: {}\n", text.trim())
    }
}

/// One label the settings screen shows in both languages.
pub(crate) fn label(ja: &str, en: &str) -> LocalizedText {
    LocalizedText::ja_en(ja, en)
}

/// The two model uses the plugin declares.
fn model_slots() -> Vec<ModelSlotDecl> {
    vec![
        ModelSlotDecl {
            id: REFLECTION_SLOT.to_owned(),
            modality: Modality::Language,
            fallback: Some("language".to_owned()),
            companion_overridable: true,
        },
        ModelSlotDecl {
            id: EMBEDDING_SLOT.to_owned(),
            modality: Modality::Embedding,
            fallback: Some("embedding".to_owned()),
            companion_overridable: false,
        },
    ]
}

/// The standard action sets the settings screen renders from this plugin.
fn action_sets() -> BTreeMap<String, Vec<String>> {
    let memory = vec![
        memory_actions::LIST.to_owned(),
        memory_actions::UPDATE.to_owned(),
        memory_actions::DELETE.to_owned(),
        memory_actions::MIND_GET.to_owned(),
        memory_actions::MIND_UPDATE.to_owned(),
    ];
    let skills = vec![
        skill_actions::LIST.to_owned(),
        skill_actions::GET.to_owned(),
        skill_actions::SAVE.to_owned(),
        skill_actions::DELETE.to_owned(),
    ];
    BTreeMap::from([
        (MEMORY_V1.to_owned(), memory),
        (SKILL_V1.to_owned(), skills),
    ])
}

/// The hooks the plugin subscribes to: none of them is allowed to stop a turn,
/// so a stopped plugin only leaves the prompt without memories.
///
/// `on_compact` gets three minutes: one or two reflection calls over a 6,000
/// character chunk on a local model take far longer than a dialogue turn, and a
/// hook cancelled at its limit leaves the host offering the same chunk for ever.
fn hook_subscriptions() -> Vec<HookSubscription> {
    vec![
        HookSubscription::advisory(HookEvent::BeforeTurn, 5_000),
        HookSubscription::advisory(HookEvent::OnCompact, 180_000),
        HookSubscription::advisory(HookEvent::OnHistoryErased, 10_000),
        HookSubscription::advisory(HookEvent::OnCompanionDeleted, 10_000),
    ]
}

/// The tools the plugin offers: one pinned to the head, two to the hands.
fn tools() -> Vec<ToolDef> {
    let mut memory = tool(
        "memory",
        label("記憶", "Memory"),
        "覚えておいてほしいこと、思い出したいこと、呼び方などの前提の訂正、\
         大切さの変更を、この場でそのまま反映します。",
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["remember", "search", "update_premise", "set_importance"],
                    "description": "remember は覚える、search は思い出す、update_premise は前提メモの訂正、\
                                    set_importance は大切さの変更です。"
                },
                "text": { "type": "string", "description": "覚えておく内容、または新しい前提メモの全体。" },
                "scope": {
                    "type": "string",
                    "enum": ["companion", "shared"],
                    "description": "`companion` はこの子だけの思い出、`shared` は同じホストの仲間とも分け合う事実。"
                },
                "importance": {
                    "type": "number",
                    "minimum": 0,
                    "maximum": 9,
                    "description": "0 は忘れる、2〜9 は思い出す対象、大きいほど残りやすい。"
                },
                "memory_id": { "type": "string", "description": "大切さを変える思い出の id。" },
                "query": { "type": "string", "description": "思い出したい話題。" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 20 }
            },
            "required": ["action"]
        }),
        ToolExposure::HeadPinned,
    );
    memory.timeout_ms = Some(3_000);
    memory.immediate = true;
    vec![
        memory,
        tool(
            "skill_manage",
            label("スキルの手順書", "Skill notes"),
            "何度も使える手順や作業先に固有の前提を、`SKILL.md` として残します。\
             頭の会話には自動で入らないので、作業で得た知識だけを置けます。",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["create", "patch", "delete", "read"],
                        "description": "create は新規作成、patch は差分更新、delete は削除、read は本文の読み出し。"
                    },
                    "name": { "type": "string", "description": "手順書の名前（英数字と `-` `_`）。" },
                    "description": { "type": "string", "description": "一覧に出す一行の概要。" },
                    "context": { "type": "string", "description": "作業先や `Node` に紐づける場合の名前。" },
                    "body": { "type": "string", "description": "手順書の本文（Markdown）。" },
                    "old_text": { "type": "string", "description": "patch で置き換える今の文。" },
                    "new_text": { "type": "string", "description": "patch で置き換えたあとの文。" }
                },
                "required": ["action", "name"]
            }),
            ToolExposure::Work,
        ),
        tool(
            "context_memory",
            label("作業先の環境メモ", "Work context notes"),
            "作業フォルダーや `Node` に固有の前提を、約 2,000 文字の範囲で整理して残します。\
             頭の会話には混ざりません。",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["get", "add", "replace", "remove"],
                        "description": "get は読み出し、add は追記、replace は置き換え、remove は削除。"
                    },
                    "scope": { "type": "string", "description": "作業先の名前。省略すると既定の枠。" },
                    "text": { "type": "string", "description": "add で追記する文。" },
                    "old_text": { "type": "string", "description": "replace と remove で対象にする今の文。" },
                    "new_text": { "type": "string", "description": "replace で置き換えたあとの文。" }
                },
                "required": ["action"]
            }),
            ToolExposure::Work,
        ),
    ]
}

/// One mutating tool definition, exposed to the side of the prompt it belongs to.
fn tool(
    name: &str,
    title: LocalizedText,
    description: &str,
    input_schema: Value,
    exposure: ToolExposure,
) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        title,
        description: description.to_owned(),
        input_schema,
        exposure,
        risk: Risk::Mutating,
        annotations: None,
        command: false,
        external_io: false,
        timeout_ms: None,
        subjects: Vec::new(),
        immediate: false,
    }
}
