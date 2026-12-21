//! The settings one assignment gives its model, kept as JSON in
//! `ModelSelection.params_json`. The provider's own settings stay in the
//! connection's `options_json`, so changing how a model is used never changes
//! how the provider is reached.

use crate::{ModelSelection, ReasoningEffort};

/// Every key a model's settings may carry; a key a model does not use is
/// ignored by it.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_input: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// How many tokens the model's context holds, when the person knows better
    /// than the endpoint or the catalog. `None` lets the host resolve it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    /// Fields a request carries as they are, such as Irodori-TTS's `seed`.
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra_body: serde_json::Map<String, serde_json::Value>,
}

const EFFORTS: [(ReasoningEffort, &str); 7] = [
    (ReasoningEffort::Off, "off"),
    (ReasoningEffort::Minimal, "minimal"),
    (ReasoningEffort::Low, "low"),
    (ReasoningEffort::Medium, "medium"),
    (ReasoningEffort::High, "high"),
    (ReasoningEffort::Xhigh, "xhigh"),
    (ReasoningEffort::Max, "max"),
];

/// The smallest and largest context window a person may type. Below the first
/// no prompt fits, and above the second no model has one.
pub const CONTEXT_WINDOW_RANGE: std::ops::RangeInclusive<u32> = 1_024..=10_000_000;

impl ModelParams {
    /// The settings `json` holds; an empty text holds none.
    pub fn parse(json: &str) -> anyhow::Result<Self> {
        let json = json.trim();
        if json.is_empty() {
            return Ok(Self::default());
        }
        let params: Self = serde_json::from_str(json)?;
        if let Some(effort) = &params.reasoning_effort {
            anyhow::ensure!(
                EFFORTS.iter().any(|(_, name)| name == effort),
                "unknown reasoning effort"
            );
        }
        if let Some(window) = params.context_window {
            anyhow::ensure!(
                CONTEXT_WINDOW_RANGE.contains(&window),
                "context window out of range"
            );
        }
        Ok(params)
    }

    /// The settings a selection holds, or none when they cannot be read.
    pub fn of(selection: &ModelSelection) -> Self {
        Self::parse(&selection.params_json).unwrap_or_default()
    }

    /// The text the settings are saved as; empty when they hold nothing.
    pub fn to_json(&self) -> String {
        if *self == Self::default() {
            return String::new();
        }
        serde_json::to_string(self).unwrap_or_default()
    }

    /// The effort asked for, `Unspecified` when the model's default stands.
    pub fn effort(&self) -> ReasoningEffort {
        EFFORTS
            .iter()
            .find(|(_, name)| Some(*name) == self.reasoning_effort.as_deref())
            .map_or(ReasoningEffort::Unspecified, |(effort, _)| *effort)
    }

    pub fn set_effort(&mut self, effort: ReasoningEffort) {
        self.reasoning_effort = EFFORTS
            .iter()
            .find(|(level, _)| *level == effort)
            .map(|(_, name)| (*name).to_owned());
    }

    /// The width asked for; zero lets the provider decide.
    pub fn dimensions(&self) -> u32 {
        self.dimensions.unwrap_or(0)
    }

    pub fn language(&self) -> Option<&str> {
        self.language
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_an_unknown_key_or_effort_is_refused() {
        let mut params = ModelParams::parse("").unwrap();
        assert_eq!(params.to_json(), "");
        params.set_effort(ReasoningEffort::Low);
        params.dimensions = Some(256);
        let json = params.to_json();
        assert_eq!(json, r#"{"reasoning_effort":"low","dimensions":256}"#);
        let read = ModelParams::parse(&json).unwrap();
        assert_eq!(read.effort(), ReasoningEffort::Low);
        assert_eq!(read.dimensions(), 256);
        assert!(ModelParams::parse(r#"{"reasoning_effort":"loud"}"#).is_err());
        assert!(ModelParams::parse(r#"{"engine_path":"x"}"#).is_err());
    }

    /// A context window is either absent or a plausible token count; the host
    /// resolves the model's own when the person types none.
    #[test]
    fn a_context_window_is_kept_only_when_it_counts_tokens() {
        assert_eq!(ModelParams::default().context_window, None);
        let params = ModelParams::parse(r#"{"context_window":128000}"#).unwrap();
        assert_eq!(params.context_window, Some(128_000));
        assert_eq!(
            ModelParams::parse(&params.to_json())
                .unwrap()
                .context_window,
            Some(128_000)
        );
        for json in [
            r#"{"context_window":1023}"#,
            r#"{"context_window":0}"#,
            r#"{"context_window":10000001}"#,
            r#"{"context_window":"128000"}"#,
            r#"{"context_window":-1}"#,
        ] {
            assert!(ModelParams::parse(json).is_err(), "{json}");
        }
    }
}
