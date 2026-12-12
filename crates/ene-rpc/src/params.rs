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
}
