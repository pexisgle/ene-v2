#![forbid(unsafe_code)]

//! Behavior tests for the provider plugin, driven through the `HostPlugin`
//! contract against a local mock HTTP server.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use ene_domain::id::ConnectionId;
use ene_domain::types::{EmbeddingPurpose, LocalizedText, Modality, Risk, ToolDef, ToolExposure};
use ene_plugin_abi::host::{HostPlugin, LanguageDeltaSink};
use ene_plugin_abi::model::{
    EmbeddingRequest, FinishReason, LanguageDelta, LanguageRequest, Message,
    ProviderConnectionConfig, ProviderError, ProviderErrorKind, SttRequest, TokenUsage, ToolChoice,
    TtsRequest, default_model_priority,
};
use ene_plugin_providers::CloudProvidersPlugin;
use serde_json::{Map, Value, json};

/// A chat-completions stream: two text deltas, one tool call, a finish
/// reason and a usage chunk.
const STREAM: &str = concat!(
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",",
    "\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},",
    "\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",",
    "\"choices\":[{\"index\":0,\"delta\":{\"content\":\" world\"},\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",",
    "\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",",
    "\"type\":\"function\",\"function\":{\"name\":\"search\",",
    "\"arguments\":\"{\\\"q\\\":\\\"rust\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",",
    "\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
    "data: {\"object\":\"chat.completion.chunk\",\"id\":\"chatcmpl-1\",\"model\":\"fixture\",",
    "\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,",
    "\"total_tokens\":18}}\n\n",
    "data: [DONE]\n\n",
);

/// A mock server on a random local port, with its base URL.
async fn serve(router: Router) -> anyhow::Result<(tokio::task::JoinHandle<()>, String)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let handle = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("the mock server stopped: {error}");
        }
    });
    Ok((handle, base))
}

/// A connection of `adapter` reaching the mock at `base`.
fn connection(adapter: &str, base: &str, key: Option<&str>) -> ProviderConnectionConfig {
    ProviderConnectionConfig {
        connection_id: ConnectionId::from("test"),
        adapter: adapter.to_owned(),
        endpoint: Some(base.to_owned()),
        api_key: key.map(str::to_owned),
        settings: Map::new(),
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
        priority: default_model_priority(),
        local_only: false,
        cache_prefix_end: None,
        companion_id: None,
    }
}

/// One read-only tool the fixture model may be offered.
fn tool_def(name: &str) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        title: LocalizedText::Plain(name.to_owned()),
        description: "searches the fixture index".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": { "q": { "type": "string" } }
        }),
        exposure: ToolExposure::Work,
        risk: Risk::ReadOnly,
        annotations: None,
        command: false,
        external_io: false,
        timeout_ms: None,
        subjects: Vec::new(),
        immediate: false,
    }
}

/// An SSE answer.
fn sse(body: &'static str) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
}

