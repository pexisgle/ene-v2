//! How a server of the host's own hears a recording. Every other server takes the
//! transcription route Rig asks it for, so only the host's own dialects are
//! listed here.

use crate::{
    local::catalog::Engine,
    model::{Settings, server::Server},
};
use anyhow::{Context as _, Result};
use rig_core::http_client::multipart::MultipartForm;
use std::time::Duration;
use tokio::time::timeout;

/// A transcription answer is text, so it is bounded like one.
const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// How long a server may take to hear one recording.
const TIMEOUT: Duration = Duration::from_secs(120);
/// Where a server hears a recording unless it has a route of its own.
const TRANSCRIPTIONS: &str = "/audio/transcriptions";

pub(super) async fn hear(
    engine: Engine,
    server: &Server,
    id: &str,
    settings: &Settings,
    wav: Vec<u8>,
) -> Result<String> {
    let language = settings.language.as_deref();
    let (path, fields) = match engine {
        // llama.cpp: the transcription route, and no prompt, since some models echo it back.
        Engine::Llama => (
            TRANSCRIPTIONS,
            [("model", id), ("response_format", "json")]
                .into_iter()
                .chain(language.map(|language| ("language", language)))
                .collect(),
        ),
        // whisper.cpp: its own route, which always names a language.
        Engine::Whisper => (
            "/inference",
            vec![
                ("response_format", "json"),
                ("temperature", "0"),
                ("language", language.unwrap_or("auto")),
            ],
        ),
        Engine::Speech => (TRANSCRIPTIONS, speech_fields(language, &settings.keywords)),
        // The host's voice engine only speaks, so a role it does not serve is
        // refused rather than attempted.
        Engine::Voicevox => anyhow::bail!("role requires a transcription model"),
    };
    // The answer is read past the wrapper Qwen3-ASR may put around it, which no other engine writes.
    let text = form(server, path, &fields, wav).await?;
    Ok(asr_text(&text).to_owned())
}

fn asr_text(text: &str) -> &str {
    let text = text
        .rsplit_once("<asr_text>")
        .map_or(text, |(_, rest)| rest)
        .trim();
    text.strip_suffix("</asr_text>").unwrap_or(text).trim()
}

/// The form fields a speech.cpp transcription carries. No `model` field is sent:
/// the server answers 404 when a name does not match the GGUF's internal id.
fn speech_fields<'a>(
    language: Option<&'a str>,
    keywords: &'a [String],
) -> Vec<(&'static str, &'a str)> {
    let mut fields: Vec<(&'static str, &'a str)> = vec![("response_format", "json")];
    if let Some(language) = language {
        fields.push(("language", language));
    }
    keywords
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|keyword| !keyword.is_empty() && !keyword.contains(['\n', '\r']))
        .for_each(|keyword| fields.push(("keywords[]", keyword)));
    fields
}

/// Sends one recording with `fields` beside it, and reads what the server heard.
async fn form(
    server: &Server,
    path: &str,
    fields: &[(&str, &str)],
    wav: Vec<u8>,
) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct Reply {
        text: String,
    }
    let mut form = MultipartForm::new();
    for (name, value) in fields {
        form = form.text(*name, *value);
    }
    let (boundary, body) = form
        .file("file", "input.wav", "audio/wav".parse()?, wav)
        .encode();
    let request = http::Request::post(format!("{}{path}", server.base()))
        .header(
            http::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)?;
    let body = timeout(TIMEOUT, server.fetch(request, MAX_TEXT_BYTES)).await??;
    let reply: Reply = serde_json::from_slice(&body).context("the transcript is not JSON")?;
    Ok(reply.text.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_qwen3_asr_header_is_removed() {
        assert_eq!(
            asr_text("language Japanese<asr_text>こんにちは"),
            "こんにちは"
        );
        assert_eq!(asr_text("<asr_text> hello </asr_text>"), "hello");
        assert_eq!(asr_text("plain text"), "plain text");
        assert_eq!(asr_text("language None<asr_text>"), "");
    }

    /// speech.cpp rejects a model name that does not match the GGUF it holds, so
    /// none is sent, and a hint that fits on no single line is never sent either.
    #[test]
    fn speech_fields_carry_no_model_and_only_one_line_keywords() {
        let keywords: Vec<String> = [
            "ene",
            "  坂本さん  ",
            "",
            "   ",
            "two\nlines",
            "carriage\rreturn",
        ]
        .iter()
        .map(|keyword| (*keyword).to_owned())
        .collect();
        let fields = speech_fields(Some("ja"), &keywords);
        assert_eq!(fields[0], ("response_format", "json"));
        assert!(fields.contains(&("language", "ja")));
        assert!(fields.contains(&("keywords[]", "ene")));
        assert!(fields.contains(&("keywords[]", "坂本さん")));
        assert_eq!(
            fields
                .iter()
                .filter(|(name, _)| *name == "keywords[]")
                .count(),
            2
        );
        assert!(!fields.iter().any(|(name, _)| *name == "model"));
        assert_eq!(speech_fields(None, &[]), vec![("response_format", "json")]);
    }
}
