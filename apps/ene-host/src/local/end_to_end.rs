//! The managed runtime end to end, with a stand-in for `llama-server`.
use super::*;
#[cfg(unix)]
use crate::model::Models;
#[cfg(unix)]
use std::io::Write as _;

/// A `llama-server` stand-in: it records its arguments, listens where it is
/// told, demands its key and the model's document prefix, and answers health
/// checks, embeddings and transcriptions (in Qwen3-ASR's wrapping, and only
/// without a prompt).
#[cfg(unix)]
const FAKE_SERVER: &str = r#"#!/usr/bin/env python3
import http.server, json, sys
args = sys.argv[1:]
open(__file__ + ".args", "w").write(" ".join(args))
port = int(args[args.index("--port") + 1])
key = args[args.index("--api-key") + 1]
class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def reply(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def do_GET(self):
        self.reply(200, {"status": "ok"}) if self.path == "/health" else self.reply(404, {})
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        if self.headers.get("authorization") != "Bearer " + key:
            return self.reply(401, {})
        if self.path == "/v1/audio/transcriptions":
            if b'name="file"' not in body or b'name="prompt"' in body or b"RIFF" not in body:
                return self.reply(400, {})
            return self.reply(200, {"text": "language Japanese<asr_text>\u3053\u3093\u306b\u3061\u306f"})
        inputs = json.loads(body).get("input")
        inputs = [inputs] if isinstance(inputs, str) else inputs
        if not all(text.startswith("title: none | text: ") for text in inputs):
            return self.reply(400, {})
        self.reply(200, {"object": "list", "model": "m", "usage": {"prompt_tokens": 1, "total_tokens": 1},
            "data": [{"object": "embedding", "index": i, "embedding": [0.5] * 768} for i, _ in enumerate(inputs)]})
http.server.HTTPServer(("127.0.0.1", port), Handler).serve_forever()
"#;

#[cfg(unix)]
#[tokio::test]
async fn an_installed_embedding_model_starts_on_demand_and_answers() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if which::which("python3").is_err() {
        return Ok(());
    }
    let state = tempfile::tempdir()?;
    let root = state.path().join("local");
    let bin = root.join("runtimes/llama.cpp/b1-cpu");
    std::fs::create_dir_all(&bin)?;
    let server = bin.join("llama-server");
    std::fs::File::create(&server)?.write_all(FAKE_SERVER.as_bytes())?;
    std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755))?;
    std::fs::create_dir_all(root.join("models/embeddinggemma-2"))?;
    std::fs::write(root.join("models/embeddinggemma-2/w.gguf"), b"weights")?;
    let mut installed = Installed::default();
    installed.engines.insert(
        Engine::Llama,
        EngineInstall {
            tag: "b1".into(),
            backend: Backend::Cpu,
            dir: "runtimes/llama.cpp/b1-cpu".into(),
            server: "runtimes/llama.cpp/b1-cpu/llama-server".into(),
            previous: None,
        },
    );
    installed.models.insert(
        "embeddinggemma-2".into(),
        ModelInstall {
            files: vec!["models/embeddinggemma-2/w.gguf".into()],
            resident: true,
        },
    );
    std::fs::write(root.join("installed.json"), serde_json::to_vec(&installed)?)?;

    let db = sqlx::SqlitePool::connect_lazy("sqlite::memory:")?;
    let models = Models::new(db, state.path().to_owned())?;
    let selection = w::ModelSelection {
        role: Role::Embedding.into(),
        connection_id: CONNECTION_ID.into(),
        model: "embeddinggemma-2".into(),
        ..Default::default()
    };
    // Listing needs no server, and names what is installed.
    let listed = models.list(Some(Role::Embedding), connection()).await?;
    let ready: Vec<_> = listed
        .iter()
        .filter(|model| {
            model
                .install
                .as_option()
                .is_some_and(|install| install.status == w::install_state::Status::Ready)
        })
        .map(|model| model.id.as_str())
        .collect();
    assert_eq!(ready, ["embeddinggemma-2"]);
    // Cancelling a download never removes what is already installed.
    models.local.cancel();
    let after = models.list(Some(Role::Embedding), connection()).await?;
    assert_eq!(after, listed);

    let model = models.model(selection.clone(), connection()).await?;
    assert_eq!(model.metadata.embedding_dimensions, 768);
    let cancel = CancellationToken::new();
    let vectors = model.embed(vec!["a".into(), "b".into()], &cancel).await?;
    assert_eq!(vectors.len(), 2);
    assert_eq!(vectors[0].len(), 768);
    // The same server answers the next call; the connection never names its port.
    let again = models.model(selection, connection()).await?;
    assert_eq!(again.endpoint, model.endpoint);
    assert_eq!(again.connection.endpoint, ENDPOINT);
    // A resident embedding model runs on the CPU at low priority.
    let args = std::fs::read_to_string(bin.join("llama-server.args"))?;
    for expected in ["--prio -1", "--device none", "--embedding", "-t "] {
        assert!(args.contains(expected), "{expected}: {args}");
    }
    assert_eq!(models.local.level_name(), "light");

    models.local.stop_all().await;
    Ok(())
}