/// The authorization header of a request, as text.
fn authorized(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Collects the deltas a streaming call pushes.
#[derive(Default)]
struct Collector(Mutex<Vec<LanguageDelta>>);

impl LanguageDeltaSink for Collector {
    fn on_delta(&self, delta: LanguageDelta) {
        if let Ok(mut deltas) = self.0.lock() {
            deltas.push(delta);
        }
    }
}

/// A canonical 44-byte-header WAV of 16-bit mono PCM.
fn wav_bytes(rate: u32, pcm: &[u8]) -> Vec<u8> {
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&((pcm.len() + 36) as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

/// A compatible server streams text, a tool call and usage through the sink.
#[tokio::test]
async fn openai_compatible_streams_text_tool_calls_and_usage() -> anyhow::Result<()> {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&asked);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, body: Bytes| {
            let record = Arc::clone(&record);
            async move {
                record
                    .lock()
                    .unwrap()
                    .push((authorized(&headers), body.to_vec()));
                sse(STREAM)
            }
        }),
    );
    let (_server, base) = serve(router).await?;
    let host_plugin = CloudProvidersPlugin::new();
    let plugin = host_plugin
        .model_provider()
        .expect("the plugin is a provider");
    let conn = connection("openai_compatible", &format!("{base}/v1"), Some("sk-test"));
    let sink = Arc::new(Collector::default());

    let response = plugin
        .language(&conn, language_request("hi"), Some(sink.clone()))
        .await?;

    assert_eq!(response.text(), "Hello world");
    // The turn is the provider's own: it names who produced it, and each
    // block keeps the provider item it was decoded from, so the next call
    // on this connection replays it verbatim.
    assert!(
        response.message.origin.is_some(),
        "the turn names the wire, provider and model that produced it"
    );
    let call_block = response
        .message
        .content
        .iter()
        .find(|block| block.as_tool_call().is_some())
        .expect("the fixture called a tool");
    assert!(
        call_block.native_item().is_some(),
        "the call keeps the provider item it was decoded from"
    );
    let call = call_block.as_tool_call().expect("a tool call block");
    assert_eq!(call.function.name.as_str(), "search");
    assert_eq!(
        Value::Object(call.function.arguments.clone()),
        json!({"q": "rust"})
    );
    assert_eq!(response.tool_calls().len(), 1);
    assert_eq!(
        response.usage,
        Some(TokenUsage {
            input_tokens: 11,
            cached_input_tokens: 0,
            output_tokens: 7,
            cost_usd: None,
            cost_is_estimate: false,
        })
    );
    assert_eq!(response.finish_reason, Some(FinishReason::ToolCalls));
    assert_eq!(response.raw_finish_reason, None);
    let deltas = sink.0.lock().unwrap();
    assert_eq!(deltas.len(), 5, "{deltas:?}");
    assert_eq!(
        deltas[0],
        LanguageDelta::Text {
            text: "Hello".to_owned(),
        }
    );
    assert_eq!(
        deltas[1],
        LanguageDelta::Text {
            text: " world".to_owned(),
        }
    );
    let LanguageDelta::ToolCall { call } = &deltas[2] else {
        panic!("the third delta is the finished call, not {deltas:?}");
    };
    assert_eq!(call.function.name.as_str(), "search");
    assert_eq!(
        Value::Object(call.function.arguments.clone()),
        json!({"q": "rust"})
    );
    assert_eq!(
        deltas[3],
        LanguageDelta::Usage {
            usage: TokenUsage {
                input_tokens: 11,
                cached_input_tokens: 0,
                output_tokens: 7,
                cost_usd: None,
                cost_is_estimate: false,
            },
        }
    );
    assert_eq!(
        deltas[4],
        LanguageDelta::Done {
            finish_reason: Some(FinishReason::ToolCalls),
            raw_finish_reason: None,
        }
    );
    let asked = asked.lock().unwrap();
    assert_eq!(asked[0].0.as_deref(), Some("Bearer sk-test"));
    let sent = String::from_utf8_lossy(&asked[0].1);
    assert!(sent.contains("\"model\":\"fixture\""), "{sent}");
    assert!(sent.contains("\"stream\":true"), "{sent}");
    Ok(())
}

/// A past assistant turn goes back exactly as the provider produced it:
/// the next request on the same connection carries the turn, its call and
/// the tool result that answers the call.
#[tokio::test]
async fn a_past_assistant_turn_replays_into_the_next_request() -> anyhow::Result<()> {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&asked);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: Bytes| {
            let record = Arc::clone(&record);
            async move {
                record.lock().unwrap().push(body.to_vec());
                sse(STREAM)
            }
        }),
    );
    let (_server, base) = serve(router).await?;
    let host_plugin = CloudProvidersPlugin::new();
    let plugin = host_plugin
        .model_provider()
        .expect("the plugin is a provider");
    let conn = connection("openai_compatible", &format!("{base}/v1"), Some("sk-test"));

    let first = plugin.language(&conn, language_request("hi"), None).await?;
    let turn = first.message.clone();
    let call = turn
        .tool_calls()
        .next()
        .expect("the fixture called a tool")
        .clone();

    let mut request = language_request("again");
    // The call replays as a call only where the request declares its tool:
    // a request that declares none gets the history's calls as text.
    request.tools = vec![tool_def("search")];
    request.messages = vec![
        Message::user("hi"),
        Message::Assistant(turn),
        Message::tool_result(call.id.clone(), call.function.name.clone(), "sunny"),
        Message::user("again"),
    ];
    plugin.language(&conn, request, None).await?;

    let asked = asked.lock().unwrap();
    let sent = String::from_utf8_lossy(&asked[1]);
    assert!(
        sent.contains("\"tool_calls\""),
        "the past turn replays as a structured call, not flattened text: {sent}"
    );
    assert!(
        sent.contains("\"tool_call_id\":\"call_1\""),
        "the tool result answers the past call: {sent}"
    );
    assert!(sent.contains("sunny"), "the tool result replayed: {sent}");
    Ok(())
}

