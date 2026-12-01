use super::*;
use crate::{plugin_runtime::Package, store};
use axum::{Json, Router, routing::post};
use ene_rpc::Plugin;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

async fn fixture_models(
    root: &std::path::Path,
    path: &std::path::Path,
    entry: &str,
    endpoint: String,
) -> Result<(Models, Connection)> {
    let package = Package::load(path)?;
    let plugin = Plugin {
        id: package.manifest.id.clone(),
        path: path.to_string_lossy().into_owned(),
        enabled: true,
        revision: 1,
        package_digest: package.revision.clone(),
        ..Default::default()
    };
    let connection = Connection {
        id: "fixture".into(),
        endpoint,
        plugin_id: plugin.id.clone(),
        entrypoint: entry.into(),
        enabled: true,
        revision: 1,
        kind: ProviderKind::Plugin.into(),
        ..Default::default()
    };
    let db = store::open(root).await?;
    let mut write = db.acquire().await?;
    store::put(&mut write, "plugin", &plugin.id, 0, &plugin).await?;
    store::put(&mut write, "connection", &connection.id, 0, &connection).await?;
    drop(write);
    let models = Models::new(db, root.to_owned())?;
    Ok((models, connection))
}

#[tokio::test]
#[ignore = "requires the built OpenRouter Wasm guest"]
async fn openrouter_guest_streams_split_arguments_and_propagates_errors() -> Result<()> {
    let server = Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        let event = |delta: Value, reason: Value| format!("data: {}\n\n", json!({
            "id":"fixture","model":"fixture","object":"chat.completion.chunk","created":1,
            "choices":[{"index":0,"delta":delta,"finish_reason":reason}]
        }));
        let tool = |fragment: &str| json!({"tool_calls":[{"index":0,"function":{"arguments":fragment}}]});
        let mut sse = event(json!({"role":"assistant","tool_calls":[{"index":0,"id":"call","type":"function","function":{"name":"lookup","arguments":""}}]}), Value::Null);
        sse += &event(tool("{\"id\":"), Value::Null);
        if body["model"] == "broken" {
            sse += "data: {\"error\":{\"message\":\"fixture stopped\",\"type\":\"server_error\",\"code\":\"server_error\"}}\n\n";
        } else {
            sse += &event(tool("7}"), Value::Null);
            sse += &event(json!({}), json!("tool_calls"));
        }
        sse += "data: [DONE]\n\n";
        ([("content-type","text/event-stream")], sse)
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, server).await
    }));
    let root = tempfile::tempdir()?;
    let path = root.path().join("package");
    fs::create_dir(&path)?;
    let mut manifest: Value = serde_json::from_str(include_str!(
        "../../../../examples/plugins/openrouter-wasm/manifest.json"
    ))?;
    let provider = &mut manifest["entrypoints"][0]["provider"];
    provider["endpoint"] = json!(endpoint);
    provider["destinations"] = json!([endpoint]);
    provider["routing"] = json!({"type":"direct"});
    fs::write(path.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    fs::copy(
        PathBuf::from(std::env::var("ENE_TEST_OPENROUTER_WASM")?),
        path.join("provider.wasm"),
    )?;
    let (models, connection) = fixture_models(root.path(), &path, "llm", endpoint).await?;
    for name in ["fixture", "broken"] {
        let model = models
            .model(
                ModelSelection {
                    model: name.into(),
                    ..Default::default()
                },
                connection.clone(),
            )
            .await?;
        let mut stream = model
            .completion()?
            .stream(CompletionRequest::new("lookup"))?;
        let mut error = false;
        while let Some(item) = stream.next().await {
            if item.is_err() {
                error = true;
                break;
            }
        }
        let result = stream.finish().await;
        if name == "broken" {
            assert!(
                error || result.is_err(),
                "a partial tool call must surface a stream error"
            );
        } else {
            let reply = result?;
            let call = reply.tool_calls().next().context("missing tool call")?;
            assert_eq!(call.function.name, "lookup");
            assert_eq!(call.function.arguments.get("id"), Some(&json!(7)));
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the built reference Wasm guest"]
async fn reference_guest_handles_host_transcription_and_hooks() -> Result<()> {
    use crate::plugin_runtime::instance::{DenyServices, Instance};
    use ene_plugin::{HookDecision, HookEvent, Operation, TranscriptionRequest};
    let package = Package::load(&PathBuf::from(std::env::var("ENE_TEST_DESKTOP_PLUGIN")?))?;
    let cancel = CancellationToken::new();
    let speech = Operation::Transcribe {
        request: TranscriptionRequest {
            endpoint: String::new(),
            options: json!({}),
            model: "reference".into(),
            pcm_base64: "AAA=".into(),
            sample_rate: crate::voice::TRANSCRIPTION_RATE,
            language: None,
        },
    };
    let hook = Operation::Hook {
        event: HookEvent::PreSpeech {
            companion_id: "example".into(),
        },
    };
    for (entry, operation) in [("speech", speech), ("behavior", hook)] {
        let mut instance = Instance::load(package.clone(), entry.to_owned(), &cancel).await?;
        let (events, _rx) = tokio::sync::mpsc::channel(4);
        let reply = instance
            .invoke(operation, Arc::new(DenyServices), events, &cancel)
            .await?;
        if entry == "speech" {
            assert_eq!(reply["text"], "reference transcript");
        } else {
            assert!(matches!(
                serde_json::from_value::<HookDecision>(reply)?,
                HookDecision::TuneSpeech { .. }
            ));
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the built speech transport fixture"]
async fn speech_guest_reads_audio_events_and_caller_owned_handles() -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/audio", listener.local_addr()?);
    let server = Router::new().route("/audio", axum::routing::get(|| async { vec![1_u8, 2] }));
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, server).await
    }));
    let root = tempfile::tempdir()?;
    let path = root.path().join("speech");
    fs::create_dir(&path)?;
    fs::write(
        path.join("manifest.json"),
        serde_json::to_vec(&json!({
            "contract_version":ene_plugin::CONTRACT_VERSION,"id":"speech-fixture","name":"Speech fixture","version":"1",
            "entrypoints":[{"id":"tts","target":"host","file":"guest.wasm","provides":["tts"],"uses":["http"],
            "provider":{"id":"fixture","endpoint":endpoint,"destinations":[endpoint],"auth":{"type":"none"}}}]
        }))?,
    )?;
    fs::copy(
        std::env::var("ENE_TEST_SPEECH_WASM")?,
        path.join("guest.wasm"),
    )?;
    let (models, connection) = fixture_models(root.path(), &path, "tts", endpoint).await?;
    let model = models
        .model(
            ModelSelection {
                model: "fixture".into(),
                role: ene_rpc::model_selection::Role::Synthesis.into(),
                ..Default::default()
            },
            connection,
        )
        .await?;
    let cancel = CancellationToken::new();
    let tuning = crate::voice::Tuning::default();
    for voice in ["events", "handle", "incomplete"] {
        let reply = crate::voice::synthesize(&model, "hello", voice.into(), &tuning, &cancel).await;
        if voice == "incomplete" {
            assert!(reply.is_err());
        } else {
            assert_eq!(reply?, (vec![1, 2], 16_000));
        }
    }
    Ok(())
}
