//! How a server on OpenAI's protocol is asked to speak: a sentence at a time, or
//! a whole utterance it is told as it is written.
//!
//! The second is the WebSocket vLLM-Omni serves beside the first, which takes
//! what a request says once and the text in pieces.

use super::SampleStream;
use crate::{
    error::{Reason, reject},
    model::{Settings, server::Server},
    settings::{self, Values},
    voice::{Voice, WIRE_RATE, wav},
};
use anyhow::Result;
use ene_rpc::SettingField;
use futures_util::{SinkExt as _, StreamExt as _};
use reqwest_websocket::Message;
use rig_core::http_client::StreamingResponse;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

/// The voice a server speaks in when the character names none.
const DEFAULT_VOICE: &str = "alloy";

/// What a voice of a server on OpenAI's speech protocol may say: how fast it
/// speaks, and how it is told to.
pub(crate) fn speech_settings() -> Vec<SettingField> {
    vec![
        settings::number("speed", "速さ", "1", 0.25..=4.0),
        settings::text("instructions", "話し方の指示", ""),
    ]
}

/// What a request for speech says beside its text: the assignment's own fields,
/// then what the voice says of what is `declared`, and last what only the request
/// itself decides.
pub(super) fn request(
    id: &str,
    model: &Settings,
    voice: &Voice,
    declared: &[SettingField],
) -> Map<String, Value> {
    let mut request = model.extra_body.clone();
    request.extend(Values::of(declared, &voice.settings).said());
    request.insert("model".into(), id.into());
    request.insert("voice".into(), voice.speaker_or(DEFAULT_VOICE).into());
    request.insert("response_format".into(), "pcm".into());
    request
}

/// One sentence, as the server speaks it.
pub(super) async fn say(
    server: &Server,
    mut request: Map<String, Value>,
    text: &str,
) -> Result<StreamingResponse> {
    request.insert("input".into(), text.into());
    let request = http::Request::post(format!("{}/audio/speech", server.base()))
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&request)?.into())?;
    server.send(request).await
}

/// What the server says of the audio it sends. The rest it may say is its own
/// affair.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum Event {
    #[serde(rename = "audio.start")]
    Start { sample_rate: Option<u32> },
    #[serde(rename = "audio.done")]
    Done {
        #[serde(default)]
        error: bool,
    },
    #[serde(rename = "error")]
    Error,
    #[serde(rename = "session.done")]
    Finished,
    #[serde(other)]
    Other,
}