/// `ToolChoice::None` forbids calls but keeps the tool list in the
/// request payload, beside `tool_choice: "none"`.
#[tokio::test]
async fn tool_choice_none_keeps_the_tools_in_the_request() -> anyhow::Result<()> {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&asked);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |body: Bytes| {
            let record = Arc::clone(&record);
            async move {
                record.lock().unwrap().push(body.to_vec());
                sse(STREAM)
            }
        }),
    );
    let (_server, base) = serve(router).await?;
    let host_plugin = CloudProvidersPlugin::new();
    let plugin = host_plugin
        .model_provider()
        .expect("the plugin is a provider");
    let conn = connection("openai_compatible", &format!("{base}/v1"), Some("sk-test"));
    let mut request = language_request("hi");
    request.tools = vec![tool_def("search")];
    request.tool_choice = ToolChoice::None;

    plugin.language(&conn, request, None).await?;

    let asked = asked.lock().unwrap();
    let sent = String::from_utf8_lossy(&asked[0]);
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
    let (_server, base) = serve(router).await?;
    let host_plugin = CloudProvidersPlugin::new();
    let plugin = host_plugin
        .model_provider()
        .expect("the plugin is a provider");
    for (mode, path) in [
        ("chat_completions", "/v1/chat/completions"),
        ("responses", "/v1/responses"),
    ] {
        let mut conn = connection("openai_compatible", &format!("{base}/v1"), None);
        conn.settings.insert("api_mode".to_owned(), json!(mode));
        assert!(
            plugin
                .language(&conn, language_request("hi"), None)
                .await
                .is_err()
        );
        assert_eq!(
            paths.lock().unwrap().last().map(String::as_str),
            Some(path),
            "{mode}"
        );
    }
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
        post(move |headers: HeaderMap, body: Bytes| {
            let record = Arc::clone(&record);
            async move {
                record.lock().unwrap().push(authorized(&headers));
                let requested: Value = serde_json::from_slice(&body).unwrap();
                let count = requested["input"].as_array().map_or(0, Vec::len);
                let data: Vec<Value> = (0..count)
                    .map(|index| {
                        json!({"object": "embedding", "index": index, "embedding": [0.1, 0.2, 0.3]})
                    })
                    .collect();
                axum::Json(json!({
                    "object": "list",
                    "model": "emb",
                    "data": data,
                    "usage": {"prompt_tokens": 5, "total_tokens": 5}
                }))
            }
        }),
    );
    let (_server, base) = serve(router).await?;
    let host_plugin = CloudProvidersPlugin::new();
    let plugin = host_plugin
        .model_provider()
        .expect("the plugin is a provider");
    let request = |model: &str| EmbeddingRequest {
        model: model.to_owned(),
        input: vec!["a".to_owned(), "b".to_owned()],
        purpose: EmbeddingPurpose::Document,
        priority: default_model_priority(),
        local_only: false,
    };
    let embed = |key: Option<&str>, model: &str| {
        let conn = connection("openai_compatible", &format!("{base}/v1"), key);
        plugin.embedding(&conn, request(model))
    };

    let first = embed(Some("sk-a"), "emb").await?;
    let second = embed(Some("sk-b"), "emb").await?;
    let other = embed(Some("sk-a"), "other").await?;

    assert_eq!(first.space_id, second.space_id);
    assert_ne!(first.space_id, other.space_id);
    assert_eq!(first.vectors.len(), 2);
    assert!((first.vectors[0][0] - 0.1).abs() < 1e-6);
    assert!((first.vectors[1][2] - 0.3).abs() < 1e-6);
    assert_eq!(
        *keys.lock().unwrap(),
        vec![
            Some("Bearer sk-a".to_owned()),
            Some("Bearer sk-b".to_owned()),
            Some("Bearer sk-a".to_owned()),
        ]
    );
    Ok(())
}

