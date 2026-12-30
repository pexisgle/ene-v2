#![forbid(unsafe_code)]

//! Standard built-in memory Host plugin (`ene.memory`).
//!
//! One crate holds a companion's long-term knowledge: `Growth`, the two user
//! premise memos, `Mind`, episodic memories, `SKILL.md` documents and the
//! work-session `context_memory`. It runs in-process as a [`HostPlugin`] on the
//! [`HostContext`] the host hands it — its own namespaced KV and hybrid search
//! index, the model slots it declares, and its own data directory — and depends
//! on neither the kernel nor `ene-store`.
//!
//! - `before_turn` keeps `Growth` and the premise memos in the cached
//!   `static_prefix` and puts `Mind` and the recalled memories in the per-turn
//!   `dynamic_tail` ([`recall`]). A premise edited mid-conversation is carried
//!   in the tail until the next compaction rebuilds the prefix, so the prompt
//!   prefix cache survives.
//! - `on_compact` extracts memories, `Mind` and premise memos in parallel with
//!   the core summary, one chunk of the range at a time, and runs Slow
//!   Reflection now and then ([`compact`]).
//! - `SKILL.md` documents live on disk, split between the conversation-scoped
//!   ones a companion learns and the ones the person saved ([`skills`]).
//! - `memory.v1` and `skill.v1` give the settings screen its typed pages, and
//!   the `memory`, `skill_manage` and `context_memory` tools give the companion
//!   its own ([`actions`], [`storage`]).

mod actions;
mod compact;
mod recall;
mod skills;
mod storage;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

use ene_domain::id::{CompanionId, PluginId};
use ene_domain::settings::{SettingChoice, SettingField, SettingType};
use ene_domain::types::{LocalizedText, Modality, Risk, ToolDef, ToolExposure};
use ene_plugin_abi::actions::{MEMORY_V1, SKILL_V1, memory_actions, skill_actions};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, ModelSlotDecl, PluginDescriptor};
use ene_plugin_abi::hooks::{
    BeforeTurnInput, OnCompactInput, OnCompanionDeletedInput, OnHistoryErasedInput,
    PromptContribution, ToolCallOutput,
};
use ene_plugin_abi::host::{
    BoxFuture, Extension, HostContext, HostPlugin, HostSlot, PluginToolCall,
};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

/// The plugin id every host, route and `plugin.json` names this plugin by.
pub const PLUGIN_ID: &str = "ene.memory";

/// The setting key naming how far memories are shared between companions.
const SETTING_SHARED_POLICY: &str = "shared_policy";
/// The setting key naming how many memories one turn recalls.
const SETTING_RECALL_LIMIT: &str = "recall_limit";
/// The setting key naming how many compactions pass between Slow Reflections.
const SETTING_SLOW_REFLECTION_INTERVAL: &str = "slow_reflection_interval";
/// The setting key naming how many days pass between Slow Reflections.
const SETTING_SLOW_REFLECTION_DAYS: &str = "slow_reflection_days";

/// The model slot the reflection and Slow Reflection calls use.
pub(crate) const REFLECTION_SLOT: &str = "memory.reflection";
/// The model slot the episodic embeddings use.
pub(crate) const EMBEDDING_SLOT: &str = "memory.embedding";

/// How many memories one turn recalls when the setting names none.
const DEFAULT_RECALL_LIMIT: usize = 6;
/// How many compactions pass between Slow Reflections when the setting names
/// none.
const DEFAULT_SLOW_REFLECTION_INTERVAL: u64 = 10;
/// How many days pass between Slow Reflections when the setting names none.
const DEFAULT_SLOW_REFLECTION_DAYS: u64 = 7;
/// How many recalled memory ids one companion keeps until a compaction settles
/// them, so a long range stays bounded.
const MAX_INJECTED_IDS: usize = 256;

