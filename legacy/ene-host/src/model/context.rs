//! How long a language model's context is, and where the host learned it.
//!
//! No provider is obliged to publish it, so the first source that knows wins:
//! the number a person set on the assignment, what the connection's server
//! reports, what the model is known to be, then a default small enough to be
//! safe.

use super::server::Server;
use ene_rpc::Connection;
use http::{Request, request::Builder};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// The window a language model is assumed to have when nothing knows it: what
/// a modest model reads, rather than a number that would refuse a prompt.
pub(crate) const DEFAULT_CONTEXT_WINDOW: u32 = 16_000;

/// A window outside this range is not a model's: below it no prompt fits, and
/// above it no model goes.
pub(crate) const WINDOW_RANGE: std::ops::RangeInclusive<u32> = 1_024..=10_000_000;

/// How long a server's answer is kept.
const KEPT: Duration = Duration::from_hours(6);

/// How long the host waits for a server to say what one model's context is,
/// across every way it is asked.
const PATIENCE: Duration = Duration::from_secs(5);

/// The most of a server's answer the host reads.
const BODY_LIMIT: usize = 512 * 1024;

/// Where the host learned a context window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// The number a person set on the assignment.
    Manual,
    /// What the connection's server reports.
    Endpoint,
    /// What the model is known to be: its catalog row, or the definition of one
    /// the host runs itself.
    Model,
    /// Nothing knows it, so a modest default stands.
    Default,
}

impl Source {
    /// What the settings page says of a window learned here.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Manual => "手入力",
            Self::Endpoint => "接続先の申告",
            Self::Model => "モデルの仕様",
            Self::Default => "不明のため既定値",
        }
    }
}

/// A context window and where the host learned it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub(crate) tokens: u32,
    pub(crate) source: Source,
}

impl Window {
    /// The first window anyone knows, in the order the sources are trusted.
    pub(crate) fn of(typed: Option<u32>, reported: Option<u32>, known: Option<u32>) -> Self {
        let said = |tokens: Option<u32>, source| tokens.map(|tokens| Self { tokens, source });
        said(typed, Source::Manual)
            .or_else(|| said(reported, Source::Endpoint))
            .or_else(|| said(known, Source::Model))
            .unwrap_or(Self {
                tokens: DEFAULT_CONTEXT_WINDOW,
                source: Source::Default,
            })
    }
}

/// A connection, the revision it was asked at, and the model asked about.
type Asked = (String, i64, String);

/// What the connections' servers said when they were asked, `None` for one that
/// did not say.
///
/// A turn is sized on the actor, where no request may wait, so what a server
/// says is kept here for it.
#[derive(Default)]
pub(crate) struct Reported(parking_lot::Mutex<HashMap<Asked, (Instant, Option<u32>)>>);

impl Reported {
    /// What the server of `connection` said about `model`, if it was asked.
    pub(crate) fn window(&self, connection: &Connection, model: &str) -> Option<u32> {
        self.answer(&asked(connection, model)).flatten()
    }

    /// Asks `server`, which `connection` reaches, how long the context of
    /// `model` is, unless it answered lately.
    pub(crate) async fn ask(&self, connection: &Connection, server: &Server, model: &str) {
        let asked = asked(connection, model);
        if self.answer(&asked).is_none() {
            let window = tokio::time::timeout(PATIENCE, window(server, model)).await;
            let answer = (Instant::now(), window.ok().flatten());
            self.0.lock().insert(asked, answer);
        }
    }

    fn answer(&self, asked: &Asked) -> Option<Option<u32>> {
        let answers = self.0.lock();
        let (at, window) = answers.get(asked)?;
        (at.elapsed() < KEPT).then_some(*window)
    }
}

fn asked(connection: &Connection, model: &str) -> Asked {
    (connection.id.clone(), connection.revision, model.to_owned())
}

/// What a server says the context of `model` is, asked in turn the way each
/// server that says it wants to be asked.
async fn window(server: &Server, model: &str) -> Option<u32> {
    let base = server.base();
    let root = base.strip_suffix("/v1").unwrap_or(base);
    if let Some(list) = read(server, Request::get(format!("{base}/models")), None).await
        && let Some(tokens) = listed(&list, model)
    {
        return Some(tokens);
    }
    // llama.cpp says what it was started with.
    if let Some(props) = read(server, Request::get(format!("{root}/props")), None).await
        && let Some(tokens) = tokens(&props, "/default_generation_settings/n_ctx")
    {
        return Some(tokens);
    }
    let show = Request::post(format!("{root}/api/show"));
    let shown = read(server, show, Some(json!({ "model": model }))).await?;
    ollama(&shown)
}

/// What a server answers one question, when it answers with JSON.
async fn read(server: &Server, request: Builder, body: Option<Value>) -> Option<Value> {
    let body = body.map_or_else(String::new, |body| body.to_string());
    let request = request
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(body.into())
        .ok()?;
    serde_json::from_slice(&server.fetch(request, BODY_LIMIT).await.ok()?).ok()
}

/// What an OpenAI-style model list says of `model`, under whichever name its
/// server uses. What LM Studio loaded a model with comes before the most the
/// model could take.
fn listed(list: &Value, model: &str) -> Option<u32> {
    let is_it = |entry: &&Value| {
        let id = entry["id"].as_str();
        id.is_some_and(|id| id.eq_ignore_ascii_case(model))
    };
    let entry = list["data"].as_array()?.iter().find(is_it)?;
    [
        "/loaded_context_length",
        "/context_length",
        "/max_model_len",
        "/context_window",
        "/max_context_length",
        "/top_provider/context_length",
    ]
    .iter()
    .find_map(|name| tokens(entry, name))
}

