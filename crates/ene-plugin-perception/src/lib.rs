#![forbid(unsafe_code)]

//! The built-in perception Host plugin (`ene.perception`): advisory watch and
//! event screening for proactive stimuli.
//!
//! One `on_stimulus` hook covers screen observations, node events and time
//! passage, in one linear path: mask the text and drop a blocked app, check the
//! companion's own frequency rules, ask the triage model, then spend the budget
//! only for a stimulus certain to reach the head.
//!
//! The person's own words and touch only set the unanswered streak back, and
//! every kind this plugin does not screen passes untouched. A `local_only`
//! observation fails closed on a summary a triage actually answered; a quiet hour
//! sends a gesture instead of speech. The hook is `critical: false`: a failure
//! inside it must never take the attention layer down, and what it stores are
//! times and counts, never conversation data.

mod budget;
mod mask;
mod throttle;
mod triage;

use std::sync::Arc;
use std::time::Duration;

use ene_domain::id::{CompanionId, PluginId};
use ene_domain::safety::{Stimulus, StimulusKind, StimulusPatch};
use ene_domain::settings::{SettingChoice, SettingField, SettingType};
use ene_domain::types::{LocalizedText, Modality};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, ModelSlotDecl, PluginDescriptor};
use ene_plugin_abi::hooks::{OnCompanionDeletedInput, OnStimulusInput, OnStimulusOutput};
use ene_plugin_abi::host::{BoxFuture, Extension, HostContext, HostPlugin, HostSlot};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use parking_lot::{Mutex, RwLock};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use mask::Mask;
use throttle::{Budgets, Frequency, Limits, is_quiet_hour, text_hash};
use triage::Verdict;

/// The plugin id this crate declares.
const PLUGIN_ID: &str = "ene.perception";

/// The kinds the `on_stimulus` hook subscribes to: the person's own words and
/// touch, read only to set the unanswered streak back, then the screened ones.
const KINDS: [StimulusKind; 5] = [
    StimulusKind::UserText,
    StimulusKind::PresenceTouch,
    StimulusKind::PresenceObservation,
    StimulusKind::NodeEvent,
    StimulusKind::TimeIdle,
];

/// The built-in perception plugin: privacy masking, frequency control and
/// lightweight triage for proactive stimuli.
pub struct PerceptionPlugin {
    config: RwLock<Arc<Config>>,
    budgets: Mutex<Budgets>,
    context: HostSlot,
    /// The clock the frequency rules read.
    clock: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

/// What one `initialize` resolved: the settings and the mask they compile to, so
/// every stimulus reads one snapshot.
#[derive(Default)]
struct Config {
    settings: Settings,
    mask: Mask,
}

/// The plugin's saved settings: the host-wide values, and one row per companion
/// that keeps its own. Every field is optional, so an unset one follows the tier
/// or the host-wide value.
#[derive(Default)]
struct Settings {
    companion_id: Option<String>,
    frequency: Option<Frequency>,
    min_interval_minutes: Option<u32>,
    daily_limit: Option<u32>,
    quiet_hours_start: Option<u8>,
    quiet_hours_end: Option<u8>,
    triage_enabled: Option<bool>,
    companions: Vec<Settings>,
    masked_patterns: Vec<String>,
    blocked_apps: Vec<String>,
}

impl Default for PerceptionPlugin {
    fn default() -> Self {
        Self {
            config: RwLock::new(Arc::new(Config::default())),
            budgets: Mutex::new(Budgets::default()),
            context: HostSlot::new(),
            clock: Arc::new(Timestamp::now),
        }
    }
}

impl std::fmt::Debug for PerceptionPlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PerceptionPlugin")
    }
}

impl PerceptionPlugin {
    /// A plugin with the default settings and the real clock.
    pub fn new() -> Self {
        Self::default()
    }

    /// The same plugin reading `clock` instead of the system time, so a test can
    /// hold the watch at one instant and move it on.
    pub fn with_clock(clock: impl Fn() -> Timestamp + Send + Sync + 'static) -> Self {
        Self {
            clock: Arc::new(clock),
            ..Self::default()
        }
    }

    fn now(&self) -> Timestamp {
        (self.clock)()
    }

    /// The host's IANA timezone, falling back to UTC when it is unknown.
    async fn host_timezone(&self) -> TimeZone {
        let name = match self.context.get() {
            Ok(context) => context
                .host_timezone()
                .await
                .unwrap_or_else(|_| "UTC".to_owned()),
            Err(_) => "UTC".to_owned(),
        };
        match TimeZone::get(&name) {
            Ok(zone) => zone,
            Err(error) => {
                tracing::warn!(%error, %name, "unknown host timezone; reading quiet hours in UTC");
                TimeZone::UTC
            }
        }
    }

