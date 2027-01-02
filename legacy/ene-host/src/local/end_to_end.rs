//! The managed runtime end to end, with a stand-in for `llama-server`.

use super::*;
use crate::testing::{TestHost, child, selection};
use anyhow::Context as _;
use axum::{
    Json, Router,
    body::Bytes,
    http::{HeaderMap, StatusCode, header},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{io::Write as _, os::unix::fs::PermissionsExt as _};

/// Plays `llama-server`: it writes the arguments of every start to the file it is
/// told first, listens where it is told, demands its key and the model's document
/// prefix, and answers health checks, embeddings and transcriptions (in Qwen3-ASR's
/// wrapping, and only without a prompt).
#[tokio::test]
#[ignore = "the engine of the other tests"]
async fn engine() -> Result<()> {
    let Some(told) = child::told() else {
        return Ok(());
    };
    let (log, told) = told.split_first().context("a file")?;
    let mut log = std::fs::File::options()
        .append(true)
        .create(true)
        .open(log)?;
    writeln!(log, "{}", told.join(" "))?;
    let value = |name| {
        let after = told.iter().skip_while(|word| *word != name).nth(1);
        after.with_context(|| format!("no {name}"))
    };
    let port = value("--port")?.parse()?;
    let key = format!("Bearer {}", value("--api-key")?);
    let ours = move |headers: &HeaderMap| headers[header::AUTHORIZATION] == key;

    let known = ours.clone();
    let embed = async move |headers: HeaderMap, Json(asked): Json<Value>| {
        let inputs = asked["input"].as_array().ok_or(StatusCode::BAD_REQUEST)?;
        let mut texts = inputs.iter().filter_map(Value::as_str);
        if !known(&headers) || !texts.all(|text| text.starts_with("title: none | text: ")) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let vector = [0.5; 768].as_slice();
        let vectors = (0..inputs.len())
            .map(|index| json!({"object": "embedding", "index": index, "embedding": vector}));
        Ok(Json(json!({
            "object": "list",
            "model": "m",
            "usage": {"prompt_tokens": 1, "total_tokens": 1},
            "data": vectors.collect::<Vec<_>>(),
        })))
    };
    let transcribe = async move |headers: HeaderMap, form: Bytes| {
        let holds = |part: &[u8]| form.windows(part.len()).any(|bytes| bytes == part);
        let sound = holds(b"name=\"file\"") && holds(b"RIFF");
        if !ours(&headers) || !sound || holds(b"name=\"prompt\"") {
            return Err(StatusCode::BAD_REQUEST);
        }
        let text = "language Japanese<asr_text>こんにちは";
        Ok(Json(json!({"text": text})))
    };
    let app = Router::new()
        .route("/health", get(async || Json(json!({"status": "ok"}))))
        .route("/v1/embeddings", post(embed))
        .route("/v1/audio/transcriptions", post(transcribe));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

/// Puts the engine and `model`'s files where an install leaves them, and returns
/// the file the engine writes its arguments to.
fn install(state: &Path, model: &str) -> Result<PathBuf> {
    let local = Local::new(state.join("local"), BTreeMap::new())?;
    let dir = local.engine_home(Engine::Llama).join("b13019-cpu");
    std::fs::create_dir_all(&dir)?;
    let server = dir.join("llama-server");
    let line = child::command(concat!(module_path!(), "::engine"));
    let line = line.join("' '");
    std::fs::write(
        &server,
        format!("#!/bin/sh\nexec '{line}' \"$0.args\" \"$@\"\n"),
    )?;
    std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755))?;
    let spec = catalog::spec(model).context("catalog")?;
    std::fs::create_dir_all(local.model_dir(spec))?;
    for file in local.model_files(spec)? {
        std::fs::write(file, b"weights")?;
    }
    Ok(dir.join("llama-server.args"))
}

#[tokio::test]
async fn an_installed_embedding_model_starts_on_demand_and_answers() -> Result<()> {
    let host = TestHost::new().await?;
    let arguments = install(host.state(), "embeddinggemma-2")?;
    // Listing needs no server, and names what is installed.
    let listed = host.models.list(Role::Embedding, connection()).await?;
    let ready: Vec<_> = listed
        .iter()
        .filter(|model| {
            model
                .install
                .as_option()
                .is_some_and(|install| install.installed)
        })
        .map(|model| model.id.as_str())
        .collect();
    assert_eq!(ready, ["embeddinggemma-2"]);

    let selection = selection(Role::Embedding, CONNECTION_ID, "embeddinggemma-2");
    for inputs in [vec!["a".into(), "b".into()], vec!["c".into()]] {
        let expected = inputs.len();
        let model = host.models.model(selection.clone(), connection()).await?;
        let vectors = model.embed(inputs).await?;
        assert_eq!(vectors.len(), expected);
        assert_eq!(vectors[0].len(), 768);
    }
    // One server answers both, and a resident embedding model runs on the CPU at low
    // priority.
    let arguments = std::fs::read_to_string(arguments)?;
    assert_eq!(arguments.lines().count(), 1, "{arguments}");
    for expected in ["--prio -1", "--device none", "--embedding", "-t "] {
        assert!(arguments.contains(expected), "{expected}: {arguments}");
    }
    Ok(())
}

#[tokio::test]
async fn a_speech_model_in_llama_cpp_transcribes_through_the_host() -> Result<()> {
    let host = TestHost::new().await?;
    let arguments = install(host.state(), "qwen3-asr-0.6b")?;
    let selection = selection(Role::Transcription, CONNECTION_ID, "qwen3-asr-0.6b");
    let model = host.models.model(selection, connection()).await?;
    // A tenth of a second of silence at the transcription rate.
    let pcm = vec![0_u8; 3200];
    let rate = crate::voice::TRANSCRIPTION_RATE;
    let text = crate::voice::transcribe(&model, rate, pcm).await?;
    assert_eq!(text, "こんにちは");
    let arguments = std::fs::read_to_string(arguments)?;
    for expected in ["--mmproj", "--no-mmproj-offload", "--jinja"] {
        assert!(arguments.contains(expected), "{expected}: {arguments}");
    }
    assert!(!arguments.contains("--image-max-tokens"), "{arguments}");
    Ok(())
}