/// What Ollama says of a model: the context its parameters load it with, or the
/// longest the model takes.
fn ollama(shown: &Value) -> Option<u32> {
    let parameters = shown["parameters"].as_str().unwrap_or_default();
    let loaded = parameters.lines().find_map(|line| {
        let count = line.strip_prefix("num_ctx")?.trim().parse().ok()?;
        WINDOW_RANGE.contains(&count).then_some(count)
    });
    loaded.or_else(|| {
        let info = shown["model_info"].as_object()?;
        let longest = info
            .iter()
            .find(|(name, _)| name.ends_with(".context_length"));
        tokens(longest?.1, "")
    })
}

/// The token count at `pointer`, when it is one a model could have.
fn tokens(answer: &Value, pointer: &str) -> Option<u32> {
    let count = u32::try_from(answer.pointer(pointer)?.as_u64()?).ok()?;
    WINDOW_RANGE.contains(&count).then_some(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::adapters::COMPATIBLE,
        testing::{provider, serve},
    };
    use axum::{Json, Router, http::StatusCode, http::Uri};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn the_first_source_that_knows_a_window_wins() {
        let (typed, reported, known) = (Some(200_000), Some(128_000), Some(64_000));
        for (window, tokens, source) in [
            (Window::of(typed, reported, known), 200_000, Source::Manual),
            (Window::of(None, reported, known), 128_000, Source::Endpoint),
            (Window::of(None, None, known), 64_000, Source::Model),
            (
                Window::of(None, None, None),
                DEFAULT_CONTEXT_WINDOW,
                Source::Default,
            ),
        ] {
            assert_eq!(window, Window { tokens, source });
        }
    }

    /// A server that answers each path with the JSON `answers` holds for it, and
    /// how many requests it was sent.
    async fn server(
        answers: Value,
    ) -> anyhow::Result<(impl Sized, Server, Connection, Arc<AtomicUsize>)> {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let router = Router::new().fallback(async move |uri: Uri| {
            count.fetch_add(1, Ordering::SeqCst);
            let answer = answers.get(uri.path()).cloned();
            answer.map(Json).ok_or(StatusCode::NOT_FOUND)
        });
        let (serving, base) = serve(router).await?;
        let endpoint = format!("{base}/v1");
        let client = crate::net::client_builder().build()?;
        let server = Server::new(COMPATIBLE, &endpoint, None, client, None)?;
        let connection = Connection {
            id: "compatible".into(),
            revision: 1,
            target: provider("openai-compatible", &endpoint).into(),
            ..Default::default()
        };
        Ok((serving, server, connection, asked))
    }

    /// Each server that reports a window does so in a way of its own.
    #[tokio::test]
    async fn every_server_is_understood_in_its_own_words() -> anyhow::Result<()> {
        let list = |model: Value| json!({"/v1/models": {"data": [{"id": "other"}, model]}});
        for (name, answers, window) in [
            (
                "OpenRouter",
                list(json!({"id": "Model", "context_length": 163_840,
                    "top_provider": {"context_length": 131_072}})),
                Some(163_840),
            ),
            (
                "a gateway that only sizes its provider",
                list(json!({"id": "model", "top_provider": {"context_length": 65_536}})),
                Some(65_536),
            ),
            (
                "vLLM",
                list(json!({"id": "model", "max_model_len": 32_768})),
                Some(32_768),
            ),
            (
                "LM Studio, which loaded less than the model takes",
                list(json!({"id": "model", "max_context_length": 131_072,
                    "loaded_context_length": 8_192})),
                Some(8_192),
            ),
            (
                "llama.cpp",
                json!({"/v1/models": {"data": [{"id": "model"}]},
                    "/props": {"default_generation_settings": {"n_ctx": 16_384}}}),
                Some(16_384),
            ),
            (
                "Ollama, told what to load the model with",
                json!({"/api/show": {"parameters": "stop \"<|end|>\"\nnum_ctx    8192",
                    "model_info": {"llama.context_length": 131_072}}}),
                Some(8_192),
            ),
            (
                "Ollama",
                json!({"/api/show": {"model_info": {"gemma3.context_length": 32_768}}}),
                Some(32_768),
            ),
            (
                "a server with a nonsense number",
                list(json!({"id": "model", "context_length": 16})),
                None,
            ),
            ("a server that says nothing", json!({}), None),
        ] {
            let (_serving, server, ..) = server(answers).await?;
            assert_eq!(super::window(&server, "model").await, window, "{name}");
        }
        Ok(())
    }

    /// A server is asked once about a model, whether or not it had an answer,
    /// and again once its connection changed.
    #[tokio::test]
    async fn a_server_is_asked_once() -> anyhow::Result<()> {
        let answers = json!({"/v1/models": {"data": [{"id": "sized", "context_length": 8_192}]}});
        let (_serving, server, mut connection, asked) = server(answers).await?;
        let reported = Reported::default();
        assert_eq!(reported.window(&connection, "sized"), None);
        for model in ["sized", "silent"] {
            reported.ask(&connection, &server, model).await;
            let requests = asked.load(Ordering::SeqCst);
            reported.ask(&connection, &server, model).await;
            assert_eq!(asked.load(Ordering::SeqCst), requests, "{model}");
        }
        assert_eq!(reported.window(&connection, "sized"), Some(8_192));
        assert_eq!(reported.window(&connection, "silent"), None);
        connection.revision += 1;
        assert_eq!(reported.window(&connection, "sized"), None);
        Ok(())
    }
}
