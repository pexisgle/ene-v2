//! The speech options a connection carries in its `options_json`.
//!
//! A raw transcription endpoint names its path and language here, and a local
//! VOICEVOX connection may name the engine executable to start.

use crate::error::invalid;
use anyhow::Result;
use ene_rpc::Connection;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Options {
    pub(crate) path: Option<String>,
    pub(crate) engine_path: Option<std::path::PathBuf>,
    pub(crate) language: Option<String>,
    /// Whether the local VOICEVOX engine may lift its work onto the GPU; the
    /// engine's own build decides when the options do not.
    pub(crate) use_gpu: Option<bool>,
    /// Hint words a transcription engine biases its decoding with, such as
    /// names and technical terms the speaker uses.
    #[serde(default)]
    pub(crate) keywords: Vec<String>,
    /// Fields an OpenAI-compatible speech request carries as they are, such as
    /// Irodori-TTS's `num_steps`, `cfg_scale` and `seed`.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "an OpenAI-compatible speech request merges it")
    )]
    pub(crate) extra_body: Option<serde_json::Map<String, serde_json::Value>>,
    /// The `"irodori"` object an Irodori-TTS request carries, when present.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "an OpenAI-compatible speech request passes it through"
        )
    )]
    pub(crate) irodori: Option<serde_json::Value>,
}

impl Options {
    pub(crate) fn parse(connection: &Connection) -> Result<Self> {
        let options = connection.options_json.trim();
        if options.is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(options).map_err(|_| invalid("invalid speech connection options"))
    }

    pub(crate) fn language(&self) -> Option<String> {
        self.language
            .as_deref()
            .map(str::trim)
            .filter(|language| !language.is_empty())
            .map(str::to_owned)
    }

    /// The hint words a transcription engine is biased with, as they are.
    pub(crate) fn keywords(&self) -> &[String] {
        &self.keywords
    }

    /// The request path, defaulting when the options do not name it.
    pub(crate) fn path(&self, default: &str) -> String {
        match self.path.as_deref().map(str::trim) {
            Some(path) if !path.is_empty() => {
                if path.starts_with('/') {
                    path.to_owned()
                } else {
                    format!("/{path}")
                }
            }
            _ => default.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(options: &str) -> Connection {
        Connection {
            options_json: options.into(),
            ..Default::default()
        }
    }

    #[test]
    fn an_empty_option_block_keeps_the_defaults() {
        for options in ["", "{}"] {
            let options = Options::parse(&connection(options)).unwrap();
            assert_eq!(
                options.path("/audio/transcriptions"),
                "/audio/transcriptions"
            );
            assert_eq!(options.use_gpu, None);
            assert!(options.extra_body.is_none());
            assert!(options.irodori.is_none());
            assert_eq!(options.language(), None);
            assert_eq!(options.keywords().len(), 0);
        }
    }

    #[test]
    fn a_synthesis_option_block_carries_the_engine_switches() {
        let options = Options::parse(&connection(
            r#"{"use_gpu":true,"extra_body":{"num_steps":10,"cfg_scale":1.5,"seed":7},
                "irodori":{"mode":"fast"}}"#,
        ))
        .unwrap();
        assert_eq!(options.use_gpu, Some(true));
        let body = options.extra_body.expect("extra body");
        assert_eq!(body["num_steps"], 10);
        assert_eq!(body["cfg_scale"], 1.5);
        assert_eq!(body["seed"], 7);
        assert_eq!(options.irodori, Some(serde_json::json!({"mode": "fast"})));
        // An engine switch alone leaves a transcription connection intact.
        let options = Options::parse(&connection(r#"{"language":"ja","use_gpu":false}"#)).unwrap();
        assert_eq!(options.use_gpu, Some(false));
        assert_eq!(options.language(), Some("ja".to_owned()));
    }

    #[test]
    fn a_named_path_gains_its_leading_slash() {
        let options = Options::parse(&connection(r#"{"path":"asr"}"#)).unwrap();
        assert_eq!(options.path("/audio/transcriptions"), "/asr");
        let options = Options::parse(&connection(r#"{"path":"/asr"}"#)).unwrap();
        assert_eq!(options.path("/audio/transcriptions"), "/asr");
    }

    #[test]
    fn hint_keywords_are_carried_as_they_are_written() {
        let options = Options::parse(&connection(
            r#"{"keywords":["ene","坂本さん","  spaced  "]}"#,
        ))
        .unwrap();
        assert_eq!(options.keywords(), ["ene", "坂本さん", "  spaced  "]);
        // A keyword block alone leaves a synthesis connection intact.
        let options = Options::parse(&connection(r#"{"keywords":[]}"#)).unwrap();
        assert_eq!(options.keywords().len(), 0);
    }

    #[test]
    fn options_that_are_not_json_are_refused() {
        assert!(Options::parse(&connection("not json")).is_err());
    }
}