/// Listing and probing report the status alone: a 401 body that echoes the
/// key never reaches an error or a probe detail.
#[tokio::test]
async fn list_models_and_probe_never_leak_the_key() -> anyhow::Result<()> {
    let router = Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            if authorized(&headers).as_deref() == Some("Bearer sk-good") {
                (
                    StatusCode::OK,
                    axum::Json(json!({"data": [{"id": "m1"}, {"id": "m2"}]})),
                )
                    .into_response()
            } else {
                (
                    StatusCode::UNAUTHORIZED,
                    axum::Json(json!({"error": {"message": "bad key sk-bad"}})),
                )
                    .into_response()
            }
        }),
    );
    let (_server, base) = serve(router).await?;
    let host_plugin = CloudProvidersPlugin::new();
    let plugin = host_plugin
        .model_provider()
        .expect("the plugin is a provider");
    let good = connection("openai_compatible", &format!("{base}/v1"), Some("sk-good"));
    let bad = connection("openai_compatible", &format!("{base}/v1"), Some("sk-bad"));

    let models = plugin.list_models(&good).await?;
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "m1");
    assert!(models[0].modalities.contains(&Modality::Language));

    let probe = plugin.probe(&good).await?;
    assert!(probe.reachable);
    assert_eq!(probe.models.len(), 2);

    let error = plugin
        .list_models(&bad)
        .await
        .expect_err("a bad key is refused");
    let message = error.to_string();
    assert!(message.contains("401"), "{message}");
    assert!(!message.contains("sk-bad"), "{message}");

    let probe = plugin.probe(&bad).await?;
    assert!(!probe.reachable);
    let detail = probe.detail.unwrap_or_default();
    assert!(detail.contains("401"), "{detail}");
    assert!(!detail.contains("sk-bad"), "{detail}");
    Ok(())
}

/// The key and the body every failing mock echoes, so a message can be
/// searched for both.
const KEY: &str = "sk-secret-fixture";
/// What a failing mock says in its body.
const LEAK: &str = "the provider says: sk-secret-fixture";

/// A mock that answers `status` with `Retry-After: 7` and a body that names
/// the key, and the connection that reaches it.
async fn failing(status: StatusCode) -> anyhow::Result<ProviderConnectionConfig> {
    let router = Router::new().fallback(move || async move {
        (
            status,
            [(header::RETRY_AFTER, "7")],
            format!("{{\"error\": \"{LEAK}\"}}"),
        )
    });
    let (_server, base) = serve(router).await?;
    Ok(connection(
        "openai_compatible",
        &format!("{base}/v1"),
        Some(KEY),
    ))
}

/// The failure is of `kind`, and its message carries neither the key nor the
/// body the provider answered with.
fn assert_failure(error: &ProviderError, kind: ProviderErrorKind) {
    assert_eq!(error.kind, kind, "{}", error.message);
    assert!(
        !error.message.contains(KEY),
        "the key leaked: {}",
        error.message
    );
    assert!(
        !error.message.contains(LEAK),
        "the body leaked: {}",
        error.message
    );
}

/// A language call names the kind of its failure, through Rig's own
/// classification and status.
#[tokio::test]
async fn a_language_call_names_the_kind_of_every_failure() -> anyhow::Result<()> {
    let host_plugin = CloudProvidersPlugin::new();
    let plugin = host_plugin
        .model_provider()
        .expect("the plugin is a provider");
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
        let error = plugin
            .language(&conn, language_request("hi"), None)
            .await
            .expect_err("the mock refuses every call");
        assert_failure(&error, kind);
        assert_eq!(
            error.retry_after_ms,
            (kind == ProviderErrorKind::RateLimited).then_some(7_000),
            "{status}"
        );
    }
    // A port nothing listens on is the provider being unreachable.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dead = format!("http://{}", listener.local_addr()?);
    drop(listener);
    let conn = connection("openai_compatible", &format!("{dead}/v1"), Some(KEY));
    let error = plugin
        .language(&conn, language_request("hi"), None)
        .await
        .expect_err("nothing listens there");
    assert_eq!(
        error.kind,
        ProviderErrorKind::Unreachable,
        "{}",
        error.message
    );
    Ok(())
}

