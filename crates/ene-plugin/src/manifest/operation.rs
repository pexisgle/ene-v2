//! Per-modality provider implementation and discovery metadata.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Implementation of one model operation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderRoute {
    /// Run the package entrypoint.
    #[default]
    Wasm,
    /// Select the host's named Rig adapter.
    Rig(String),
}

/// How a provider serves and advertises one modality.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderOperation {
    /// Generation, transcription, synthesis or embedding implementation.
    pub route: ProviderRoute,
    /// Run the guest for discovery while keeping the declared generation route.
    #[serde(default)]
    pub wasm_list: bool,
    /// Absolute path on the approved origin, for a modality with a separate API.
    #[serde(default)]
    pub path: Option<String>,
    /// Settings suggestion for this modality.
    #[serde(default)]
    pub preset: Option<ModelPreset>,
    /// Stable identity of the algorithm and preprocessing used for embeddings.
    /// Omit it to isolate vectors by package digest.
    #[serde(default)]
    pub embedding_space: Option<String>,
}

/// A connection suggestion in the initial settings catalog.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPreset {
    /// Operator-facing name of this modality.
    pub label: String,
    /// Initial connection URL shared across the package's modalities.
    pub endpoint: String,
    /// Provider registration or credentials page.
    #[serde(default)]
    pub signup_url: String,
    /// Adapter hint used by existing connection editors.
    #[serde(default)]
    pub adapter: String,
    /// Initial nonsecret settings for this connection.
    #[serde(default)]
    pub options: Value,
    /// Default embedding vector width, or zero for discovery.
    #[serde(default)]
    pub embedding_dimensions: u32,
    /// Per-model vector widths keyed by lower-case model name.
    #[serde(default)]
    pub model_embedding_dimensions: BTreeMap<String, u32>,
    /// Model or voice choices available before contacting the service, preferred first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_models: Vec<String>,
    /// Relative order in the settings menu.
    #[serde(default = "last")]
    pub order: u16,
}

const fn last() -> u16 {
    u16::MAX
}
