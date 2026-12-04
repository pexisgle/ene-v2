//! Plugin package manifests and capability identifiers.
mod operation;
pub use operation::{ModelPreset, ProviderOperation, ProviderRoute};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Shared compatibility version for manifests, extension APIs.
pub const CONTRACT_VERSION: u32 = 10;

/// Where an entrypoint runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// Server-side Wasm module executing inside the host.
    Host,
    /// Client-side desktop plugin providing device capabilities (`F11`).
    Client,
    /// An external ACP agent launched as an explicit subprocess.
    Acp,
}

/// An extension API an entrypoint can provide or use.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Extension {
    /// Chat and other text generation.
    Llm,
    /// Vector embeddings.
    Embedding,
    /// Text to speech.
    Tts,
    /// Speech to text.
    Stt,
    /// Avatar expressions, motions and speech.
    Character,
    /// Interpret local observations on an opted-in desktop.
    Perception,
    /// Task harness sessions.
    Harness,
    /// Lifecycle hooks for observation, perception masking and speech tuning.
    Hook,
    /// Tools the plugin offers the model.
    Tool,
}

impl Extension {
    /// Whether this extension is served by a provider configuration, as
    /// opposed to a client-facing behaviour such as `Character`.
    pub fn serves_provider(self) -> bool {
        matches!(self, Self::Llm | Self::Embedding | Self::Tts | Self::Stt)
    }
}

/// A host service an entrypoint may request.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    /// Write to the host log.
    Log,
    /// Read the plugin's configuration.
    Configuration,
    /// Keep a small key-value store across invocations.
    State,
    /// Perform HTTP exchanges through the broker.
    Http,
    /// Call the host's own tools.
    Tools,
}

/// A plugin package declaration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Contract version this manifest targets; must equal [`CONTRACT_VERSION`].
    pub contract_version: u32,
    /// Package id, unique among installed plugins.
    pub id: String,
    /// Display name shown to the operator.
    pub name: String,
    /// Release version of this plugin, independent of the shared contract version.
    pub version: String,
    /// Operator-facing summary.
    #[serde(default)]
    pub description: String,
    /// The entrypoints this package exposes.
    pub entrypoints: Vec<EntryPoint>,
}

/// One executable entry inside a manifest.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntryPoint {
    /// Id of this entrypoint, unique within the manifest.
    pub id: String,
    /// Where the entrypoint runs.
    pub target: Target,
    /// Relative Wasm module path. ACP and fully declarative providers omit it.
    #[serde(default)]
    pub file: String,
    /// Executable and arguments for `acp` entrypoints; never a shell command.
    #[serde(default)]
    pub command: Vec<String>,
    /// Extensions this entrypoint provides.
    pub provides: Vec<Extension>,
    /// Host services this entrypoint may request.
    #[serde(default)]
    pub uses: Vec<Service>,
    /// Credential and routing configuration, for providers.
    #[serde(default)]
    pub provider: Option<ProviderConfiguration>,
}

/// How one provider is reached and authenticated.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfiguration {
    /// Provider id, unique within the plugin.
    pub id: String,
    /// Adapter-specific options.
    #[serde(default = "object")]
    pub options: Value,
    /// How the host attaches the credential.
    pub auth: crate::provider::AuthProfile,
    /// Routing the host enforces.
    #[serde(default)]
    pub routing: crate::provider::BrokerRouting,
    /// Extra headers added to every request.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Destinations the provider may reach.
    pub destinations: Vec<String>,
    /// Whether a connection may name its own HTTPS or loopback endpoint, such
    /// as a self-hosted OpenAI-compatible server. The host still sends to
    /// that one origin only, and the credential stays bound to it.
    #[serde(default)]
    pub custom_endpoint: bool,
    /// Which extensions this one provider serves. A provider that answers for
    /// several modalities (an OpenAI-compatible endpoint serving chat,
    /// embeddings and speech) names all of them. Empty means the entrypoint's
    /// `provides`; a named extension the entrypoint does not provide is refused.
    #[serde(default)]
    pub extensions: Vec<Extension>,
    /// Per-modality routes and connection suggestions. A legacy guest can omit this map.
    #[serde(default)]
    pub operations: BTreeMap<Extension, ProviderOperation>,
}
fn object() -> Value {
    Value::Object(Default::default())
}
