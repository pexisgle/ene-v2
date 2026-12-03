//! Accept the actual bundled routes with only the approved network origin relocated.
use super::*;
use axum::{body::Bytes, http::HeaderMap};
use ene_rpc::model_selection::Role;
use private_fs::PrivateDir;

struct Fixture {
    _root: tempfile::TempDir,
    _server: tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
    models: Models,
    connection: Connection,
}

impl Fixture {
    async fn start(id: &str, role: Role, router: Router) -> Result<Self> {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", socket.local_addr()?);
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(socket, router).await
        }));

        let root = tempfile::tempdir()?;
        let path = root.path().join("package");
        let files = PrivateDir::ensure(&path)?;
        let providers = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/bundled");
        let raw = fs::read_to_string(providers.join(id).join("manifest.json"))?;
        let shipped: ene_plugin::Manifest = serde_json::from_str(&raw)?;
        let entry = &shipped.entrypoints[0];
        let approved = &entry.provider.as_ref().unwrap().destinations[0];
        files.write_atomic_durable("manifest.json", raw.replace(approved, &origin).as_bytes())?;
        if !entry.file.is_empty() {
            files.write_atomic_durable(
                &entry.file,
                &fs::read(providers.join(id).join(&entry.file))?,
            )?;
        }
        drop(files);
        let (models, mut connection) =
            fixture_models(root.path(), &path, &entry.id, origin).await?;
        let preset = crate::plugins::catalog::list(&models.db)
            .await?
            .presets
            .into_iter()
            .find(|preset| preset.plugin_id == id && preset.roles.contains(&role.into()))
            .context("bundled preset is missing")?;
        connection.endpoint = preset.endpoint;
        connection.adapter = preset.adapter;
        connection.options_json = preset.options_json;
        let mut tx = models.db.begin().await?;
        store::put_setting(&mut tx, connection.revision, &mut connection).await?;
        tx.commit().await?;
        Ok(Self {
            _root: root,
            _server: server,
            models,
            connection,
        })
    }

    async fn model(&self, role: Role, name: &str, dimensions: u32) -> Result<Model> {
        self.models
            .model(
                ModelSelection {
                    model: name.into(),
                    role: role.into(),
                    dimensions,
                    ..Default::default()
                },
                self.connection.clone(),
            )
            .await
    }
}

