#![expect(
    clippy::expect_used,
    reason = "test helpers outside #[test] bodies panic on mock server setup failure"
)]

//! Behavior tests for the provider plugin, driven through the `ModelProvider`
//! contract against a local mock HTTP server.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri, header, header::CONTENT_TYPE};
use axum::response::IntoResponse;
use axum::routing::{MethodRouter, get, post};
use ene_domain::settings::SettingType;
use ene_domain::types::Modality::{self, *};
use ene_domain::types::{EmbeddingPurpose, ModelPriority, ToolDef};
use ene_plugin_abi::host::{HostPlugin, LanguageDeltaSink, ModelProvider};
use ene_plugin_abi::model::{
    AssistantContent, AssistantMessage, EmbeddingRequest, FinishReason, LanguageRequest, Message,
    ProviderConnectionConfig, ProviderError, ProviderErrorKind, SttRequest, ToolChoice, TtsRequest,
    UserContent,
};
use ene_plugin_providers::CloudProvidersPlugin;
use serde_json::{Value, json};

/// The requests a mock server recorded: headers and body of each POST.
type Asked = Arc<Mutex<Vec<(HeaderMap, Bytes)>>>;

/// The query strings and bodies a mock server recorded.
type Queries = Arc<Mutex<Vec<(String, Bytes)>>>;

/// A chat-completions stream: two text deltas, one tool call, a finish
/// reason and a usage chunk, one line per chunk.
const STREAM: &str = concat!(
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"},\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"search\",\"arguments\":\"{\\\"q\\\":\\\"rust\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n",
    "data: [DONE]\n\n",
);

/// A stream that ends in a finish reason outside the normalized vocabulary.
const UNKNOWN_FINISH_STREAM: &str = concat!(
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"},\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"pause\"}]}\n\n",
    "data: [DONE]\n\n",
);

/// Two embedding vectors, as an OpenAI-shaped embeddings answer.
const EMBEDDINGS: &str = r#"{"object":"list","model":"emb","data":[{"object":"embedding","index":0,"embedding":[0.1,0.2,0.3]},{"object":"embedding","index":1,"embedding":[0.1,0.2,0.3]}],"usage":{"prompt_tokens":5,"total_tokens":5}}"#;

/// The Anthropic stream the cache-control test answers with.
const ANT_STREAM: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

const JSON: &str = "application/json";

/// A mock server on a random local port, with its base URL.
async fn serve(router: Router) -> anyhow::Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("the mock server stopped: {error}");
        }
    });
    Ok(base)
}

/// A mock answering every POST to `route` with `answer`, recording each
/// request's headers and body. Returns the base URL and the requests.
async fn mock(
    route: &'static str,
    content_type: &'static str,
    answer: &'static [u8],
) -> anyhow::Result<(String, Asked)> {
    let asked = Asked::default();
    let record = Arc::clone(&asked);
    let handler = move |headers: HeaderMap, body: Bytes| {
        let record = Arc::clone(&record);
        async move {
            record.lock().expect("asked lock").push((headers, body));
            let head = [(CONTENT_TYPE, content_type)];
            (StatusCode::OK, head, answer)
        }
    };
    let base = serve(Router::new().route(route, post(handler))).await?;
    Ok((base, asked))
}

/// A mock answering every POST to `route` with an SSE `body`.
async fn sse_mock(route: &'static str, body: &'static str) -> anyhow::Result<(String, Asked)> {
    mock(route, "text/event-stream", body.as_bytes()).await
}

/// A POST route that records each (query, body) and answers `answer`.
fn answering(asked: &Queries, content_type: &'static str, answer: Vec<u8>) -> MethodRouter {
    let asked = Arc::clone(asked);
    post(move |uri: Uri, body: Bytes| {
        let asked = Arc::clone(&asked);
        let answer = answer.clone();
        async move {
            if let Ok(mut asked) = asked.lock() {
                asked.push((uri.query().unwrap_or("").to_owned(), body));
            }
            let head = [(CONTENT_TYPE, content_type)];
            (StatusCode::OK, head, answer)
        }
    })
}