/// How far memories of one host are shared between its companions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SharedPolicy {
    /// Nothing is shared: every memory stays with the companion that made it.
    None,
    /// Only objective facts and news are shared; private memories stay put.
    #[default]
    ObjectiveFacts,
    /// Whatever the reflection judges worth sharing is shared.
    Broad,
}

impl SharedPolicy {
    /// The policy a saved setting value names, falling back to the default.
    fn from_setting(value: Option<&Value>) -> Self {
        match value.and_then(Value::as_str) {
            Some("none") => Self::None,
            Some("broad") => Self::Broad,
            _ => Self::ObjectiveFacts,
        }
    }

    /// Whether anything may be shared at all, with a memory or with a premise
    /// memo: `none` blocks every shared write.
    pub(crate) fn shares(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// The plugin settings one host keeps for this plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    /// How far memories are shared between companions.
    pub(crate) shared_policy: SharedPolicy,
    /// How many memories one dialogue turn recalls.
    pub(crate) recall_limit: usize,
    /// How many compactions pass between Slow Reflections; `0` never runs one
    /// for that reason.
    pub(crate) slow_reflection_interval: u64,
    /// How many days pass between Slow Reflections; `0` never runs one for that
    /// reason.
    pub(crate) slow_reflection_days: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            shared_policy: SharedPolicy::default(),
            recall_limit: DEFAULT_RECALL_LIMIT,
            slow_reflection_interval: DEFAULT_SLOW_REFLECTION_INTERVAL,
            slow_reflection_days: DEFAULT_SLOW_REFLECTION_DAYS,
        }
    }
}

impl Settings {
    /// The settings the host saved, each field falling back to its default.
    fn from_map(saved: &Map<String, Value>) -> Self {
        let default = Self::default();
        let recall_limit = saved
            .get(SETTING_RECALL_LIMIT)
            .and_then(Value::as_u64)
            .map_or(default.recall_limit, |limit| limit.clamp(1, 50) as usize);
        let slow_reflection_interval = saved
            .get(SETTING_SLOW_REFLECTION_INTERVAL)
            .and_then(Value::as_u64)
            .map_or(default.slow_reflection_interval, |interval| {
                interval.min(1_000)
            });
        let slow_reflection_days = saved
            .get(SETTING_SLOW_REFLECTION_DAYS)
            .and_then(Value::as_u64)
            .map_or(default.slow_reflection_days, |days| days.min(365));
        Self {
            shared_policy: SharedPolicy::from_setting(saved.get(SETTING_SHARED_POLICY)),
            recall_limit,
            slow_reflection_interval,
            slow_reflection_days,
        }
    }
}

/// What one companion's prompt snapshot remembers between turns.
///
/// `loaded` says the snapshot was read at least once, so a companion with no
/// `Growth` and no premise memo is not re-read on every turn. The two premise
/// edits are kept apart, so correcting the shared memo and then the companion
/// memo both ride in the tail until the next compaction. `injected_ids`
/// accumulates across turns instead of being overwritten, so a memory recalled
/// two turns ago stays eligible for `used_memory_ids` until a compaction settles
/// it.
#[derive(Clone, Debug, Default)]
pub(crate) struct CompanionState {
    loaded: bool,
    static_prefix: Option<String>,
    pending_shared_delta: Option<String>,
    pending_companion_delta: Option<String>,
    injected_ids: VecDeque<String>,
}

impl CompanionState {
    /// The cached head, when it has been read already.
    pub(crate) fn prefix(&self) -> Option<Option<String>> {
        self.loaded.then(|| self.static_prefix.clone())
    }

    /// Remembers the head read from the store.
    pub(crate) fn store_prefix(&mut self, prefix: Option<String>) {
        self.loaded = true;
        self.static_prefix = prefix;
    }

