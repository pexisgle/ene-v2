//! The adapters the host ships with.
//!
//! A connection names its adapter once, as a string, and this module is the
//! only place that string becomes anything: the provider Rig is asked for, the
//! header a credential travels in, the vendor its models are filed under, the
//! width an embedding answers with, and the way a model is spoken to.

use super::{
    Models, check_endpoint, presets,
    protocol::{Hearing, Protocol, Rig},
};
use crate::{error::invalid, local::catalog::Engine, plugins::PluginProvider};
use anyhow::Result;
use ene_core::reasoning::Effort;
use ene_rpc::Connection;

/// How one connection is spoken to, parsed once from its `adapter`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdapterKind {
    /// OpenAI's own API, which Rig knows natively.
    OpenAi,
    Anthropic,
    Gemini,
    OpenRouter,
    /// Any other server that speaks OpenAI's protocol, on the API its options
    /// name.
    Compatible,
    /// OpenAI-compatible with its own quirks, and VOICEVOX-compatible under
    /// `/tts/v1` for speech.
    Sakura,
    /// A VOICEVOX-compatible speech engine.
    Voicevox,
    /// A plugin's own JSON-RPC process.
    Plugin,
    /// An OpenAI-compatible server whose transcription takes a raw WAV body.
    Raw,
    /// The host's own runtime, which starts the server its model runs in.
    Local,
}

/// Where Sakura serves its speech API.
const TTS_PATH: &str = "/tts/v1";

/// The completion APIs an OpenAI-compatible server may serve: the `api` value
/// its options carry, the label and what the choice means.
const COMPATIBLE_APIS: [(&str, &str, &str); 2] = [
    ("chat", "Chat Completions", "互換サーバーのほとんどが対応"),
    (
        "responses",
        "Responses",
        "OpenAI の新しい API。対応するサーバーのみ",
    ),
];

/// Every adapter the host ships with: the one list both directions read.
const KINDS: [AdapterKind; 10] = [
    AdapterKind::OpenAi,
    AdapterKind::Anthropic,
    AdapterKind::Gemini,
    AdapterKind::OpenRouter,
    AdapterKind::Compatible,
    AdapterKind::Sakura,
    AdapterKind::Voicevox,
    AdapterKind::Plugin,
    AdapterKind::Raw,
    AdapterKind::Local,
];

impl AdapterKind {
    /// The kind `adapter` names, or `None` for a string the host knows nothing
    /// about: saving such a connection and resolving a model on it are both
    /// refused.
    pub(crate) fn parse(adapter: &str) -> Option<Self> {
        KINDS.into_iter().find(|kind| kind.as_str() == adapter)
    }