/// The plugin's provider contract.
fn provider(plugin: &CloudProvidersPlugin) -> &dyn ModelProvider {
    plugin.model_provider().expect("provider")
}

/// A connection of `adapter` reaching the mock at `base`.
fn connection(adapter: &str, base: &str, key: Option<&str>) -> ProviderConnectionConfig {
    ProviderConnectionConfig {
        connection_id: "test".into(),
        adapter: adapter.to_owned(),
        endpoint: Some(base.to_owned()),
        api_key: key.map(str::to_owned),
        settings: serde_json::Map::new(),
    }
}

/// One user message asking `text` of the fixture model.
fn language_request(text: &str) -> LanguageRequest {
    LanguageRequest {
        model: "fixture".to_owned(),
        messages: vec![Message::user(text)],
        tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        output_schema: None,
        reasoning: None,
        max_tokens: None,
        temperature: None,
        priority: ModelPriority::Work,
        local_only: false,
        cache_prefix_end: None,
        companion_id: None,
    }
}

/// One read-only tool the fixture model may be offered.
fn tool_def(name: &str) -> ToolDef {
    serde_json::from_value(json!({
        "name": name, "title": name, "description": "searches the fixture index",
        "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}},
        "exposure": "work", "risk": "read_only"
    }))
    .expect("tool")
}

/// One transcription request.
fn stt_request() -> SttRequest {
    SttRequest {
        model: "whisper-1".to_owned(),
        pcm_s16le: vec![1, 0, 2, 0],
        sample_rate: 16_000,
        language: Some("ja".to_owned()),
        priority: ModelPriority::Work,
    }
}

/// One speech request with no voice settings.
fn tts_request(model: &str, text: &str) -> TtsRequest {
    TtsRequest {
        model: model.to_owned(),
        text: text.to_owned(),
        voice_settings: serde_json::Map::new(),
        priority: ModelPriority::Work,
    }
}

/// The authorization header of a request, as text.
fn authorized(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?;
    Some(value.to_str().ok()?.to_owned())
}

/// Collects the deltas a streaming call pushes.
#[derive(Default)]
struct Collector(Mutex<Vec<String>>);

impl LanguageDeltaSink for Collector {
    fn on_text(&self, text: &str) {
        if let Ok(mut deltas) = self.0.lock() {
            deltas.push(text.to_owned());
        }
    }
}

/// A canonical 44-byte-header WAV of the 6 PCM bytes [1, 0, 2, 0, 3, 0] at
/// 24 kHz: RIFF size 42, fmt chunk (PCM, mono, 24000 Hz, 48000 B/s), data 6.
const WAV: &[u8] = b"RIFF\x2a\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\xc0\x5d\x00\x00\x80\xbb\x00\x00\x02\x00\x10\x00data\x06\x00\x00\x00\x01\x00\x02\x00\x03\x00";

/// A compatible server streams text, a tool call and usage through the sink.
#[tokio::test]
async fn a_compatible_server_streams_text_tool_calls_and_usage() -> anyhow::Result<()> {
    let (base, asked) = sse_mock("/v1/chat/completions", STREAM).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = connection("openai_compatible", &format!("{base}/v1"), Some("sk-test"));
    let collector = Arc::new(Collector::default());

    let request = language_request("hi");
    let sink: Option<Arc<dyn LanguageDeltaSink>> = Some(collector.clone());
    let response = provider.language(&conn, request, sink).await?;

    assert_eq!(response.text(), "Hello world");
    assert!(response.message.origin.is_some());
    let usage = response.usage.clone().expect("usage");
    assert_eq!((usage.input_tokens, usage.cached_input_tokens), (11, 0));
    assert_eq!((usage.output_tokens, usage.cost_usd), (7, None));
    assert_eq!(response.finish_reason, Some(FinishReason::ToolCalls));
    let calls = response.tool_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].function.name.as_str(), "search");
    let arguments = Value::Object(calls[0].function.arguments.clone());
    assert_eq!(arguments, json!({"q": "rust"}));
    let content = &response.message.content;
    assert!(content.iter().any(|b| b.native_item().is_some()));

    assert_eq!(*collector.0.lock().unwrap(), ["Hello", " world"]);

    let asked = asked.lock().unwrap();
    assert_eq!(authorized(&asked[0].0).as_deref(), Some("Bearer sk-test"));
    let sent = String::from_utf8_lossy(&asked[0].1);
    assert!(sent.contains("\"model\":\"fixture\""), "{sent}");
    Ok(())
}

