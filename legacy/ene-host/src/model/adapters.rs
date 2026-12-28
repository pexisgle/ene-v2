//! The adapters the host ships with: one row of facts per provider, found by the
//! `adapter` a connection names.

use crate::{local::catalog::Engine, settings, voice::voicevox};
use ene_rpc::SettingField;

/// The completion APIs an OpenAI-compatible server may name: the `api` value its
/// settings carry, the label and what the choice means.
const COMPATIBLE_APIS: [(&str, &str, &str); 2] = [
    ("chat", "Chat Completions", "互換サーバーのほとんどが対応"),
    (
        "responses",
        "Responses",
        "OpenAI の新しい API。対応するサーバーのみ",
    ),
];

/// How such a server is told an utterance: the `speech` value its settings
/// carry.
const COMPATIBLE_SPEECH: [(&str, &str, &str); 2] = [
    (
        "sentence",
        "1文ずつ",
        "/audio/speech。ほとんどのサーバーが対応",
    ),
    (
        "stream",
        "書かれた順に続けて",
        "WebSocket の /audio/speech/stream。vLLM-Omni など対応するサーバーのみ",
    ),
];

/// The way a connection is spoken to: the one thing an adapter decides in code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Spoken {
    /// Rig's own provider for the row's vendor; `key_check` is the path its
    /// models are listed only for a key that passes.
    Native {
        vendor: &'static str,
        key_check: Option<&'static str>,
    },
    /// A server on OpenAI's protocol.
    Compatible,
    /// OpenAI-compatible with its own quirks, and VOICEVOX under `/tts/v1` for speech.
    Sakura,
    /// A VOICEVOX-compatible speech engine.
    Voicevox,
    /// A server that takes a bare recording and answers its words.
    Raw,
    /// The host's own runtime, whose engine decides how it is spoken to.
    Local,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Adapter {
    pub(crate) name: &'static str,
    /// The header its key travels in; `authorization: Bearer` when unnamed.
    pub(crate) key_header: Option<&'static str>,
    pub(crate) spoken: Spoken,
}

const fn adapter(name: &'static str, spoken: Spoken) -> Adapter {
    Adapter {
        name,
        key_header: None,
        spoken,
    }
}

const fn native(vendor: &'static str) -> Spoken {
    Spoken::Native {
        vendor,
        key_check: None,
    }
}

pub(crate) const OPENAI: Adapter = adapter("openai", native("openai"));
pub(crate) const ANTHROPIC: Adapter = Adapter {
    key_header: Some("x-api-key"),
    ..adapter("anthropic", native("anthropic"))
};
pub(crate) const GEMINI: Adapter = Adapter {
    key_header: Some("x-goog-api-key"),
    ..adapter("gemini", native("gcp.gemini"))
};
/// OpenRouter's model list is public, so listing asks for a key first.
pub(crate) const OPENROUTER: Adapter = adapter(
    "openrouter",
    Spoken::Native {
        vendor: "openrouter",
        key_check: Some("/key"),
    },
);
pub(crate) const COMPATIBLE: Adapter = adapter("openai-compatible", Spoken::Compatible);
pub(crate) const RAW: Adapter = adapter("raw", Spoken::Raw);
pub(crate) const SAKURA: Adapter = adapter("sakura", Spoken::Sakura);
pub(crate) const VOICEVOX: Adapter = adapter("voicevox", Spoken::Voicevox);
pub(crate) const LOCAL: Adapter = adapter(crate::local::ADAPTER, Spoken::Local);

const ADAPTERS: [Adapter; 9] = [
    OPENAI, ANTHROPIC, GEMINI, OPENROUTER, COMPATIBLE, SAKURA, VOICEVOX, RAW, LOCAL,
];

impl Adapter {
    /// The adapter `name` spells, or `None` for a string the host knows nothing
    /// about: saving such a connection and resolving a model on it are refused.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        ADAPTERS.into_iter().find(|adapter| adapter.name == name)
    }

    /// Whether this is a server on OpenAI's protocol, which is the one the host
    /// asks what a model's context is, may name a completion API, and speaks to
    /// with a body of its own.
    pub(crate) fn is_compatible(self) -> bool {
        self.spoken == Spoken::Compatible
    }

    /// The settings a connection of this kind declares: how a compatible server
    /// is asked, and where a raw transcription endpoint answers.
    pub(crate) fn settings(self) -> Vec<SettingField> {
        match self.spoken {
            Spoken::Compatible => vec![
                settings::choice("api", "API", "chat", &COMPATIBLE_APIS),
                settings::choice("speech", "読み上げの送り方", "sentence", &COMPATIBLE_SPEECH),
            ],
            Spoken::Raw => vec![settings::text("path", "パス", "/asr")],
            _ => Vec::new(),
        }
    }

    /// The settings a voice of the speech model `model` declares, as the engine
    /// that speaks it reads them.
    pub(crate) fn voice(self, model: &str) -> Vec<SettingField> {
        match self.spoken {
            Spoken::Voicevox | Spoken::Sakura => voicevox::settings(),
            Spoken::Local if engine(model) == Some(Engine::Voicevox) => voicevox::settings(),
            Spoken::Local | Spoken::Compatible => super::protocol::speech_settings(),
            Spoken::Native { .. } if self != GEMINI => super::protocol::speech_settings(),
            _ => Vec::new(),
        }
    }

    /// Whether `model` takes words to listen for, which only the host's own
    /// speech engine does.
    pub(crate) fn hears_keywords(self, model: &str) -> bool {
        self.spoken == Spoken::Local && engine(model) == Some(Engine::Speech)
    }
}

/// The engine that runs one of the host's own models.
fn engine(model: &str) -> Option<Engine> {
    crate::local::catalog::spec(model).map(|spec| spec.engine)
}

/// The adapter a plugin's declared `api` selects: `openai` there is a server on
/// OpenAI's protocol, and never OpenAI itself.
pub(crate) fn adapter_of(api: &str) -> Option<Adapter> {
    Some(match api {
        "openai" => COMPATIBLE,
        "anthropic" => ANTHROPIC,
        "gemini" => GEMINI,
        "voicevox" => VOICEVOX,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "raw",
            "local",
        ] {
            assert!(Adapter::parse(name).is_some(), "{name}");
        }
    }

    /// Only a compatible server and a raw endpoint declare settings.
    #[test]
    fn a_row_offers_settings_of_its_own_kind() {
        for adapter in [OPENAI, SAKURA, VOICEVOX, LOCAL] {
            assert!(adapter.settings().is_empty(), "{}", adapter.name);
        }
        let stands = |field: &SettingField| (field.key.clone(), field.default_value.clone());
        let compatible: Vec<_> = COMPATIBLE.settings().iter().map(stands).collect();
        let declared = [("api", "chat"), ("speech", "sentence")];
        assert_eq!(
            compatible,
            declared.map(|(key, value)| (key.into(), value.into()))
        );
        // A raw endpoint names its path, and no other row names one.
        let [path] = RAW.settings().try_into().expect("one setting");
        assert_eq!(
            (path.key.as_str(), path.default_value.as_str()),
            ("path", "/asr")
        );
    }
}
