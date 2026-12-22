//! The adapters the host ships with: one row of facts per provider, found by the
//! `adapter` a connection names.

use super::{
    Models, check_endpoint, presets,
    protocol::{Hearing, Protocol, Rig},
};
use crate::{error::invalid, local::catalog::Engine, plugins::PluginProvider};
use anyhow::Result;
use ene_core::reasoning::Effort;
use ene_rpc::Connection;

/// Where Sakura serves its speech API.
const TTS_PATH: &str = "/tts/v1";

/// The completion APIs an OpenAI-compatible server may name: the `api` value its
/// options carry, the label and what the choice means.
const COMPATIBLE_APIS: [(&str, &str, &str); 2] = [
    ("chat", "Chat Completions", "互換サーバーのほとんどが対応"),
    (
        "responses",
        "Responses",
        "OpenAI の新しい API。対応するサーバーのみ",
    ),
];

/// The effort levels a model is offered when its catalog row names none.
const OPENAI_LEVELS: &[Effort] = &[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High];
const ANTHROPIC_LEVELS: &[Effort] = &[
    Effort::Off,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Max,
];
const GEMINI_LEVELS: &[Effort] = &[Effort::Off, Effort::Low, Effort::Medium, Effort::High];
const MIDDLE_LEVELS: &[Effort] = &[Effort::Low, Effort::Medium, Effort::High];
const OFF_ONLY: &[Effort] = &[Effort::Off];

/// The way a connection is spoken to: the one thing an adapter decides in code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Spoken {
    /// Rig's own provider for the row's vendor; `keyed` when listing models needs a key first.
    Native { keyed: bool },
    /// A server on OpenAI's protocol, heard by the host's own engine when it is one.
    Compatible(Option<Hearing>),
    /// OpenAI-compatible with its own quirks, and VOICEVOX under `TTS_PATH` for speech.
    Sakura,
    /// A VOICEVOX-compatible speech engine.
    Voicevox,
    /// A plugin's own JSON-RPC process.
    Plugin,
    /// The host's own runtime, whose engine decides how it is spoken to.
    Local,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Adapter {
    pub(crate) name: &'static str,
    /// The Rig catalog vendor of a native adapter.
    vendor: Option<&'static str>,
    /// The header its credential travels in; `authorization: Bearer` when unnamed.
    credential: Option<&'static str>,
    /// The levels its models offer when the catalog names none; `None` when only the
    /// catalog can say, as for a plugin's own process or a speech engine.
    levels: Option<&'static [Effort]>,
    pub(crate) spoken: Spoken,
}

const fn native(
    name: &'static str,
    vendor: &'static str,
    credential: Option<&'static str>,
    levels: &'static [Effort],
    keyed: bool,
) -> Adapter {
    Adapter {
        name,
        vendor: Some(vendor),
        credential,
        levels: Some(levels),
        spoken: Spoken::Native { keyed },
    }
}

const fn compatible(name: &'static str, hearing: Option<Hearing>) -> Adapter {
    Adapter {
        name,
        vendor: None,
        credential: None,
        levels: Some(MIDDLE_LEVELS),
        spoken: Spoken::Compatible(hearing),
    }
}

const fn spoken(name: &'static str, spoken: Spoken, levels: Option<&'static [Effort]>) -> Adapter {
    Adapter {
        name,
        vendor: None,
        credential: None,
        levels,
        spoken,
    }
}

pub(crate) const OPENAI: Adapter = native("openai", "openai", None, OPENAI_LEVELS, false);
pub(crate) const ANTHROPIC: Adapter = native(
    "anthropic",
    "anthropic",
    Some("x-api-key"),
    ANTHROPIC_LEVELS,
    false,
);
pub(crate) const GEMINI: Adapter = native(
    "gemini",
    "gcp.gemini",
    Some("x-goog-api-key"),
    GEMINI_LEVELS,
    false,
);
pub(crate) const OPENROUTER: Adapter =
    native("openrouter", "openrouter", None, MIDDLE_LEVELS, true);
pub(crate) const COMPATIBLE: Adapter = compatible("openai-compatible", None);
pub(crate) const RAW: Adapter = compatible("raw", Some(Hearing::Raw));
pub(crate) const SAKURA: Adapter = spoken("sakura", Spoken::Sakura, Some(MIDDLE_LEVELS));
pub(crate) const VOICEVOX: Adapter = spoken("voicevox", Spoken::Voicevox, None);
pub(crate) const PLUGIN: Adapter = spoken("plugin", Spoken::Plugin, None);
pub(crate) const LOCAL: Adapter = spoken(crate::local::ADAPTER, Spoken::Local, Some(OFF_ONLY));

const ADAPTERS: [Adapter; 10] = [
    OPENAI, ANTHROPIC, GEMINI, OPENROUTER, COMPATIBLE, SAKURA, VOICEVOX, PLUGIN, RAW, LOCAL,
];