/// A past assistant turn goes back exactly as the provider produced it: the
/// next request carries the turn, its call and the tool result answering it.
#[tokio::test]
async fn a_past_assistant_turn_replays_into_the_next_request() -> anyhow::Result<()> {
    let (base, asked) = sse_mock("/v1/chat/completions", STREAM).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = connection("openai_compatible", &format!("{base}/v1"), Some("sk-test"));

    let request = language_request("hi");
    let first = provider.language(&conn, request, None).await?;
    let turn = first.message.clone();
    let call = turn.tool_calls().next().expect("call").clone();

    let mut request = language_request("again");
    // The call replays as a call only where the request declares its tool.
    request.tools = vec![tool_def("search")];
    request.messages = vec![
        Message::user("hi"),
        Message::Assistant(turn),
        Message::tool_result(call.id.clone(), call.function.name.clone(), "sunny"),
        Message::user("again"),
    ];
    provider.language(&conn, request, None).await?;

    let asked = asked.lock().unwrap();
    let sent = String::from_utf8_lossy(&asked[1].1);
    assert!(sent.contains("\"tool_calls\""), "{sent}");
    assert!(sent.contains("\"tool_call_id\":\"call_1\""), "{sent}");
    Ok(())
}

/// `ToolChoice::None` forbids calls but keeps the tool list in the request.
#[tokio::test]
async fn tool_choice_none_keeps_the_tools_in_the_request() -> anyhow::Result<()> {
    let (base, asked) = sse_mock("/v1/chat/completions", STREAM).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = connection("openai_compatible", &format!("{base}/v1"), Some("sk-test"));
    let mut request = language_request("hi");
    request.tools = vec![tool_def("search")];
    request.tool_choice = ToolChoice::None;
    provider.language(&conn, request, None).await?;

    let asked = asked.lock().unwrap();
    let sent = String::from_utf8_lossy(&asked[0].1);
    assert!(sent.contains("\"tool_choice\":\"none\""), "{sent}");
    assert!(sent.contains("\"tools\""), "{sent}");
    assert!(sent.contains("\"name\":\"search\""), "{sent}");
    Ok(())
}

/// The `api_mode` choice selects the completion route, keyless included.
#[tokio::test]
async fn the_api_mode_choice_selects_the_completion_route() -> anyhow::Result<()> {
    let paths = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&paths);
    let router = Router::new().fallback(move |uri: Uri| {
        let record = Arc::clone(&record);
        async move {
            record.lock().unwrap().push(uri.path().to_owned());
            StatusCode::BAD_REQUEST
        }
    });
    let base = serve(router).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let modes = [
        ("chat_completions", "/v1/chat/completions"),
        ("responses", "/v1/responses"),
    ];
    for (mode, path) in modes {
        let mut conn = connection("openai_compatible", &format!("{base}/v1"), None);
        conn.settings.insert("api_mode".to_owned(), json!(mode));
        let request = language_request("hi");
        let result = provider.language(&conn, request, None).await;
        assert!(result.is_err(), "{mode}");
        let guard = paths.lock().unwrap();
        let last = guard.last().map(String::as_str);
        assert_eq!(last, Some(path), "{mode}");
    }
    Ok(())
}