#[tokio::test]
async fn a_setup_job_refuses_a_second_one_and_ends_when_cancelled() -> Result<()> {
    let state = tempfile::tempdir()?;
    let local = Local::new(state.path())?;
    let shutdown = CancellationToken::new();
    let (generation, cancel) = local.begin("m", "testing", &shutdown)?;
    assert!(local.current(generation));
    assert!(local.begin("m", "again", &shutdown).is_err());
    local.cancel();
    assert!(cancel.is_cancelled());
    // A cancelled job's result is no longer applied.
    assert!(!local.current(generation));
    local.finish(generation, Some(&anyhow::anyhow!("cancelled")));
    let job = local.0.job.lock().clone();
    assert!(!job.running);
    // A failure with no reason of its own is an install failure: its text
    // never reaches the client.
    assert_eq!(job.reason, ene_rpc::ErrorReason::InstallFailed);
    assert!(local.begin("m", "next", &shutdown).is_ok());
    Ok(())
}

#[tokio::test]
async fn a_job_that_knows_why_it_failed_keeps_its_reason() -> Result<()> {
    let state = tempfile::tempdir()?;
    let local = Local::new(state.path())?;
    let shutdown = CancellationToken::new();
    let (generation, _) = local.begin("m", "testing", &shutdown)?;
    let failure = crate::error::reject(ene_rpc::ErrorReason::DiskFull);
    local.finish(generation, Some(&failure));
    assert_eq!(local.0.job.lock().reason, ene_rpc::ErrorReason::DiskFull);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_speech_model_in_llama_cpp_transcribes_through_the_host() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if which::which("python3").is_err() {
        return Ok(());
    }
    let state = tempfile::tempdir()?;
    let root = state.path().join("local");
    let bin = root.join("runtimes/llama.cpp/b1-vulkan");
    std::fs::create_dir_all(&bin)?;
    let server = bin.join("llama-server");
    std::fs::File::create(&server)?.write_all(FAKE_SERVER.as_bytes())?;
    std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755))?;
    let dir = root.join("models/qwen3-asr-0.6b");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("w.gguf"), b"weights")?;
    std::fs::write(dir.join("a.gguf"), b"projector")?;
    let mut installed = Installed::default();
    installed.engines.insert(
        Engine::Llama,
        EngineInstall {
            tag: "b1".into(),
            backend: Backend::Cpu,
            dir: "runtimes/llama.cpp/b1-vulkan".into(),
            server: "runtimes/llama.cpp/b1-vulkan/llama-server".into(),
            previous: None,
        },
    );
    installed.models.insert(
        "qwen3-asr-0.6b".into(),
        ModelInstall {
            files: vec![
                "models/qwen3-asr-0.6b/w.gguf".into(),
                "models/qwen3-asr-0.6b/a.gguf".into(),
            ],
            resident: false,
        },
    );
    std::fs::write(root.join("installed.json"), serde_json::to_vec(&installed)?)?;

    let db = sqlx::SqlitePool::connect_lazy("sqlite::memory:")?;
    let models = Models::new(db, state.path().to_owned())?;
    let selection = w::ModelSelection {
        role: Role::Transcription.into(),
        connection_id: CONNECTION_ID.into(),
        model: "qwen3-asr-0.6b".into(),
        ..Default::default()
    };
    let model = models.model(selection, connection()).await?;
    assert!(!model.metadata.image_input);
    // A tenth of a second of silence at the transcription rate.
    let pcm = vec![0_u8; 3200];
    let rate = crate::voice::TRANSCRIPTION_RATE;
    let text = crate::voice::transcribe(&model, rate, pcm, &CancellationToken::new()).await?;
    assert_eq!(text, "こんにちは");
    let args = std::fs::read_to_string(bin.join("llama-server.args"))?;
    for expected in ["--mmproj", "--no-mmproj-offload", "--jinja"] {
        assert!(args.contains(expected), "{expected}: {args}");
    }
    assert!(!args.contains("--image-max-tokens"), "{args}");
    models.local.stop_all().await;
    Ok(())
}