    /// The string a connection and a preset name this kind by.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::OpenRouter => "openrouter",
            Self::Compatible => "openai-compatible",
            Self::Sakura => "sakura",
            Self::Voicevox => "voicevox",
            Self::Plugin => "plugin",
            Self::Raw => "raw",
            Self::Local => crate::local::ADAPTER,
        }
    }

    /// The effort levels a model on this adapter offers when its catalog says
    /// nothing about it. An adapter whose models' reasoning the host cannot
    /// guess — a plugin's own process, a speech engine — has no table and says
    /// so: the catalog alone answers for them.
    pub(crate) fn fallback_levels(self) -> Option<&'static [Effort]> {
        match self {
            Self::OpenAi => Some(&[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High]),
            Self::Anthropic => Some(&[
                Effort::Off,
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::Max,
            ]),
            Self::Gemini => Some(&[Effort::Off, Effort::Low, Effort::Medium, Effort::High]),
            Self::OpenRouter | Self::Compatible | Self::Sakura | Self::Raw => {
                Some(&[Effort::Low, Effort::Medium, Effort::High])
            }
            Self::Local => Some(&[Effort::Off]),
            Self::Voicevox | Self::Plugin => None,
        }
    }

    /// The Rig catalog id of a native adapter. OpenAI's own API is one, so Rig
    /// picks each model's API from its catalog (GPT-6 calls tools only through
    /// Responses); a server that only speaks its protocol is
    /// `openai-compatible`.
    pub(super) const fn rig_vendor(self) -> Option<&'static str> {
        Some(match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gcp.gemini",
            Self::OpenRouter => "openrouter",
            _ => return None,
        })
    }

    /// The vector width a known embedding model answers with; zero when the
    /// host does not know it.
    pub(crate) fn embedding_width(self, endpoint: &str, model: &str) -> u32 {
        let name = model
            .rsplit('/')
            .next()
            .unwrap_or(model)
            .to_ascii_lowercase();
        match (self, name.as_str()) {
            (Self::Sakura, "qwen3-embedding-4b") => 2560,
            (Self::Sakura, _) => 1024,
            (Self::OpenAi, _) if endpoint.trim_end_matches('/') == presets::OPENAI => 1536,
            _ => 0,
        }
    }

    /// The options a connection of this kind is created with, where its preset
    /// fixes them: a raw transcription endpoint answers on its own path.
    pub(crate) const fn options_json(self) -> &'static str {
        match self {
            Self::Raw => r#"{"path":"/asr"}"#,
            _ => "",
        }
    }

    /// The settings a person may choose for a connection of this kind, saved
    /// under their keys in its `options_json`: an OpenAI-compatible server
    /// answers on the API its options name.
    pub(crate) fn settings(self) -> Vec<ene_rpc::SettingField> {
        match self {
            Self::Compatible => vec![ene_rpc::SettingField {
                key: "api".into(),
                label: "API".into(),
                r#type: ene_rpc::setting_field::Type::Choice.into(),
                choices: COMPATIBLE_APIS
                    .iter()
                    .map(|(value, label, detail)| ene_rpc::SettingChoice {
                        value: (*value).into(),
                        label: (*label).into(),
                        detail: (*detail).into(),
                        ..Default::default()
                    })
                    .collect(),
                default_value: "chat".into(),
                ..Default::default()
            }],
            _ => Vec::new(),
        }
    }

    /// The endpoint a model on such a connection is reached on. A plugin may
    /// name none, and Sakura serves its speech API on `TTS_PATH`.
    pub(crate) fn base(self, connection: &Connection, speech: bool) -> Result<url::Url> {
        let mut base = if self == Self::Plugin && connection.endpoint.is_empty() {
            url::Url::parse("http://localhost/")?
        } else {
            check_endpoint(&connection.endpoint)?
        };
        if self == Self::Sakura && speech {
            base.set_path(TTS_PATH);
        }
        Ok(base)
    }

    /// The way a model on such a connection is spoken to: the one place the
    /// host decides what an adapter means.
    pub(crate) async fn protocol(
        self,
        models: &Models,
        connection: &Connection,
        base: &str,
        speech: bool,
        engine: Option<Engine>,
    ) -> Result<Protocol> {
        Ok(match self {
            Self::Plugin => Protocol::Plugin(PluginProvider::bind(models, connection).await?),
            Self::Voicevox => Protocol::Voicevox(models.voicevox.clone()),
            // Sakura speaks under `/tts/v1` on a VOICEVOX engine's protocol.
            Self::Sakura if speech => Protocol::Voicevox(models.voicevox.clone()),
            Self::Sakura => Protocol::Rig(Box::new(Rig::sakura(base))),
            Self::Compatible => Protocol::Rig(Box::new(Rig::compatible(
                connection,
                base,
                Hearing::OpenAi,
            )?)),
            Self::Raw => Protocol::Rig(Box::new(Rig::compatible(connection, base, Hearing::Raw)?)),
            Self::OpenAi | Self::Anthropic | Self::Gemini | Self::OpenRouter => {
                Protocol::Rig(Box::new(Rig::native(self, self == Self::OpenRouter, base)?))
            }
            // The host's own runtime: its voice engine speaks VOICEVOX's
            // protocol like any other, and the rest hear in their own dialect.
            Self::Local => match engine {
                Some(Engine::Voicevox) => Protocol::Voicevox(models.voicevox.clone()),
                engine => Protocol::Rig(Box::new(Rig::compatible(
                    connection,
                    base,
                    Hearing::of(engine).ok_or_else(|| invalid("unknown provider adapter"))?,
                )?)),
            },
        })
    }
}