/// One utterance, told as its `sentences` arrive. Dropping the audio closes the
/// socket, which stops the server.
pub(super) fn converse(
    server: &Server,
    mut request: Map<String, Value>,
    mut sentences: mpsc::UnboundedReceiver<String>,
) -> SampleStream<'_> {
    let stopped = || reject(Reason::ProviderUnavailable);
    let told = |message: Value| Message::Text(message.to_string());
    async_stream::try_stream! {
        let mut socket = server.socket("/audio/speech/stream").await?;
        // Each sentence is spoken once it is whole, unless the assignment asks
        // the model to do better.
        request.entry("split_granularity").or_insert("sentence".into());
        request.insert("type".into(), "session.config".into());
        request.insert("stream_audio".into(), true.into());
        socket.send(told(request.into())).await.map_err(|_| stopped())?;
        let mut writing = true;
        let mut audio = wav::Reader::raw(WIRE_RATE);
        loop {
            let heard = tokio::select! {
                text = sentences.recv(), if writing => {
                    writing = text.is_some();
                    let input = match text {
                        Some(text) => json!({"type": "input.text", "text": text}),
                        None => json!({"type": "input.done"}),
                    };
                    // A socket that closed says so when it is read.
                    let _closed = socket.send(told(input)).await;
                    continue;
                }
                heard = socket.next() => heard,
            };
            match heard {
                Some(Ok(Message::Binary(piece))) => {
                    if let Some(pcm) = audio.push(&piece)? {
                        yield pcm;
                    }
                }
                Some(Ok(Message::Text(event))) => match serde_json::from_str(&event)? {
                    Event::Start { sample_rate } => {
                        audio = wav::Reader::raw(sample_rate.unwrap_or(WIRE_RATE));
                    }
                    Event::Error | Event::Done { error: true } => {
                        Err(reject(Reason::ProviderRejectedRequest))?;
                    }
                    Event::Finished => break,
                    Event::Done { error: false } | Event::Other => {}
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close { .. }) | Err(_)) | None => Err(stopped())?,
            }
        }
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::Model,
        testing::{answers, connection_to, models, provider, selection, serve},
        voice::Pcm,
    };
    use anyhow::Context as _;
    use axum::{Json, Router, body::Body, routing::post};
    use bytes::Bytes;
    use ene_rpc::{ModelSelection, model_selection::Role};
    use parking_lot::Mutex;
    use std::{sync::Arc, time::Duration};
    use tokio::{sync::Notify, time::timeout};

    /// The speech model the server at `base` serves.
    async fn model(base: &str, settings: &[(&str, &str)]) -> Result<Model> {
        let provider = provider("openai-compatible", &format!("{base}/v1"));
        let selection = ModelSelection {
            settings: answers(settings),
            ..selection(Role::Synthesis, "fixture", "fixture")
        };
        let connection = connection_to("fixture", provider);
        models().await?.model(selection, connection).await
    }

    /// The server sends the second half of its answer only once the first arrived,
    /// split in the middle of a sample.
    #[tokio::test]
    async fn a_streamed_answer_arrives_before_the_server_has_finished_it() -> Result<()> {
        let heard = Arc::new(Notify::new());
        let first_heard = Arc::clone(&heard);
        let speech = post(async move || {
            Body::from_stream(async_stream::stream! {
                yield Ok::<_, std::io::Error>(Bytes::from_static(&[1, 0, 2]));
                first_heard.notified().await;
                yield Ok(Bytes::from_static(&[0, 3, 0]));
            })
        });
        let (_serving, base) = serve(Router::new().route("/v1/audio/speech", speech)).await?;
        let model = model(&base, &[]).await?;
        let voice = Voice::default();
        let mut parts = model.samples("The speaker fixture is long enough", &voice);
        for expected in [&[1, 0][..], &[2, 0, 3, 0]] {
            let part = timeout(Duration::from_secs(5), parts.next()).await?;
            let part = part.context("the stream ended early")??;
            let expected = Pcm {
                bytes: expected.into(),
                rate: WIRE_RATE,
            };
            assert_eq!(part, expected);
            heard.notify_one();
        }
        let end = timeout(Duration::from_secs(5), parts.next()).await?;
        assert!(end.is_none(), "{end:?}");
        Ok(())
    }

    /// A server of the host's own that carries an engine's switches as they are,
    /// as Irodori-TTS does: the assignment's `extra_body` reaches the request,
    /// while a voice says only what its engine declares.
    #[tokio::test]
    async fn an_assignments_extra_body_reaches_the_request_as_it_is() -> Result<()> {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&asked);
        let speech = post(async move |Json(request): Json<Value>| {
            record.lock().push(request);
            vec![1_u8, 0]
        });
        let (_serving, base) = serve(Router::new().route("/v1/audio/speech", speech)).await?;
        let extra = json!({
            "num_steps": 10,
            "irodori": {"mode": "fast"},
            // What the request says itself stays its own.
            "model": "wrong",
            "input": "wrong",
            "voice": "wrong",
            "response_format": "wav",
        });
        let model = model(&base, &[("extra_body", &extra.to_string())]).await?;
        let tuned = Voice {
            speaker: "fixture-voice".into(),
            settings: answers(&[
                ("speed", "1.25"),
                ("instructions", "gentle"),
                // A setting the engine here never declared is never sent.
                ("num_steps", "12"),
            ])
            .into_iter()
            .collect(),
        };
        let text = "The style fixture is long enough";
        for voice in [tuned, Voice::default()] {
            let parts: Vec<_> = model.samples(text, &voice).collect().await;
            let parts = parts.into_iter().collect::<Result<Vec<_>>>()?;
            assert_eq!(
                parts.into_iter().map(|part| part.bytes).collect::<Vec<_>>(),
                [[1, 0]]
            );
        }
        let asked = std::mem::take(&mut *asked.lock());
        let expected = json!({
            "model": "fixture",
            "input": text,
            "voice": "fixture-voice",
            "response_format": "pcm",
            "speed": 1.25,
            "instructions": "gentle",
            "num_steps": 10,
            "irodori": {"mode": "fast"},
        });
        assert_eq!(asked[0], expected);
        assert_eq!(asked[1].get("instructions"), None, "none were given");
        Ok(())
    }
}