/// The output schema travels in the request as a JSON-schema response format;
/// a value that is not a schema fails the call before any request is sent.
#[tokio::test]
async fn the_output_schema_is_forwarded_and_an_invalid_one_refused() -> anyhow::Result<()> {
    let (base, asked) = sse_mock("/v1/chat/completions", STREAM).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = connection("openai_compatible", &format!("{base}/v1"), Some("sk-test"));

    let mut request = language_request("hi");
    request.output_schema = Some(json!({
        "type": "object",
        "properties": { "answer": { "type": "string" } },
        "required": ["answer"],
    }));
    provider.language(&conn, request, None).await?;

    let sent = {
        let recorded = asked.lock().unwrap();
        String::from_utf8_lossy(&recorded[0].1).into_owned()
    };
    assert!(sent.contains("\"response_format\""), "{sent}");
    assert!(sent.contains("\"json_schema\""), "{sent}");
    assert!(sent.contains("\"answer\""), "{sent}");

    let mut request = language_request("hi");
    request.output_schema = Some(json!("not a schema"));
    let Err(error) = provider.language(&conn, request, None).await else {
        panic!("an invalid schema was accepted");
    };
    assert_eq!(error.kind, ProviderErrorKind::Other);
    assert!(error.message.contains("output schema"));
    assert_eq!(asked.lock().unwrap().len(), 1);
    Ok(())
}

/// A finish reason outside the normalized vocabulary keeps the provider's
/// own spelling.
#[tokio::test]
async fn an_unknown_finish_reason_keeps_the_providers_spelling() -> anyhow::Result<()> {
    let (base, _asked) = sse_mock("/v1/chat/completions", UNKNOWN_FINISH_STREAM).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = connection("openai_compatible", &format!("{base}/v1"), Some("sk-test"));

    let request = language_request("hi");
    let response = provider.language(&conn, request, None).await?;

    let pause = Some(FinishReason::Other("pause".to_owned()));
    assert_eq!(response.finish_reason, pause);
    Ok(())
}

/// Embedding vectors land in a space named by adapter, endpoint and model:
/// a different key changes nothing, a different model does.
#[tokio::test]
async fn embedding_space_id_ignores_the_api_key() -> anyhow::Result<()> {
    let keys = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&keys);
    let router = Router::new().route(
        "/v1/embeddings",
        post(move |headers: HeaderMap, _body: Bytes| {
            let record = Arc::clone(&record);
            async move {
                record.lock().unwrap().push(authorized(&headers));
                let head = [(CONTENT_TYPE, JSON)];
                (StatusCode::OK, head, EMBEDDINGS)
            }
        }),
    );
    let base = serve(router).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = |key: Option<&str>| connection("openai_compatible", &format!("{base}/v1"), key);
    let req = |model: &str| EmbeddingRequest {
        model: model.to_owned(),
        input: vec!["a".to_owned(), "b".to_owned()],
        purpose: EmbeddingPurpose::Document,
        priority: ModelPriority::Work,
        local_only: false,
    };

    let a = conn(Some("sk-a"));
    let first = provider.embedding(&a, req("emb")).await?;
    let second = provider.embedding(&conn(Some("sk-b")), req("emb")).await?;
    let other = provider.embedding(&a, req("other")).await?;

    assert_eq!(first.space_id, second.space_id);
    assert_ne!(first.space_id, other.space_id);
    assert_eq!(first.vectors.len(), 2);
    assert!((first.vectors[0][0] - 0.1).abs() < 1e-6);
    let keys = keys.lock().unwrap();
    assert_eq!(keys.len(), 3);
    assert_eq!(keys[0].as_deref(), Some("Bearer sk-a"));
    assert_eq!(keys[1].as_deref(), Some("Bearer sk-b"));
    Ok(())
}

/// Listing and probing report the status alone: a 401 body that echoes the
/// key never reaches an error, a probe detail or Debug output.
#[tokio::test]
async fn listing_and_probing_never_leak_the_key() -> anyhow::Result<()> {
    let router = Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            let good = authorized(&headers).as_deref() == Some("Bearer sk-good");
            let (status, body) = if good {
                (StatusCode::OK, json!({"data":[{"id":"m1"},{"id":"m2"}]}))
            } else {
                (StatusCode::UNAUTHORIZED, json!({"error":"sk-bad"}))
            };
            (status, axum::Json(body)).into_response()
        }),
    );
    let base = serve(router).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let good = connection("openai_compatible", &format!("{base}/v1"), Some("sk-good"));
    let bad = connection("openai_compatible", &format!("{base}/v1"), Some("sk-bad"));

    let models = provider.list_models(&good).await?;
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "m1");

    let probe = provider.probe(&good).await?;
    assert!(probe.reachable);
    assert_eq!(probe.models.len(), 2);

    let error = provider.list_models(&bad).await.expect_err("bad key");
    assert!(error.message.contains("401"));
    assert!(!error.message.contains("sk-bad"));

    let probe = provider.probe(&bad).await?;
    assert!(!probe.reachable);
    let detail = probe.detail.unwrap_or_default();
    assert!(detail.contains("401"));
    assert!(!detail.contains("sk-bad"));

    let debug = format!("{plugin:?}");
    assert!(!debug.contains("sk-good") && !debug.contains("sk-bad"));
    Ok(())
}

