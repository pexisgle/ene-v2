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
        let options = Options::parse(&connection("")).unwrap();
        assert_eq!(
            options.path("/audio/transcriptions"),
            "/audio/transcriptions"
        );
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