    /// Screens one stimulus, in the one order that keeps a dropped stimulus from
    /// costing the companion anything.
    async fn screen(&self, stimulus: &Stimulus) -> OnStimulusOutput {
        let kind = stimulus.kind;
        let companion = stimulus.target_companion_id.as_ref();
        match kind {
            StimulusKind::UserText | StimulusKind::PresenceTouch => {
                let changed = self.budgets.lock().reset_unanswered(companion);
                for key in changed {
                    self.persist(key.as_ref()).await;
                }
                return OnStimulusOutput::Continue;
            }
            _ if !KINDS.contains(&kind) => return OnStimulusOutput::Continue,
            _ => {}
        }
        let config = self.config.read().clone();
        let original = stimulus.text.as_deref().unwrap_or_default();
        let app = stimulus.metadata.get("app").and_then(Value::as_str);
        if config.mask.is_blocked(app, original) {
            return OnStimulusOutput::Drop;
        }
        let mut patch = StimulusPatch::default();
        if let Some(masked) = config.mask.mask_text(original) {
            patch.text = Some(masked);
        }
        let text = patch.text.as_deref().unwrap_or(original);
        // A tier of `off` asks for no proactive stimulus at all, whatever
        // interval or cap a setting names.
        let Some(limits) = config.settings.limits(companion) else {
            return OnStimulusOutput::Drop;
        };
        let now = self.now();
        let zoned = now.to_zoned_datetime(self.host_timezone().await);
        let date = zoned.date().to_string();
        let quiet = is_quiet_hour(zoned.hour(), limits.quiet_start, limits.quiet_end);
        // `time.idle` only ever asks for speech, which a quiet hour silences.
        if quiet && kind == StimulusKind::TimeIdle {
            return OnStimulusOutput::Drop;
        }
        // The budget is only read here: nothing spends it before the stimulus is
        // certain to reach the head, so noise costs the companion nothing.
        if !self.budgets.lock().due(&limits, companion, &date, &now) {
            return OnStimulusOutput::Drop;
        }
        let mut summary = None;
        // Only an observation or a node event is triaged, and an identical repeat
        // of the text this companion last sent is dropped before any model call.
        if kind != StimulusKind::TimeIdle && config.settings.triage_enabled != Some(false) {
            if self.budgets.lock().repeat(companion, text_hash(text), &now) {
                return OnStimulusOutput::Drop;
            }
            if let Ok(context) = self.context.get() {
                match triage::ask(&context, stimulus, text).await {
                    Verdict::Drop => return OnStimulusOutput::Drop,
                    Verdict::Summarize(gist) => summary = Some(gist),
                    Verdict::Pass => {}
                }
            }
        }
        if stimulus.local_only {
            // Fail closed: only a summary a triage actually answered may carry a
            // local-only stimulus, never its raw screen or its images.
            if summary.is_none() {
                return OnStimulusOutput::Drop;
            }
            patch.drop_blobs = true;
        }
        if let Some(summary) = summary {
            patch.text = Some(summary);
        }
        if quiet {
            patch
                .metadata
                .insert("gesture_only".to_owned(), Value::Bool(true));
        }
        // The spend is the last word: a stimulus a concurrent one overtook costs
        // the companion nothing.
        if !self.budgets.lock().spend(&limits, companion, &date, &now) {
            return OnStimulusOutput::Drop;
        }
        self.persist(companion).await;
        finish(patch)
    }

    /// Saves one companion's budget. A store that cannot answer is logged and
    /// swallowed: it must never block or fail the hook.
    async fn persist(&self, companion: Option<&CompanionId>) {
        let record = self.budgets.lock().record(companion).cloned();
        let (Some(record), Ok(context)) = (record, self.context.get()) else {
            return;
        };
        if let Err(error) = budget::save(&context, companion, &record).await {
            tracing::warn!(%error, "ene.perception could not save a pass budget");
        }
    }
}

impl HostPlugin for PerceptionPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn extension(&self) -> Option<&dyn Extension> {
        Some(self)
    }

    fn initialize(
        &self,
        context: Arc<dyn HostContext>,
        settings: Map<String, Value>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let settings = Settings::decode(&settings);
            let mask = Mask::new(&settings.masked_patterns, &settings.blocked_apps);
            *self.config.write() = Arc::new(Config { settings, mask });
            *self.budgets.lock() = Budgets::restored(budget::load_all(&context).await);
            self.context.set(context);
            Ok(())
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        self.context.clear();
        Box::pin(async { Ok(()) })
    }
}