#[tokio::test]
async fn bundled_openai_ollama_and_sakura_send_chat_completions() -> Result<()> {
    for id in ["openai", "ollama", "sakura"] {
        let api = Router::new().route("/v1/chat/completions", post(|headers: HeaderMap, Json(request): Json<Value>| async move {
            assert!(!headers.contains_key("authorization"));
            assert_eq!(request["model"], "local-model");
            assert_eq!(request["messages"][0]["content"], "hello");
            Json(json!({"id":"local-1","object":"chat.completion","created":1,"model":"local-model",
                "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"local answer"}}]}))
        }));
        let fixture = Fixture::start(id, Role::Dialogue, api).await?;
        let model = fixture.model(Role::Dialogue, "local-model", 0).await?;
        assert_eq!(
            model
                .complete(CompletionRequest::new("hello"))
                .await?
                .text(),
            "local answer"
        );
    }
    Ok(())
}

#[tokio::test]
async fn bundled_sakura_embeddings_keep_pinned_and_discovered_widths() -> Result<()> {
    let api = Router::new().route(
        "/v1/embeddings",
        post(|Json(request): Json<Value>| async move {
            assert!(request.get("dimensions").is_none());
            assert_eq!(request["input"], json!(["sample"]));
            let size = if request["model"] == "multilingual-e5-large" {
                1024
            } else {
                7
            };
            Json(json!({"object":"list","model":request["model"],
            "data":[{"object":"embedding","index":0,"embedding":vec![0.5;size]}]}))
        }),
    );
    let fixture = Fixture::start("sakura", Role::Embedding, api).await?;
    for (name, known, observed) in [
        ("multilingual-e5-large", 1024, 1024),
        ("custom-model", 0, 7),
    ] {
        assert_eq!(
            catalog::embedding_dimensions(&fixture.connection, name),
            known
        );
        let model = fixture.model(Role::Embedding, name, known).await?;
        let vectors = model
            .embed(vec!["sample".into()], &CancellationToken::new())
            .await?;
        assert_eq!(vectors, [vec![0.5; observed]]);
    }
    Ok(())
}

#[tokio::test]
async fn bundled_openai_speech_preserves_pcm_and_transcribes_wav_multipart() -> Result<()> {
    let pcm = [1, 0, 2, 0];
    let wav = ene_rpc::pcm::encode_wav(16_000, &pcm)?;
    let speech = Router::new().route(
        "/v1/audio/speech",
        post(move |Json(request): Json<Value>| async move {
            assert_eq!(request["model"], "tts-1");
            assert_eq!(request["input"], "read this");
            assert_eq!(request["voice"], "alloy");
            assert_eq!(request["response_format"], "pcm");
            pcm.to_vec()
        }),
    );
    let fixture = Fixture::start("openai", Role::Synthesis, speech).await?;
    let tts = fixture.model(Role::Synthesis, "tts-1", 0).await?;
    let cancel = CancellationToken::new();
    assert_eq!(
        crate::voice::synthesize(
            &tts,
            "read this",
            "alloy".into(),
            &crate::voice::Tuning::default(),
            &cancel
        )
        .await?,
        (pcm.to_vec(), 24_000)
    );

    for package in ["openai", "sakura"] {
        let wav = wav.clone();
        let stt = Router::new().route(
            "/v1/audio/transcriptions",
            post(move |headers: HeaderMap, body: Bytes| {
                let wav = wav.clone();
                async move {
                    assert!(
                        headers["content-type"]
                            .to_str()
                            .unwrap()
                            .starts_with("multipart/form-data; boundary=")
                    );
                    assert!(body.windows(wav.len()).any(|bytes| bytes == wav));
                    assert!(String::from_utf8_lossy(&body).contains("whisper-1"));
                    Json(json!({"text":"transcribed"}))
                }
            }),
        );
        let fixture = Fixture::start(package, Role::Transcription, stt).await?;
        let model = fixture.model(Role::Transcription, "whisper-1", 0).await?;
        assert_eq!(
            crate::voice::transcribe(&fixture.models, &model, 16_000, pcm.into(), &cancel).await?,
            "transcribed"
        );
    }
    Ok(())
}

#[tokio::test]
async fn bundled_raw_stt_sends_wav_and_decodes_plain_text() -> Result<()> {
    let api = Router::new().route(
        "/asr",
        post(|headers: HeaderMap, body: Bytes| async move {
            assert_eq!(headers["content-type"], "application/octet-stream");
            assert_eq!(headers["accept"], "text/plain");
            assert_eq!(
                ene_rpc::pcm::decode_wav(&body).unwrap(),
                (vec![1, 0, 2, 0], 16_000)
            );
            "  raw transcript\n"
        }),
    );
    let fixture = Fixture::start("raw-stt", Role::Transcription, api).await?;
    let model = fixture.model(Role::Transcription, "raw", 0).await?;
    assert_eq!(
        crate::voice::transcribe(
            &fixture.models,
            &model,
            16_000,
            vec![1, 0, 2, 0],
            &CancellationToken::new()
        )
        .await?,
        "raw transcript"
    );
    Ok(())
}

#[tokio::test]
async fn bundled_gemini_speaks_and_transcribes_on_its_native_endpoints() -> Result<()> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let pcm = [1, 0, 2, 0];
    let wav = STANDARD.encode(ene_rpc::pcm::encode_wav(24_000, &pcm)?);
    let tts = Router::new().route("/v1beta/interactions", post(move |Json(body): Json<Value>| {
        let wav = wav.clone();
        async move {
            assert_eq!(body["generation_config"]["speech_config"][0]["voice"], "Kore");
            assert_eq!(body["input"][0]["content"][0]["text"], "speak");
            Json(json!({"id":"clip","status":"completed","steps":[{"type":"model_output","content":[{"type":"audio","mime_type":"audio/wav","data":wav}]}]}))
        }
    }));
    let fixture = Fixture::start("gemini", Role::Synthesis, tts).await?;
    let model = fixture
        .model(Role::Synthesis, "gemini-3.8-flash-lite-tts", 0)
        .await?;
    let cancel = CancellationToken::new();
    assert_eq!(
        crate::voice::synthesize(
            &model,
            "speak",
            "Kore".into(),
            &crate::voice::Tuning::default(),
            &cancel
        )
        .await?,
        (pcm.to_vec(), 24_000)
    );

    let stt = Router::new().route("/v1beta/models/gemini-3-flash-preview:generateContent", post(|Json(body): Json<Value>| async move {
        let clip = STANDARD.decode(body["contents"][0]["parts"][0]["inlineData"]["data"].as_str().unwrap()).unwrap();
        assert_eq!(ene_rpc::pcm::decode_wav(&clip).unwrap(), (vec![1,0,2,0], 16_000));
        Json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"voice transcript"}]},"finishReason":"STOP","index":0}],"modelVersion":"gemini-3-flash-preview","responseId":"transcript","usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":2,"totalTokenCount":10}}))
    }));
    let fixture = Fixture::start("gemini", Role::Transcription, stt).await?;
    let model = fixture
        .model(Role::Transcription, "gemini-3-flash-preview", 0)
        .await?;
    assert_eq!(
        crate::voice::transcribe(&fixture.models, &model, 16_000, pcm.into(), &cancel).await?,
        "voice transcript"
    );
    Ok(())
}

#[tokio::test]
async fn bundled_sakura_lists_and_synthesizes_on_its_voice_base_path() -> Result<()> {
    use axum::{extract::Query, routing::get};
    use std::collections::BTreeMap;
    let wav = ene_rpc::pcm::encode_wav(24_000, &[1, 0, 2, 0])?;
    let api = Router::new()
        .route(
            "/tts/v1/speakers",
            get(|| async { Json(json!([{"name":"voice","styles":[{"name":"normal","id":12}]}])) }),
        )
        .route(
            "/tts/v1/audio_query",
            post(|Query(query): Query<BTreeMap<String, String>>| async move {
                assert_eq!(query["speaker"], "12");
                assert_eq!(query["text"], "hello");
                Json(json!({"speedScale":1.0}))
            }),
        )
        .route(
            "/tts/v1/synthesis",
            post(move |Json(query): Json<Value>| {
                let wav = wav.clone();
                async move {
                    assert_eq!(query["speedScale"], 1.0);
                    wav
                }
            }),
        );
    let fixture = Fixture::start("sakura", Role::Synthesis, api).await?;
    let model = fixture.model(Role::Synthesis, "voicevox", 0).await?;
    assert_eq!(model.models().await?, ["12:voice（normal）"]);
    assert_eq!(
        crate::voice::synthesize(
            &model,
            "hello",
            "12:voice（normal）".into(),
            &crate::voice::Tuning::default(),
            &CancellationToken::new()
        )
        .await?,
        (vec![1, 0, 2, 0], 24_000)
    );
    Ok(())
}
