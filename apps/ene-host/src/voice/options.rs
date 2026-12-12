//! The speech options a connection carries in its `options_json`.
//!
//! A raw transcription endpoint names its path here, and a local VOICEVOX
//! connection may name the engine executable to start. How a model is used
//! (language, keywords, extra request fields) is the assignment's own.

use crate::error::invalid;
use anyhow::Result;
use ene_rpc::Connection;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Options {
    pub(crate) path: Option<String>,
    pub(crate) engine_path: Option<std::path::PathBuf>,
    /// Whether the local VOICEVOX engine may lift its work onto the GPU; the
    /// engine's own build decides when the options do not.
    pub(crate) use_gpu: Option<bool>,
}

impl Options {
    pub(crate) fn parse(connection: &Connection) -> Result<Self> {
        let options = connection.options_json.trim();
        if options.is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(options).map_err(|_| invalid("invalid speech connection options"))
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
        }
        let options = Options::parse(&connection(r#"{"use_gpu":true}"#)).unwrap();
        assert_eq!(options.use_gpu, Some(true));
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