/// A call on our own HTTP client names the kind and the wait the provider
/// asked for, from the status and the `Retry-After` header alone.
#[tokio::test]
async fn a_listing_call_names_the_kind_and_the_wait_of_every_failure() -> anyhow::Result<()> {
    let host_plugin = CloudProvidersPlugin::new();
    let plugin = host_plugin
        .model_provider()
        .expect("the plugin is a provider");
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
        let error = plugin
            .list_models(&conn)
            .await
            .expect_err("the mock refuses every call");
        assert_failure(&error, kind);
        assert_eq!(
            error.retry_after_ms,
            (kind == ProviderErrorKind::RateLimited).then_some(7_000),
            "{status}"
        );
    }
    Ok(())
}

/// A VOICEVOX engine speaks through the two-step query and synthesis, and
/// the WAV answer reaches the caller as raw 24 kHz PCM.
#[tokio::test]
async fn voicevox_tts_runs_query_then_synthesis() -> anyhow::Result<()> {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record_query = Arc::clone(&asked);
    let record_synthesis = Arc::clone(&asked);
    let wav = Arc::new(wav_bytes(24_000, &[1, 0, 2, 0, 3, 0]));
    let router = Router::new()
        .route(
            "/audio_query",
            post(move |uri: Uri| {
                let record = Arc::clone(&record_query);
                async move {
                    record
                        .lock()
                        .unwrap()
                        .push(("query".to_owned(), uri.query().unwrap_or("").to_owned()));
                    axum::Json(json!({"speedScale": 1.0, "text": "hello"}))
                }
            }),
        )
        .route(
            "/synthesis",
            post(move |uri: Uri, body: Bytes| {
                let record = Arc::clone(&record_synthesis);
                let wav = Arc::clone(&wav);
                async move {
                    record.lock().unwrap().push((
                        "synthesis".to_owned(),
                        format!(
                            "{} {}",
                            uri.query().unwrap_or(""),
                            String::from_utf8_lossy(&body)
                        ),
                    ));
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "audio/wav")],
                        wav.as_ref().clone(),
                    )
                }
            }),
        );
    let (_server, base) = serve(router).await?;
    let host_plugin = CloudProvidersPlugin::new();
    let plugin = host_plugin
        .model_provider()
        .expect("the plugin is a provider");
    let conn = connection("voicevox", &base, None);
    let mut voice_settings = Map::new();
    voice_settings.insert("speaker".to_owned(), json!("3"));
    let request = TtsRequest {
        model: "voicevox".to_owned(),
        text: "hello".to_owned(),
        voice_settings,
        priority: default_model_priority(),
    };

    let response = plugin.tts(&conn, request).await?;

    assert_eq!(response.pcm_s16le, vec![1, 0, 2, 0, 3, 0]);
    assert_eq!(response.sample_rate, 24_000);
    assert_eq!(response.characters, 5);
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    assert!(asked[0].1.contains("speaker=3"), "{:?}", asked[0]);
    assert!(asked[0].1.contains("text=hello"), "{:?}", asked[0]);
    assert!(asked[1].1.contains("speaker=3"), "{:?}", asked[1]);
    assert!(asked[1].1.contains("\"speedScale\":1.0"), "{:?}", asked[1]);
    Ok(())
}

/// An OpenAI transcription call uploads the recording as a WAV multipart
/// form and reads the transcript.
#[tokio::test]
async fn openai_stt_uploads_a_wav_and_reads_the_transcript() -> anyhow::Result<()> {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&asked);
    let router = Router::new().route(
        "/v1/audio/transcriptions",
        post(move |headers: HeaderMap, body: Bytes| {
            let record = Arc::clone(&record);
            async move {
                let content_type = headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                record.lock().unwrap().push((content_type, body.to_vec()));
                axum::Json(json!({"text": "こんにちは"}))
            }
        }),
    );
    let (_server, base) = serve(router).await?;
    let host_plugin = CloudProvidersPlugin::new();
    let plugin = host_plugin
        .model_provider()
        .expect("the plugin is a provider");
    let conn = connection("openai", &format!("{base}/v1"), Some("sk-test"));
    let request = SttRequest {
        model: "whisper-1".to_owned(),
        pcm_s16le: vec![1, 0, 2, 0],
        sample_rate: 16_000,
        language: Some("ja".to_owned()),
        priority: default_model_priority(),
    };

    let response = plugin.stt(&conn, request).await?;

    assert_eq!(response.text, "こんにちは");
    assert!((response.duration_seconds - 0.000_125).abs() < 1e-9);
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0].0.starts_with("multipart/form-data"),
        "{:?}",
        asked[0].0
    );
    let body = &asked[0].1;
    assert!(body.windows(4).any(|window| window == b"RIFF"));
    assert!(body.windows(4).any(|window| window == [1, 0, 2, 0]));
    let text = String::from_utf8_lossy(body);
    assert!(text.contains("name=\"model\""), "{text}");
    assert!(text.contains("whisper-1"), "{text}");
    Ok(())
}