/// The key and the body every failing mock echoes.
const KEY: &str = "sk-secret-fixture";
const LEAK: &str = "the provider says: sk-secret-fixture";

/// A mock that answers `status` with `Retry-After: 7` and a body naming the key.
async fn failing(status: StatusCode) -> anyhow::Result<ProviderConnectionConfig> {
    let router = Router::new().fallback(move || async move {
        let body = format!("{{\"error\": \"{LEAK}\"}}");
        (status, [(header::RETRY_AFTER, "7")], body)
    });
    let base = serve(router).await?;
    Ok(connection(
        "openai_compatible",
        &format!("{base}/v1"),
        Some(KEY),
    ))
}

/// The failure is of `kind`, carrying neither the key nor the provider's body.
fn assert_failure(error: &ProviderError, kind: ProviderErrorKind) {
    assert_eq!(error.kind, kind, "{}", error.message);
    assert!(!error.message.contains(KEY), "{}", error.message);
    assert!(!error.message.contains(LEAK), "{}", error.message);
}

/// Every failure kind is named, on a language call through Rig and on a
/// listing call through our HTTP client, and a rate limit keeps the wait.
#[tokio::test]
async fn every_failure_kind_is_named_and_keeps_the_retry_after_wait() -> anyhow::Result<()> {
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    for (status, kind) in [
        (StatusCode::UNAUTHORIZED, ProviderErrorKind::Auth),
        (StatusCode::FORBIDDEN, ProviderErrorKind::Auth),
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            ProviderErrorKind::ContextOverflow,
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            ProviderErrorKind::RateLimited,
        ),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            ProviderErrorKind::RateLimited,
        ),
        (StatusCode::INTERNAL_SERVER_ERROR, ProviderErrorKind::Other),
    ] {
        let conn = failing(status).await?;
        let request = language_request("hi");
        let result = provider.language(&conn, request, None).await;
        let language_error = result.expect_err("refused");
        let result = provider.list_models(&conn).await;
        let listing_error = result.expect_err("refused");
        let result = provider.stt(&conn, stt_request()).await;
        let stt_error = result.expect_err("refused");
        let result = provider.tts(&conn, tts_request("tts", "hi")).await;
        let tts_error = result.expect_err("refused");
        let wait = (kind == ProviderErrorKind::RateLimited).then_some(7_000);
        for error in [&language_error, &listing_error, &stt_error, &tts_error] {
            assert_failure(error, kind);
            assert_eq!(error.retry_after_ms, wait, "{status}");
        }
    }
    // A port nothing listens on is the provider being unreachable.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dead = format!("http://{}", listener.local_addr()?);
    drop(listener);
    let conn = connection("openai_compatible", &format!("{dead}/v1"), Some(KEY));
    let request = language_request("hi");
    let result = provider.language(&conn, request, None).await;
    let error = result.expect_err("nothing listens");
    assert_eq!(error.kind, ProviderErrorKind::Unreachable);
    Ok(())
}

