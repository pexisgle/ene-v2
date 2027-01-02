//! The plugin's settings: the saved values one session start decodes, the
//! descriptor fields that declare them, and the snapshot every stimulus reads.

use std::time::Duration;

use ene_domain::id::CompanionId;
use ene_domain::safety::StimulusPatch;
use ene_domain::settings::{SettingChoice, SettingField, SettingType};
use ene_domain::types::LocalizedText;
use ene_plugin_abi::hooks::OnStimulusOutput;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::pipeline::mask::Mask;
use crate::pipeline::throttle::{Frequency, Limits};

/// What one session start resolved: the settings and the mask they compile to,
/// so every stimulus reads one snapshot.
#[derive(Default)]
pub(crate) struct Config {
    pub(crate) settings: Settings,
    pub(crate) mask: Mask,
}

/// The plugin's saved settings: the host-wide values, and one row per companion
/// that keeps its own. Every field is optional, so an unset one follows the tier
/// or the host-wide value.
#[derive(Default)]
pub(crate) struct Settings {
    companion_id: Option<String>,
    frequency: Option<Frequency>,
    min_interval_minutes: Option<u32>,
    daily_limit: Option<u32>,
    quiet_hours_start: Option<u8>,
    quiet_hours_end: Option<u8>,
    pub(crate) triage_enabled: Option<bool>,
    companions: Vec<Settings>,
    pub(crate) masked_patterns: Vec<String>,
    pub(crate) blocked_apps: Vec<String>,
}

impl Settings {
    /// The saved settings: a value of the wrong shape or range is ignored, so one
    /// typo cannot silence a companion, and a key nothing declares is skipped.
    pub(crate) fn decode(values: &Map<String, Value>) -> Self {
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
    pub(crate) fn limits(&self, companion: Option<&CompanionId>) -> Option<Limits> {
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
pub(crate) fn finish(patch: StimulusPatch) -> OnStimulusOutput {
    if patch == StimulusPatch::default() {
        OnStimulusOutput::Continue
    } else {
        OnStimulusOutput::Mutate { patch }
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
pub(crate) fn settings_fields() -> Vec<SettingField> {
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