impl Adapter {
    /// The adapter `name` spells, or `None` for a string the host knows nothing
    /// about: saving such a connection and resolving a model on it are refused.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        ADAPTERS.into_iter().find(|adapter| adapter.name == name)
    }

    pub(crate) fn fallback_levels(self) -> Option<&'static [Effort]> {
        self.levels
    }

    pub(crate) fn credential_header(self) -> Option<&'static str> {
        self.credential
    }

    /// The vector width a known embedding model answers with; zero when the host
    /// does not know it.
    pub(crate) fn embedding_width(self, endpoint: &str, model: &str) -> u32 {
        let name = model
            .rsplit('/')
            .next()
            .unwrap_or(model)
            .to_ascii_lowercase();
        match (self.spoken, name.as_str()) {
            (Spoken::Sakura, "qwen3-embedding-4b") => 2560,
            (Spoken::Sakura, _) => 1024,
            _ if self == OPENAI && endpoint.trim_end_matches('/') == presets::OPENAI => 1536,
            _ => 0,
        }
    }

    /// The options a connection of this kind is created with; a raw transcription
    /// endpoint answers on its own path.
    pub(crate) const fn options_json(self) -> &'static str {
        match self.spoken {
            Spoken::Compatible(Some(Hearing::Raw)) => r#"{"path":"/asr"}"#,
            _ => "",
        }
    }

    pub(crate) fn settings(self) -> Vec<ene_rpc::SettingField> {
        if self.spoken != Spoken::Compatible(None) {
            return Vec::new();
        }
        vec![ene_rpc::SettingField {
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
        }]
    }

    /// The endpoint a model on such a connection is reached on. A plugin may name
    /// none, and Sakura serves its speech API on `TTS_PATH`.
    pub(crate) fn base(self, connection: &Connection, speech: bool) -> Result<url::Url> {
        let mut base = if self == PLUGIN && connection.endpoint.is_empty() {
            url::Url::parse("http://localhost/")?
        } else {
            check_endpoint(&connection.endpoint)?
        };
        if self == SAKURA && speech {
            base.set_path(TTS_PATH);
        }
        Ok(base)
    }

    pub(crate) async fn protocol(
        self,
        models: &Models,
        connection: &Connection,
        base: &str,
        speech: bool,
        engine: Option<Engine>,
    ) -> Result<Protocol> {
        let rig = |hearing| {
            Rig::compatible(connection, base, hearing).map(|rig| Protocol::Rig(Box::new(rig)))
        };
        Ok(match self.spoken {
            Spoken::Plugin => Protocol::Plugin(PluginProvider::bind(models, connection).await?),
            Spoken::Voicevox => Protocol::Voicevox(models.voicevox.clone()),
            // Sakura speaks under `/tts/v1` on a VOICEVOX engine's protocol.
            Spoken::Sakura if speech => Protocol::Voicevox(models.voicevox.clone()),
            Spoken::Sakura => Protocol::Rig(Box::new(Rig::sakura(base))),
            Spoken::Compatible(hearing) => rig(hearing)?,
            Spoken::Native { keyed } => Protocol::Rig(Box::new(Rig::native(
                self.vendor
                    .ok_or_else(|| invalid("unknown provider adapter"))?,
                keyed,
                base,
            )?)),
            // The host's own runtime: its voice engine speaks VOICEVOX's protocol, and
            // the rest hear in their own dialect.
            Spoken::Local => match engine {
                Some(Engine::Voicevox) => Protocol::Voicevox(models.voicevox.clone()),
                engine => rig(Hearing::of(engine))?,
            },
        })
    }
}

/// The adapter a plugin's declared `api` selects. A plugin's own server only
/// speaks OpenAI's protocol, so `openai` there is the compatible one.
pub(crate) fn adapter_of(api: &str) -> Option<Adapter> {
    Some(match api {
        "openai" => COMPATIBLE,
        "anthropic" => ANTHROPIC,
        "gemini" => GEMINI,
        "voicevox" => VOICEVOX,
        _ => return None,
    })
}

pub(crate) fn is_compatible(adapter: &str) -> bool {
    Adapter::parse(adapter).is_some_and(|adapter| adapter.spoken == Spoken::Compatible(None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_embedding_width_follows_the_adapter_and_the_endpoint() {
        let cases = [
            (
                SAKURA,
                "https://api.ai.sakura.ad.jp/v1",
                "qwen3-embedding-4b",
                2560,
            ),
            (
                SAKURA,
                "https://api.ai.sakura.ad.jp/v1",
                "sakura/other",
                1024,
            ),
            (OPENAI, presets::OPENAI, "m", 1536),
            (OPENAI, "https://proxy.example/v1", "m", 0),
            (COMPATIBLE, "https://harbor.example/v1", "m", 0),
        ];
        for (adapter, endpoint, model, width) in cases {
            assert_eq!(
                adapter.embedding_width(endpoint, model),
                width,
                "{model} on {}",
                adapter.name
            );
        }
    }

    #[test]
    fn an_unknown_adapter_is_refused() {
        assert_eq!(Adapter::parse("openai-dialect"), None);
        assert_eq!(Adapter::parse(""), None);
        // The names saved connections hold.
        for name in [
            "openai",
            "anthropic",
            "gemini",
            "openrouter",
            "openai-compatible",
            "sakura",
            "voicevox",
            "plugin",
            "raw",
            "local",
        ] {
            assert!(Adapter::parse(name).is_some(), "{name}");
        }
    }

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
        let voice = LOCAL
            .protocol(&models, &connection, base, false, Some(Engine::Voicevox))
            .await?;
        assert_eq!(voice.name(), "voicevox");
        for engine in [Engine::Llama, Engine::Whisper, Engine::Speech] {
            let local = LOCAL
                .protocol(&models, &connection, base, false, Some(engine))
                .await?;
            assert_eq!(local.name(), "local", "{}", engine.name());
        }
        Ok(())
    }
}