/// The descriptor declares every standard adapter and stores no
/// conversation data.
#[test]
fn the_descriptor_declares_the_standard_adapters() {
    let plugin = CloudProvidersPlugin::new();
    let descriptor = plugin.descriptor();
    assert_eq!(descriptor.id.as_str(), "ene.providers");
    assert!(!descriptor.stores_conversation_data);
    let ids: Vec<&str> = descriptor
        .providers
        .iter()
        .map(|provider| provider.id.as_str())
        .collect();
    assert_eq!(
        ids,
        [
            "openai",
            "openai_compatible",
            "openrouter",
            "anthropic",
            "gemini",
            "sakura",
            "voicevox",
            "raw_stt",
        ]
    );
    let openai = &descriptor.providers[0];
    assert_eq!(
        openai.modalities,
        [
            Modality::Language,
            Modality::Embedding,
            Modality::Stt,
            Modality::Tts,
        ]
    );
    assert!(
        openai.settings.iter().any(|field| field.key == "api_key"
            && field.kind == ene_domain::settings::SettingType::Secret)
    );
    assert!(
        openai
            .settings
            .iter()
            .any(|field| field.key == "api_mode" && !field.choices.is_empty())
    );
}

#[tokio::test]
async fn connection_pool_reuses_clients_and_invalidates_on_key_change() -> anyhow::Result<()> {
    let router = Router::new().route(
        "/v1/models",
        get(|| async { axum::Json(json!({ "data": [] })) }),
    );
    let (_server, base) = serve(router).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = plugin.model_provider().expect("provider");
    let first = connection("openai_compatible", &format!("{base}/v1"), Some("sk-1"));
    provider.list_models(&first).await?;
    provider.list_models(&first).await?;
    assert_eq!(plugin.cached_connection_count(), 1);

    let rotated = connection("openai_compatible", &format!("{base}/v1"), Some("sk-2"));
    provider.list_models(&rotated).await?;
    assert_eq!(plugin.cached_connection_count(), 2);

    plugin.shutdown().await?;
    assert_eq!(plugin.cached_connection_count(), 0);
    Ok(())
}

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
                sse(concat!(
                    "event: message_start\n",
                    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
                    "event: message_delta\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                    "event: message_stop\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                ))
            }
        }),
    );
    let (_server, base) = serve(router).await?;
    let plugin = CloudProvidersPlugin::new();
    let provider = plugin.model_provider().expect("provider");
    let conn = connection("anthropic", &base, Some("sk-ant-test"));
    let request = LanguageRequest {
        model: "claude-sonnet-4-6".to_owned(),
        messages: vec![
            Message::system("stable profile"),
            Message::user("hi"),
            Message::Assistant(ene_plugin_abi::model::AssistantMessage::new(vec![
                ene_plugin_abi::model::AssistantContent::text("hello!"),
            ])),
            Message::User {
                content: vec![
                    ene_plugin_abi::model::UserContent::text("[runtime]\nnow=1"),
                    ene_plugin_abi::model::UserContent::text("what now?"),
                ],
            },
        ],
        tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        output_schema: None,
        reasoning: None,
        max_tokens: Some(64),
        temperature: None,
        priority: default_model_priority(),
        local_only: false,
        cache_prefix_end: Some(2),
        companion_id: None,
    };
    provider.language(&conn, request, None).await?;
    let sent = captured.lock().unwrap().pop().expect("request captured");
    assert_eq!(sent["system"].as_array().map(Vec::len), Some(1));
    assert!(
        !sent["system"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("now=1"),
        "dynamic context never hoisted into system: {sent}"
    );
    assert_eq!(
        sent["messages"][1]["content"][0]["cache_control"]["type"],
        json!("ephemeral"),
        "cache breakpoint sits on the assistant turn before dynamic input: {sent}"
    );
    Ok(())
}