    /// The premise edits the cached head has not picked up yet, shared memo
    /// first, each already a line of the tail.
    pub(crate) fn pending_deltas(&self) -> Vec<String> {
        [
            self.pending_shared_delta.clone(),
            self.pending_companion_delta.clone(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Records the edit of the shared premise memo the next tail carries.
    pub(crate) fn set_pending_shared(&mut self, delta: Option<String>) {
        self.pending_shared_delta = delta;
    }

    /// Records the edit of this companion's own premise memo.
    pub(crate) fn set_pending_companion(&mut self, delta: Option<String>) {
        self.pending_companion_delta = delta;
    }

    /// Drops both carried premise edits, which a rebuilt head now holds.
    pub(crate) fn clear_pending_deltas(&mut self) {
        self.pending_shared_delta = None;
        self.pending_companion_delta = None;
    }

    /// The memory ids injected since the last compaction of this companion.
    pub(crate) fn injected(&self) -> BTreeSet<String> {
        self.injected_ids.iter().cloned().collect()
    }

    /// Remembers the memories this turn was shown, keeping the newest ones.
    pub(crate) fn add_injected(&mut self, ids: impl IntoIterator<Item = String>) {
        for id in ids {
            if !self.injected_ids.contains(&id) {
                self.injected_ids.push_back(id);
            }
        }
        while self.injected_ids.len() > MAX_INJECTED_IDS {
            self.injected_ids.pop_front();
        }
    }

    /// Forgets the ids a compaction settled, keeping any newer turn's own.
    pub(crate) fn clear_injected(&mut self, settled: &BTreeSet<String>) {
        self.injected_ids.retain(|id| !settled.contains(id));
    }
}

/// Everything the plugin holds between calls: the host surface, the saved
/// settings and the per-companion prompt snapshots.
#[derive(Debug, Default)]
struct PluginState {
    host: HostSlot,
    settings: Settings,
    companions: BTreeMap<CompanionId, CompanionState>,
}

/// The standard built-in memory and mind Host plugin.
///
/// It owns no database and no transport: everything it keeps goes through the
/// [`HostContext`] the host hands [`HostPlugin::initialize`], so turning the
/// plugin off takes all of it out of the prompt at once.
#[derive(Debug, Default)]
pub struct MemoryPlugin {
    state: Mutex<PluginState>,
    /// How many times this plugin's own records were erased. A background hook
    /// that read them before the erase compares this value before writing
    /// anything back, so an in-flight compaction cannot resurrect erased data.
    erase_epoch: AtomicU64,
}

impl MemoryPlugin {
    /// A plugin with no host context yet and the default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// How many erases this plugin has answered.
    pub(crate) fn erase_epoch(&self) -> u64 {
        self.erase_epoch.load(Ordering::SeqCst)
    }

    /// Records that the records a background hook may still hold are gone.
    pub(crate) fn mark_erased(&self) {
        self.erase_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// The host callback surface this plugin was started with.
    pub(crate) fn context(&self) -> anyhow::Result<std::sync::Arc<dyn HostContext>> {
        self.state.lock().host.get()
    }

    /// The settings the host saved for this plugin.
    pub(crate) fn settings(&self) -> Settings {
        self.state.lock().settings
    }

    /// What the plugin remembers about one companion between turns.
    pub(crate) fn companion_state(&self, companion: &CompanionId) -> CompanionState {
        self.state
            .lock()
            .companions
            .get(companion)
            .cloned()
            .unwrap_or_default()
    }

    /// Changes what the plugin remembers about one companion.
    pub(crate) fn update_companion(
        &self,
        companion: &CompanionId,
        change: impl FnOnce(&mut CompanionState),
    ) {
        let mut state = self.state.lock();
        change(state.companions.entry(companion.clone()).or_default());
    }

    /// Changes what the plugin remembers about every companion it has seen.
    pub(crate) fn update_every_companion(&self, change: impl Fn(&mut CompanionState)) {
        let mut state = self.state.lock();
        for companion in state.companions.values_mut() {
            change(companion);
        }
    }

    /// Forgets everything about one companion.
    pub(crate) fn forget_companion(&self, companion: &CompanionId) {
        self.state.lock().companions.remove(companion);
    }

    /// Forgets every companion's prompt snapshot.
    pub(crate) fn forget_every_companion(&self) {
        self.state.lock().companions.clear();
    }
}

impl HostPlugin for MemoryPlugin {
    fn descriptor(&self) -> PluginDescriptor {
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

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }

    fn initialize(
        &self,
        context: std::sync::Arc<dyn HostContext>,
        settings: Map<String, Value>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        let mut state = self.state.lock();
        state.host.set(context);
        state.settings = Settings::from_map(&settings);
        state.companions.clear();
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        let mut state = self.state.lock();
        state.host.clear();
        state.companions.clear();
        Box::pin(async { Ok(()) })
    }
}

impl Extension for MemoryPlugin {
    fn before_turn(
        &self,
        input: BeforeTurnInput,
    ) -> BoxFuture<'_, anyhow::Result<PromptContribution>> {
        Box::pin(recall::before_turn(self, input))
    }

    fn on_compact(&self, input: OnCompactInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(compact::on_compact(self, input))
    }

    fn on_history_erased(&self, input: OnHistoryErasedInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(storage::on_history_erased(self, input))
    }

    fn on_companion_deleted(
        &self,
        input: OnCompanionDeletedInput,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(storage::on_companion_deleted(self, input))
    }

    fn call_tool(&self, call: PluginToolCall) -> BoxFuture<'_, anyhow::Result<ToolCallOutput>> {
        Box::pin(actions::call_tool(self, call))
    }

    fn invoke_action(&self, action: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        let action = action.to_owned();
        Box::pin(async move { actions::invoke_action(self, &action, params).await })
    }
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
fn label(ja: &str, en: &str) -> LocalizedText {
    LocalizedText::ja_en(ja, en)
}

/// The settings the settings screen renders, each with its default.
fn setting_fields() -> Vec<SettingField> {
    vec![
        shared_policy_field(),
        recall_limit_field(),
        slow_reflection_interval_field(),
        slow_reflection_days_field(),
    ]
}

/// How far companions on one host share their memories.
fn shared_policy_field() -> SettingField {
    SettingField::new(
        SETTING_SHARED_POLICY,
        SettingType::Choice,
        label("共有の基準", "Sharing"),
    )
    .with_description(label(
        "同じホストに暮らすコンパニオン同士で、どこまで記憶を共有するか。",
        "How far companions on this host share what they remember.",
    ))
    .with_choices(vec![
        SettingChoice {
            value: "objective_facts".to_owned(),
            label: label("客観的な事実だけ", "Objective facts only"),
            description: Some(label(
                "近況や客観的な事実だけを共有し、個人的な思い出は共有しません。",
                "Only news and objective facts are shared; private memories stay put.",
            )),
        },
        SettingChoice {
            value: "none".to_owned(),
            label: label("共有しない", "Do not share"),
            description: Some(label(
                "どの思い出も、作ったコンパニオンのそばにとどめます。",
                "Every memory stays with the companion that made it.",
            )),
        },
        SettingChoice {
            value: "broad".to_owned(),
            label: label("広く共有する", "Share broadly"),
            description: Some(label(
                "共有してよさそうなことは、広めにコンパニオン同士で分け合います。",
                "Whatever seems worth sharing is shared across companions.",
            )),
        },
    ])
    .with_default(json!("objective_facts"))
}

/// How many memories one turn recalls.
fn recall_limit_field() -> SettingField {
    SettingField::new(
        SETTING_RECALL_LIMIT,
        SettingType::Number,
        label("一度に思い出す数", "Memories per turn"),
    )
    .with_description(label(
        "ひとつの返事で、話題に合う思い出をいくつまで自然に思い出すか。",
        "How many fitting memories one answer brings back.",
    ))
    .with_default(json!(DEFAULT_RECALL_LIMIT))
}

/// How many compactions pass between Slow Reflections.
fn slow_reflection_interval_field() -> SettingField {
    SettingField::new(
        SETTING_SLOW_REFLECTION_INTERVAL,
        SettingType::Number,
        label("長期熟成の間隔（整理の回数）", "Slow reflection (compactions)"),
    )
    .with_description(label(
        "会話の整理を何回行うごとに、繰り返された傾向を長期熟成で書き留めるか。0 で回数では行いません。",
        "After how many compactions repeated tendencies are distilled. 0 never runs it by count.",
    ))
    .with_default(json!(DEFAULT_SLOW_REFLECTION_INTERVAL))
}

/// How many days pass between Slow Reflections.
fn slow_reflection_days_field() -> SettingField {
    SettingField::new(
        SETTING_SLOW_REFLECTION_DAYS,
        SettingType::Number,
        label("長期熟成の間隔（日数）", "Slow reflection (days)"),
    )
    .with_description(label(
        "最後に長期熟成が済んでから何日たったら、次を行うか。0 で日数では行いません。",
        "After how many days since the last slow reflection it runs again. 0 never runs it by days.",
    ))
    .with_default(json!(DEFAULT_SLOW_REFLECTION_DAYS))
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
        subscription(HookEvent::BeforeTurn, 5_000),
        subscription(HookEvent::OnCompact, 180_000),
        subscription(HookEvent::OnHistoryErased, 10_000),
        subscription(HookEvent::OnCompanionDeleted, 10_000),
    ]
}

/// One advisory hook subscription with a `timeout_ms`.
fn subscription(event: HookEvent, timeout_ms: u32) -> HookSubscription {
    HookSubscription {
        event,
        kinds: Vec::new(),
        critical: false,
        priority: 100,
        timeout_ms,
    }
}

/// The tools the plugin offers: one pinned to the head, two to the hands.
fn tools() -> Vec<ToolDef> {
    vec![memory_tool(), skill_manage_tool(), context_memory_tool()]
}

/// The dialogue head's memory tool. It acts for the calling companion only,
/// never for the one its arguments name.
fn memory_tool() -> ToolDef {
    ToolDef {
        name: "memory".to_owned(),
        title: label("記憶", "Memory"),
        description: "覚えておいてほしいこと、思い出したいこと、呼び方などの前提の訂正、\
                      大切さの変更を、この場でそのまま反映します。"
            .to_owned(),
        input_schema: json!({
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
        exposure: ToolExposure::HeadPinned,
        risk: Risk::Mutating,
        annotations: None,
        command: false,
        external_io: false,
        timeout_ms: Some(3_000),
        subjects: Vec::new(),
        immediate: true,
    }
}

/// The hands' `SKILL.md` tool.
fn skill_manage_tool() -> ToolDef {
    ToolDef {
        name: "skill_manage".to_owned(),
        title: label("スキルの手順書", "Skill notes"),
        description: "何度も使える手順や作業先に固有の前提を、`SKILL.md` として残します。\
                      頭の会話には自動で入らないので、作業で得た知識だけを置けます。"
            .to_owned(),
        input_schema: json!({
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
        exposure: ToolExposure::Work,
        risk: Risk::Mutating,
        annotations: None,
        command: false,
        external_io: false,
        timeout_ms: None,
        subjects: Vec::new(),
        immediate: false,
    }
}

/// The hands' environment memo tool.
fn context_memory_tool() -> ToolDef {
    ToolDef {
        name: "context_memory".to_owned(),
        title: label("作業先の環境メモ", "Work context notes"),
        description:
            "作業フォルダーや `Node` に固有の前提を、約 2,000 文字の範囲で整理して残します。\
                      頭の会話には混ざりません。"
                .to_owned(),
        input_schema: json!({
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
        exposure: ToolExposure::Work,
        risk: Risk::Mutating,
        annotations: None,
        command: false,
        external_io: false,
        timeout_ms: None,
        subjects: Vec::new(),
        immediate: false,
    }
}