/// An OpenAI-shaped speech call posts the text and reads the answer's raw
/// PCM at the wire rate.
#[tokio::test]
async fn openai_speech_posts_the_text_and_reads_the_pcm() -> anyhow::Result<()> {
    let pcm: &'static [u8] = &[1, 0, 2, 0, 3, 0];
    let (base, asked) = mock("/v1/audio/speech", "audio/pcm", pcm).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = connection("openai", &format!("{base}/v1"), Some("sk-test"));

    let response = provider.tts(&conn, tts_request("tts-1", "hello")).await?;

    assert_eq!(response.pcm_s16le.as_slice(), pcm);
    assert_eq!(response.sample_rate, 24_000);
    let asked = asked.lock().unwrap();
    let sent = String::from_utf8_lossy(&asked[0].1);
    assert!(sent.contains("\"model\":\"tts-1\""), "{sent}");
    assert!(sent.contains("\"input\":\"hello\""), "{sent}");
    assert!(sent.contains("\"voice\":\"alloy\""), "{sent}");
    Ok(())
}

/// A Gemini speech call posts an interaction and reads the inline audio item.
#[tokio::test]
async fn gemini_speech_posts_an_interaction_and_reads_the_audio() -> anyhow::Result<()> {
    // The interaction's last audio item; `data` is base64 of [1, 0, 2, 0, 3, 0].
    let answer =
        r#"{"steps":[{"type":"model_output","content":[{"type":"audio","data":"AQACAAMA"}]}]}"#;
    let (base, asked) = mock("/v1beta/interactions", JSON, answer.as_bytes()).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = connection("gemini", &base, Some("sk-test"));

    let response = provider.tts(&conn, tts_request("tts", "hello")).await?;

    assert_eq!(response.pcm_s16le, vec![1, 0, 2, 0, 3, 0]);
    assert_eq!(response.sample_rate, 24_000);
    let asked = asked.lock().unwrap();
    let key = asked[0]
        .0
        .get("x-goog-api-key")
        .and_then(|v| v.to_str().ok());
    assert_eq!(key, Some("sk-test"));
    let sent = String::from_utf8_lossy(&asked[0].1);
    assert!(sent.contains("\"model\":\"tts\""), "{sent}");
    assert!(sent.contains("Kore"), "{sent}");
    Ok(())
}

/// A VOICEVOX engine speaks through the two-step query and synthesis, and
/// the WAV answer reaches the caller as raw 24 kHz PCM.
#[tokio::test]
async fn voicevox_tts_runs_query_then_synthesis() -> anyhow::Result<()> {
    let asked = Queries::default();
    let query_answer = br#"{"speedScale":1.0}"#.to_vec();
    let router = Router::new()
        .route("/audio_query", answering(&asked, JSON, query_answer))
        .route("/synthesis", answering(&asked, "audio/wav", WAV.to_vec()));
    let base = serve(router).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = connection("voicevox", &base, None);
    let mut request = tts_request("voicevox", "hello");
    request
        .voice_settings
        .insert("speaker".to_owned(), json!("3"));

    let response = provider.tts(&conn, request).await?;

    assert_eq!(response.pcm_s16le, vec![1, 0, 2, 0, 3, 0]);
    assert_eq!(response.sample_rate, 24_000);
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    let query = &asked[0].0;
    assert!(query.contains("speaker=3") && query.contains("text=hello"));
    assert!(asked[1].0.contains("speaker=3"));
    let body = String::from_utf8_lossy(&asked[1].1);
    assert!(body.contains("\"speedScale\":1.0"));
    Ok(())
}

/// An OpenAI transcription call uploads the recording as a WAV multipart
/// form and reads the transcript.
#[tokio::test]
async fn openai_stt_uploads_a_wav_and_reads_the_transcript() -> anyhow::Result<()> {
    let answer = "{\"text\": \"こんにちは\"}";
    let (base, asked) = mock("/v1/audio/transcriptions", JSON, answer.as_bytes()).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = connection("openai", &format!("{base}/v1"), Some("sk-test"));
    let request = stt_request();

    let response = provider.stt(&conn, request).await?;

    assert_eq!(response.text, "こんにちは");
    assert!((response.duration_seconds - 0.000_125).abs() < 1e-9);
    let asked = asked.lock().unwrap();
    let head = asked[0].0.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());
    assert!(head.unwrap_or("").starts_with("multipart/form-data"));
    let body = &asked[0].1;
    assert!(body.windows(4).any(|w| w == b"RIFF"));
    assert!(body.windows(4).any(|w| w == [1, 0, 2, 0]));
    let text = String::from_utf8_lossy(body);
    assert!(text.contains("whisper-1"), "{text}");
    Ok(())
}