/// The adapter a plugin's declared `api` selects. A plugin's own server only
/// speaks OpenAI's protocol, so `openai` there is the compatible one.
pub(crate) fn adapter_of(api: &str) -> Option<AdapterKind> {
    Some(match api {
        "openai" => AdapterKind::Compatible,
        "anthropic" => AdapterKind::Anthropic,
        "gemini" => AdapterKind::Gemini,
        "voicevox" => AdapterKind::Voicevox,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every adapter the host knows reads back as the string it was written
    /// as, so a saved connection keeps naming the same way of speaking.
    #[test]
    fn each_adapter_name_round_trips() {
        for adapter in [
            "openai",
            "anthropic",
            "gemini",
            "openrouter",
            "openai-compatible",
            "sakura",
            "voicevox",
            "plugin",
            "raw",
            crate::local::ADAPTER,
        ] {
            let kind = AdapterKind::parse(adapter).expect("a known adapter");
            assert_eq!(kind.as_str(), adapter);
            assert_eq!(AdapterKind::parse(kind.as_str()), Some(kind));
        }
        // A string the host knows nothing about names nothing.
        assert_eq!(AdapterKind::parse("openai-dialect"), None);
        assert_eq!(AdapterKind::parse(""), None);
    }

    /// Every adapter offers the fallback levels it spells out; one with no
    /// table says so explicitly.
    #[test]
    fn each_adapter_offers_its_fallback_levels() {
        let middle = &[Effort::Low, Effort::Medium, Effort::High];
        let cases: [(AdapterKind, Option<&[Effort]>); 10] = [
            (
                AdapterKind::OpenAi,
                Some(&[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High]),
            ),
            (
                AdapterKind::Anthropic,
                Some(&[
                    Effort::Off,
                    Effort::Low,
                    Effort::Medium,
                    Effort::High,
                    Effort::Max,
                ]),
            ),
            (
                AdapterKind::Gemini,
                Some(&[Effort::Off, Effort::Low, Effort::Medium, Effort::High]),
            ),
            (AdapterKind::OpenRouter, Some(middle)),
            (AdapterKind::Compatible, Some(middle)),
            (AdapterKind::Sakura, Some(middle)),
            (AdapterKind::Raw, Some(middle)),
            (AdapterKind::Local, Some(&[Effort::Off])),
            (AdapterKind::Voicevox, None),
            (AdapterKind::Plugin, None),
        ];
        for (kind, expected) in cases {
            assert_eq!(kind.fallback_levels(), expected, "{}", kind.as_str());
        }
    }

    /// The vendored widths are the ones the host knows, and a model it does not
    /// know answers with none.
    #[test]
    fn an_embedding_width_follows_the_adapter_and_the_endpoint() {
        assert_eq!(
            AdapterKind::Sakura
                .embedding_width("https://api.ai.sakura.ad.jp/v1", "qwen3-embedding-4b"),
            2560
        );
        assert_eq!(
            AdapterKind::Sakura.embedding_width("https://api.ai.sakura.ad.jp/v1", "sakura/other"),
            1024
        );
        assert_eq!(
            AdapterKind::OpenAi.embedding_width(presets::OPENAI, "m"),
            1536
        );
        assert_eq!(
            AdapterKind::OpenAi.embedding_width("https://proxy.example/v1", "m"),
            0
        );
        assert_eq!(
            AdapterKind::Compatible.embedding_width("https://harbor.example/v1", "m"),
            0
        );
    }

    /// The way each kind is spoken to, without reaching any server: the host's
    /// own voice engine speaks VOICEVOX's protocol, its other servers hear in
    /// their own dialect under `local`, and a raw endpoint is a compatible
    /// server throughout.
    #[tokio::test]
    async fn a_local_model_is_spoken_to_by_the_protocol_of_its_engine() -> Result<()> {
        let state = tempfile::tempdir()?;
        let db = sqlx::SqlitePool::connect_lazy("sqlite::memory:")?;
        let models = Models::new(db, state.path().to_owned())?;
        let connection = Connection {
            id: "engine".into(),
            adapter: crate::local::ADAPTER.into(),
            endpoint: crate::local::ENDPOINT.into(),
            kind: ene_rpc::ProviderKind::Model.into(),
            ..Default::default()
        };
        let base = "http://127.0.0.1:50021";
        let voice = AdapterKind::Local
            .protocol(&models, &connection, base, false, Some(Engine::Voicevox))
            .await?;
        assert_eq!(voice.name(), "voicevox");
        for engine in [Engine::Llama, Engine::Whisper, Engine::Speech] {
            let local = AdapterKind::Local
                .protocol(&models, &connection, base, false, Some(engine))
                .await?;
            assert_eq!(local.name(), "local", "{}", engine.name());
        }
        Ok(())
    }
}
