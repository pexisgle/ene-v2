use super::*;
use crate::{plugins::runtime::Package, store};
use axum::{Json, Router, routing::post};
use ene_rpc::Plugin;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

/// Registers the package at `path` once, then saves `connection` at its
/// current revision so a bound provider sees it as current.
pub(crate) async fn register_fixture(
    db: &sqlx::SqlitePool,
    root: &std::path::Path,
    path: &std::path::Path,
    mut connection: Connection,
) -> Result<Connection> {
    let mut write = db.begin().await?;
    if store::get::<Plugin>(&mut write, "plugin", &connection.plugin_id)
        .await?
        .is_none()
    {
        let package = crate::plugins::roots_for_data(root)?.import(path)?;
        let mut plugin = Plugin {
            id: package.manifest.id.clone(),
            path: package.root.to_string_lossy().into_owned(),
            enabled: true,
            package_digest: package.revision.clone(),
            ..Default::default()
        };
        store::put_setting(&mut write, 0, &mut plugin).await?;
    }
    let revision = store::get::<Connection>(&mut write, "connection", &connection.id)
        .await?
        .map_or(0, |saved| saved.revision);
    store::put_setting(&mut write, revision, &mut connection).await?;
    write.commit().await?;
    Ok(connection)
}

/// A connection to the bundled OpenAI-compatible package at `endpoint`.
pub(crate) async fn compatible_fixture(
    db: &sqlx::SqlitePool,
    root: &std::path::Path,
    connection: Connection,
) -> Result<Connection> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/bundled/openai-compatible");
    let connection = Connection {
        kind: ProviderKind::Plugin.into(),
        plugin_id: "openai-compatible".into(),
        entrypoint: "models".into(),
        enabled: true,
        ..connection
    };
    register_fixture(db, root, &path, connection).await
}

async fn fixture_models(
    root: &std::path::Path,
    path: &std::path::Path,
    entry: &str,
    endpoint: String,
) -> Result<(Models, Connection)> {
    let manifest: ene_plugin::Manifest =
        serde_json::from_slice(&fs::read(path.join("manifest.json"))?)?;
    let connection = Connection {
        id: "fixture".into(),
        endpoint,
        plugin_id: manifest.id,
        entrypoint: entry.into(),
        enabled: true,
        kind: ProviderKind::Plugin.into(),
        ..Default::default()
    };
    let db = store::open(root).await?;
    let connection = register_fixture(&db, root, path, connection).await?;
    let models = Models::new(db, root.to_owned())?;
    Ok((models, connection))
}

#[tokio::test]
#[ignore = "requires the built reference Wasm guest"]
async fn reference_guest_handles_host_transcription_and_hooks() -> Result<()> {
    use crate::plugins::runtime::instance::{DenyServices, Instance};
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
            "provider":{"id":"fixture","destinations":[endpoint],"auth":{"type":"none"}}}]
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

mod anthropic;
mod gemini;
mod jobs;
mod modalities;
