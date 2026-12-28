//! A server that takes a bare recording and answers its words: the `raw` adapter,
//! found on the local engines that describe no protocol of their own.

use crate::{
    model::{adapters::RAW, server::Server},
    settings::Values,
};
use anyhow::{Context as _, Result};
use bytes::Bytes;
use ene_rpc::ModelProvider;

/// A transcription answer is text, so it is bounded like one.
const MAX_TEXT_BYTES: usize = 1024 * 1024;

/// A server that takes a bare recording and answers its words.
#[derive(Clone)]
pub(crate) struct Raw {
    server: Server,
    /// The path a recording is posted to, as the connection's settings name it.
    path: String,
}

impl Raw {
    pub(crate) fn new(server: Server, provider: &ModelProvider) -> Self {
        let declared = RAW.settings();
        let path = Values::of(&declared, &provider.settings).text("path");
        Self {
            server,
            path: format!("/{}", path.trim_start_matches('/')),
        }
    }

    /// The recording the endpoint takes, and the text it answers it with.
    pub(super) async fn transcribe(&self, wav: Vec<u8>) -> Result<String> {
        let request = http::Request::post(format!("{}{}", self.server.base(), self.path))
            .header(http::header::CONTENT_TYPE, "application/octet-stream")
            .header(http::header::ACCEPT, "text/plain")
            .body(Bytes::from(wav))?;
        let body = self.server.fetch(request, MAX_TEXT_BYTES).await?;
        let text = std::str::from_utf8(&body).context("the transcript is not UTF-8")?;
        Ok(text.trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{answers, provider, serve};
    use axum::{Router, body::Bytes as Recorded, routing::post};

    fn raw(endpoint: &str, settings: &[(&str, &str)]) -> Result<Raw> {
        let provider = ModelProvider {
            settings: answers(settings),
            ..provider("raw", endpoint)
        };
        let http = crate::net::client_builder().build()?;
        let server = Server::new(RAW, endpoint, None, http, None)?;
        Ok(Raw::new(server, &provider))
    }

    /// The path the connection names, with or without its slash, and the default
    /// its field declares.
    #[test]
    fn the_path_comes_from_the_settings_the_adapter_declares() -> Result<()> {
        for (settings, path) in [
            (&[][..], "/asr"),
            (&[("path", "listen")], "/listen"),
            (
                &[("path", "/audio/transcriptions")],
                "/audio/transcriptions",
            ),
        ] {
            assert_eq!(raw("http://127.0.0.1:8080", settings)?.path, path);
        }
        Ok(())
    }

    /// The recording goes to the named path as a bare WAV body, and the words
    /// come back trimmed.
    #[tokio::test]
    async fn a_recording_goes_to_the_named_path_and_its_words_come_back() -> Result<()> {
        async fn asr(body: Recorded) -> String {
            assert!(body.starts_with(b"RIFF"), "a WAV body");
            "  こんにちは  \n".to_owned()
        }
        let (_serving, base) = serve(Router::new().route("/listen", post(asr))).await?;
        let recording = crate::voice::wav::encode_wav(16_000, &[0; 8]);
        let heard = raw(&base, &[("path", "listen")])?
            .transcribe(recording)
            .await?;
        assert_eq!(heard, "こんにちは");
        Ok(())
    }
}
