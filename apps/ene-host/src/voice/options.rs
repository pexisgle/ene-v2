//! The speech options a connection carries in its `options_json`.
//!
//! A connection can name the wire protocol and the request paths, which is how
//! a Sakura AI Engine endpoint speaks VOICEVOX under `/tts/v1`, and how a raw
//! transcription endpoint answers plain text instead of JSON.

use crate::error::invalid;
use anyhow::Result;
use ene_rpc::Connection;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Options {
    pub(crate) protocol: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) audio_query_path: Option<String>,
    pub(crate) synthesis_path: Option<String>,
    pub(crate) speaker: Option<u64>,
    pub(crate) engine_path: Option<std::path::PathBuf>,
    pub(crate) language: Option<String>,
    pub(crate) language_hints: Vec<String>,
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
            .iter()
            .chain(&self.language_hints)
            .map(|hint| hint.trim())
            .find(|hint| !hint.is_empty())
            .map(str::to_owned)
    }

    fn protocol(&self) -> Option<&str> {
        self.protocol
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    /// `raw` means the transcription endpoint answers plain UTF-8 text.
    pub(crate) fn is_raw(&self) -> bool {
        matches!(self.protocol(), Some("raw"))
    }

    /// A Sakura AI Engine endpoint speaks VOICEVOX under `/tts/v1`.
    pub(crate) fn is_sakura_voicevox(&self) -> bool {
        matches!(self.protocol(), Some("voicevox" | "sakura"))
    }

    /// Resolves one request path, defaulting when the options do not name it.
    pub(crate) fn path_or(&self, value: Option<&String>, default: &str) -> String {
        match value.map(String::as_str).map(str::trim) {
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

    pub(crate) fn path(&self, default: &str) -> String {
        self.path_or(self.path.as_ref(), default)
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
        let options = Options::parse(&connection("")).unwrap();
        assert!(options.protocol().is_none());
        assert!(!options.is_raw());
        assert_eq!(
            options.path("/audio/transcriptions"),
            "/audio/transcriptions"
        );
    }

    #[test]
    fn raw_and_sakura_protocols_are_recognized() {
        let raw = Options::parse(&connection(r#"{"protocol":"raw"}"#)).unwrap();
        assert!(raw.is_raw());
        assert!(!raw.is_sakura_voicevox());
        let sakura = Options::parse(&connection(r#"{"protocol":"voicevox"}"#)).unwrap();
        assert!(sakura.is_sakura_voicevox());
        assert!(!sakura.is_raw());
    }

    #[test]
    fn a_named_path_gains_its_leading_slash() {
        let options = Options::parse(&connection(r#"{"path":"asr"}"#)).unwrap();
        assert_eq!(options.path("/audio/transcriptions"), "/asr");
        let options = Options::parse(&connection(r#"{"path":"/asr"}"#)).unwrap();
        assert_eq!(options.path("/audio/transcriptions"), "/asr");
    }

    #[test]
    fn options_that_are_not_json_are_refused() {
        assert!(Options::parse(&connection("not json")).is_err());
    }
}