impl Extension for PerceptionPlugin {
    fn on_stimulus(
        &self,
        input: OnStimulusInput,
    ) -> BoxFuture<'_, anyhow::Result<OnStimulusOutput>> {
        Box::pin(async move { Ok(self.screen(&input.stimulus).await) })
    }

    fn on_companion_deleted(
        &self,
        input: OnCompanionDeletedInput,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let companion = input.companion_id;
            self.budgets.lock().forget(&companion);
            let Ok(context) = self.context.get() else {
                return Ok(());
            };
            if let Err(error) = budget::delete(&context, &companion).await {
                tracing::warn!(%error, "ene.perception could not delete a saved budget");
            }
            Ok(())
        })
    }
}

impl Settings {
    /// The saved settings: a value of the wrong shape or range is ignored, so one
    /// typo cannot silence a companion, and a key nothing declares is skipped.
    fn decode(values: &Map<String, Value>) -> Self {
        let rows = values.get("companions").and_then(Value::as_array);
        Self {
            companion_id: read(values, "companion_id"),
            frequency: read(values, "frequency"),
            min_interval_minutes: read(values, "min_interval_minutes")
                .filter(|minutes| (1..=1440).contains(minutes)),
            daily_limit: read(values, "daily_limit"),
            quiet_hours_start: read(values, "quiet_hours_start").filter(|hour| *hour < 24),
            quiet_hours_end: read(values, "quiet_hours_end").filter(|hour| *hour < 24),
            triage_enabled: read(values, "triage_enabled"),
            companions: rows
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .map(Self::decode)
                .collect(),
            masked_patterns: items(values, "masked_patterns", "pattern"),
            blocked_apps: items(values, "blocked_apps", "name"),
        }
    }

    /// The limits `companion` speaks under: its own row where it has one, else the
    /// host-wide values, else the defaults. `None` when its tier is `off`.
    fn limits(&self, companion: Option<&CompanionId>) -> Option<Limits> {
        let own = companion.and_then(|id| {
            self.companions
                .iter()
                .find(|row| row.companion_id.as_deref().map(str::trim) == Some(id.as_str()))
        });
        let frequency = own
            .and_then(|row| row.frequency)
            .or(self.frequency)
            .unwrap_or(Frequency::Normal);
        let tier_interval = frequency.interval()?;
        let minutes = own
            .and_then(|row| row.min_interval_minutes)
            .or(self.min_interval_minutes);
        let daily = own.and_then(|row| row.daily_limit).or(self.daily_limit);
        Some(Limits {
            interval: minutes.map_or(tier_interval, |minutes| {
                Duration::from_secs(u64::from(minutes) * 60)
            }),
            daily_cap: daily.unwrap_or_else(|| frequency.daily_cap()),
            quiet_start: own
                .and_then(|row| row.quiet_hours_start)
                .or(self.quiet_hours_start)
                .unwrap_or(23),
            quiet_end: own
                .and_then(|row| row.quiet_hours_end)
                .or(self.quiet_hours_end)
                .unwrap_or(7),
        })
    }
}

/// One optional setting value; one of the wrong shape decodes to nothing.
fn read<T: DeserializeOwned>(values: &Map<String, Value>, key: &str) -> Option<T> {
    serde_json::from_value(values.get(key)?.clone()).ok()
}

/// The string values of one `list` setting's item field.
fn items(values: &Map<String, Value>, key: &str, item: &str) -> Vec<String> {
    let rows = values.get(key).and_then(Value::as_array);
    rows.into_iter()
        .flatten()
        .filter_map(|row| row.get(item)?.as_str().map(str::to_owned))
        .collect()
}

/// `Continue` when the patch is empty, `Mutate` when it carries anything.
fn finish(patch: StimulusPatch) -> OnStimulusOutput {
    if patch == StimulusPatch::default() {
        OnStimulusOutput::Continue
    } else {
        OnStimulusOutput::Mutate { patch }
    }
}

/// The single declaration the host registers at startup.
fn descriptor() -> PluginDescriptor {
    let mut descriptor = PluginDescriptor::new(
        PluginId::from(PLUGIN_ID),
        LocalizedText::ja_en("見守り・イベント選別", "Perception"),
        env!("CARGO_PKG_VERSION"),
        LocalizedText::ja_en(
            "能動的な刺激へのプライバシーマスク・頻度制御・軽量トリアージ",
            "Privacy masking, frequency caps and lightweight triage for proactive stimuli",
        ),
    );
    descriptor.stores_conversation_data = false;
    descriptor.stimulus_sources = false;
    descriptor.model_slots = vec![ModelSlotDecl {
        id: triage::SLOT.to_owned(),
        modality: Modality::Language,
        fallback: Some("decision".to_owned()),
        companion_overridable: false,
    }];
    descriptor.hooks = vec![
        hook(HookEvent::OnStimulus, KINDS.to_vec()),
        hook(HookEvent::OnCompanionDeleted, Vec::new()),
    ];
    descriptor.settings = settings_fields();
    descriptor
}

