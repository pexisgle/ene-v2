//! The settings one host keeps for this plugin: how far memories are shared
//! between its companions, how many one turn recalls, and when Slow Reflection
//! runs, each with the default the settings screen shows.

use ene_domain::settings::{SettingChoice, SettingField, SettingType};
use serde_json::{Map, Value, json};

use crate::plugin::label;

/// The setting key naming how far memories are shared between companions.
const SETTING_SHARED_POLICY: &str = "shared_policy";
/// The setting key naming how many memories one turn recalls.
const SETTING_RECALL_LIMIT: &str = "recall_limit";
/// The setting key naming how many compactions pass between Slow Reflections.
const SETTING_SLOW_REFLECTION_INTERVAL: &str = "slow_reflection_interval";
/// The setting key naming how many days pass between Slow Reflections.
const SETTING_SLOW_REFLECTION_DAYS: &str = "slow_reflection_days";

/// How many memories one turn recalls when the setting names none.
const DEFAULT_RECALL_LIMIT: usize = 6;
/// How many compactions pass between Slow Reflections when the setting names
/// none.
const DEFAULT_SLOW_REFLECTION_INTERVAL: u64 = 10;
/// How many days pass between Slow Reflections when the setting names none.
const DEFAULT_SLOW_REFLECTION_DAYS: u64 = 7;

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
    pub(crate) fn from_map(saved: &Map<String, Value>) -> Self {
        let number = |key: &str, default: u64, most: u64| {
            saved
                .get(key)
                .and_then(Value::as_u64)
                .map_or(default, |value| value.min(most))
        };
        Self {
            shared_policy: SharedPolicy::from_setting(saved.get(SETTING_SHARED_POLICY)),
            recall_limit: number(SETTING_RECALL_LIMIT, DEFAULT_RECALL_LIMIT as u64, 50).clamp(1, 50)
                as usize,
            slow_reflection_interval: number(
                SETTING_SLOW_REFLECTION_INTERVAL,
                DEFAULT_SLOW_REFLECTION_INTERVAL,
                1_000,
            ),
            slow_reflection_days: number(
                SETTING_SLOW_REFLECTION_DAYS,
                DEFAULT_SLOW_REFLECTION_DAYS,
                365,
            ),
        }
    }
}

/// The settings the settings screen renders, each with its default.
pub(crate) fn setting_fields() -> Vec<SettingField> {
    let policy = SettingField::new(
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
    .with_default(json!("objective_facts"));
    let recall_limit = SettingField::new(
        SETTING_RECALL_LIMIT,
        SettingType::Number,
        label("一度に思い出す数", "Memories per turn"),
    )
    .with_description(label(
        "ひとつの返事で、話題に合う思い出をいくつまで自然に思い出すか。",
        "How many fitting memories one answer brings back.",
    ))
    .with_default(json!(DEFAULT_RECALL_LIMIT));
    let interval = SettingField::new(
        SETTING_SLOW_REFLECTION_INTERVAL,
        SettingType::Number,
        label("長期熟成の間隔（整理の回数）", "Slow reflection (compactions)"),
    )
    .with_description(label(
        "会話の整理を何回行うごとに、繰り返された傾向を長期熟成で書き留めるか。0 で回数では行いません。",
        "After how many compactions repeated tendencies are distilled. 0 never runs it by count.",
    ))
    .with_default(json!(DEFAULT_SLOW_REFLECTION_INTERVAL));
    let days = SettingField::new(
        SETTING_SLOW_REFLECTION_DAYS,
        SettingType::Number,
        label("長期熟成の間隔（日数）", "Slow reflection (days)"),
    )
    .with_description(label(
        "最後に長期熟成が済んでから何日たったら、次を行うか。0 で日数では行いません。",
        "After how many days since the last slow reflection it runs again. 0 never runs it by days.",
    ))
    .with_default(json!(DEFAULT_SLOW_REFLECTION_DAYS));
    vec![policy, recall_limit, interval, days]
}