/// The descriptor declares every standard adapter with the settings fields
/// and modalities each asks for, and stores no conversation data.
#[test]
fn the_descriptor_declares_every_adapter() {
    let descriptor = CloudProvidersPlugin::new().descriptor();
    assert_eq!(descriptor.id.as_str(), "ene.providers");
    assert!(!descriptor.stores_conversation_data);
    const FOUR: &[Modality] = &[Language, Embedding, Stt, Tts];
    const ROUTE_KEYS: &[&str] = &["endpoint", "api_key", "api_mode"];
    const KEY_ONLY: &[&str] = &["endpoint", "api_key"];
    let expected: [(&str, &[&str], &[Modality]); 8] = [
        ("openai", ROUTE_KEYS, FOUR),
        ("openai_compatible", ROUTE_KEYS, FOUR),
        ("openrouter", KEY_ONLY, &[Language, Embedding]),
        ("anthropic", KEY_ONLY, &[Language]),
        ("gemini", KEY_ONLY, &[Language, Embedding, Tts]),
        ("sakura", KEY_ONLY, &[Language, Embedding]),
        ("voicevox", &["endpoint"], &[Tts]),
        ("raw_stt", &["endpoint", "api_key", "path"], &[Stt]),
    ];
    assert_eq!(descriptor.providers.len(), expected.len());
    for (decl, &(id, keys, modalities)) in descriptor.providers.iter().zip(expected.iter()) {
        assert_eq!(decl.id.as_str(), id);
        let actual: Vec<&str> = decl.settings.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(actual.as_slice(), keys, "{id}");
        assert_eq!(decl.modalities.as_slice(), modalities, "{id}");
        for field in &decl.settings {
            let secret = field.kind == SettingType::Secret;
            assert_eq!(secret, field.key == "api_key", "{id}: {}", field.key);
        }
    }
    let settings = &descriptor.providers[0].settings;
    let choices = settings.iter().any(|f| !f.choices.is_empty());
    assert!(choices, "api_mode offers choices");
}

/// Anthropic cache control sits at `cache_prefix_end`: on the last stable
/// turn before the dynamic context, never hoisted into the system block.
#[tokio::test]
async fn anthropic_places_cache_control_at_cache_prefix_end() -> anyhow::Result<()> {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let record = Arc::clone(&captured);
    let router = Router::new().route(
        "/v1/messages",
        post(move |body: Bytes| {
            let record = Arc::clone(&record);
            async move {
                if let Ok(parsed) = serde_json::from_slice::<Value>(&body) {
                    record.lock().unwrap().push(parsed);
                }
                let head = [(CONTENT_TYPE, "text/event-stream")];
                (StatusCode::OK, head, ANT_STREAM)
            }
        }),
    );
    let base = serve(router).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = provider(&plugin);
    let conn = connection("anthropic", &base, Some("sk-ant-test"));
    let mut request = language_request("what now?");
    request.model = "claude-sonnet-4-6".to_owned();
    request.cache_prefix_end = Some(2);
    let hello = AssistantContent::text("hello!");
    request.messages = vec![
        Message::system("stable profile"),
        Message::user("hi"),
        Message::Assistant(AssistantMessage::new(vec![hello])),
        Message::User {
            content: vec![
                UserContent::text("[runtime]\nnow=1"),
                UserContent::text("what now?"),
            ],
        },
    ];

    provider.language(&conn, request, None).await?;

    let sent = captured.lock().unwrap().pop().expect("captured");
    assert_eq!(sent["system"].as_array().map(Vec::len), Some(1));
    let system = sent["system"][0]["text"].as_str().unwrap_or_default();
    assert!(!system.contains("now=1"));
    let cache = &sent["messages"][1]["content"][0]["cache_control"]["type"];
    assert_eq!(cache, &json!("ephemeral"));
    Ok(())
}