/// One hook subscription: advisory, at this plugin's own priority.
fn hook(event: HookEvent, kinds: Vec<StimulusKind>) -> HookSubscription {
    HookSubscription {
        event,
        kinds,
        critical: false,
        priority: 100,
        timeout_ms: 10_000,
    }
}

/// The four tiers the `frequency` choice offers, in escalating order.
const FREQUENCIES: [(&str, &str, &str); 4] = [
    ("off", "しない", "Off"),
    ("low", "控えめ (3時間・1日3回)", "Low (3h interval, 3/day)"),
    (
        "normal",
        "ふつう (1時間・1日8回)",
        "Normal (1h interval, 8/day)",
    ),
    (
        "high",
        "よく話す (20分・1日20回)",
        "High (20m interval, 20/day)",
    ),
];

/// A `choice` of one of the four tiers.
fn frequency(key: &str, ja: &str, en: &str) -> SettingField {
    let choices = FREQUENCIES
        .iter()
        .map(|(value, ja, en)| SettingChoice {
            value: (*value).to_owned(),
            label: LocalizedText::ja_en(*ja, *en),
            description: None,
        })
        .collect();
    SettingField::new(key, SettingType::Choice, LocalizedText::ja_en(ja, en)).with_choices(choices)
}

/// A `number` setting.
fn number(key: &str, ja: &str, en: &str) -> SettingField {
    SettingField::new(key, SettingType::Number, LocalizedText::ja_en(ja, en))
}

/// A `list` setting of one `text` item field, as `(key, ja label, en label)`.
fn names(key: &str, ja: &str, en: &str, item: (&str, &str, &str)) -> SettingField {
    let (item_key, item_ja, item_en) = item;
    let field = SettingField::new(
        item_key,
        SettingType::Text,
        LocalizedText::ja_en(item_ja, item_en),
    );
    SettingField::new(key, SettingType::List, LocalizedText::ja_en(ja, en))
        .with_item_fields(vec![field])
}

/// Every setting the descriptor declares.
fn settings_fields() -> Vec<SettingField> {
    vec![
        frequency("frequency", "自発的な声かけの頻度", "Proactive frequency")
            .with_default(Value::String("normal".to_owned())),
        number(
            "min_interval_minutes",
            "最短間隔の上書き (分。未設定なら頻度の値)",
            "Interval override (minutes; unset follows the frequency)",
        ),
        number(
            "daily_limit",
            "1 日の回数の上書き (未設定なら頻度の値)",
            "Daily limit override (unset follows the frequency)",
        ),
        number(
            "quiet_hours_start",
            "声を出さない時間帯の開始 (0-23)",
            "Quiet hours start (0-23)",
        )
        .with_default(Value::from(23)),
        number(
            "quiet_hours_end",
            "声を出さない時間帯の終了 (0-23)",
            "Quiet hours end (0-23)",
        )
        .with_default(Value::from(7)),
        SettingField::new(
            "triage_enabled",
            SettingType::Boolean,
            LocalizedText::ja_en("Decision Model による選別", "Decision Model triage"),
        )
        .with_default(Value::Bool(true)),
        SettingField::new(
            "companions",
            SettingType::List,
            LocalizedText::ja_en(
                "コンパニオンごとの頻度と時間帯",
                "Per-companion frequency and quiet hours",
            ),
        )
        .with_item_fields(companion_row_fields()),
        names(
            "masked_patterns",
            "追加のマスクパターン (正規表現)",
            "Extra masking patterns (regex)",
            ("pattern", "正規表現", "Pattern"),
        ),
        names(
            "blocked_apps",
            "ブロックするアプリ",
            "Blocked apps",
            ("name", "アプリ名", "App name"),
        ),
    ]
}

/// The row of the `companions` setting: only the companion id is required, and an
/// absent value follows the host-wide one.
fn companion_row_fields() -> Vec<SettingField> {
    let mut companion_id = SettingField::new(
        "companion_id",
        SettingType::Text,
        LocalizedText::ja_en("コンパニオンの ID", "Companion id"),
    );
    companion_id.required = true;
    vec![
        companion_id,
        frequency(
            "frequency",
            "この子の声かけの頻度 (未設定なら全体の設定)",
            "This companion's frequency (unset follows the global one)",
        ),
        number(
            "min_interval_minutes",
            "この子の最短間隔 (分)",
            "This companion's interval (minutes)",
        ),
        number(
            "daily_limit",
            "この子の 1 日の回数",
            "This companion's daily limit",
        ),
        number(
            "quiet_hours_start",
            "この子の声を出さない時間帯の開始 (0-23)",
            "This companion's quiet hours start (0-23)",
        ),
        number(
            "quiet_hours_end",
            "この子の声を出さない時間帯の終了 (0-23)",
            "This companion's quiet hours end (0-23)",
        ),
    ]
}
