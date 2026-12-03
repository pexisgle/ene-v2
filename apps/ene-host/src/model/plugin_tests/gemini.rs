use super::*;
use axum::extract::State;
use rig_core::message::ToolName;

const MODEL: &str = "gemini-3-flash-preview";
const SIGNATURE: &str = "c2lnbmVkLWNvbnRpbnVhdGlvbg==";

async fn generate(
    State(requests): State<Arc<parking_lot::Mutex<Vec<Value>>>>,
    Json(request): Json<Value>,
) -> ([(axum::http::HeaderName, &'static str); 1], String) {
    let mut requests = requests.lock();
    let part = if requests.is_empty() {
        json!({"thoughtSignature": SIGNATURE, "functionCall":{"name":"lookup","args":{"key":"color"}}})
    } else {
        json!({"text":"The color is blue."})
    };
    requests.push(request);
    let frame = json!({
        "candidates":[{"content":{"role":"model","parts":[part]},"finishReason":"STOP","index":0}],
        "modelVersion":MODEL,"responseId":"fixture",
        "usageMetadata":{"promptTokenCount":23,"candidatesTokenCount":4,"totalTokenCount":27}
    });
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {frame}\n\n"),
    )
}

#[tokio::test]
async fn declared_gemini_replays_signed_function_calls_with_their_results() -> Result<()> {
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let router = Router::new()
        .route(
            &format!("/v1beta/models/{MODEL}:streamGenerateContent"),
            post(generate),
        )
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, router).await
    }));

    let root = tempfile::tempdir()?;
    let path = root.path().join("plugin");
    fs::create_dir(&path)?;
    let mut manifest: Value = serde_json::from_str(include_str!(
        "../../../../../plugins/bundled/gemini/manifest.json"
    ))?;
    let provider = &mut manifest["entrypoints"][0]["provider"];
    provider["destinations"] = json!([endpoint]);
    for op in provider["operations"].as_object_mut().unwrap().values_mut() {
        op["preset"]["endpoint"] = json!(endpoint);
    }
    fs::write(path.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    let (models, connection) = fixture_models(root.path(), &path, "models", endpoint).await?;
    let model = models
        .model(
            ModelSelection {
                model: MODEL.into(),
                ..Default::default()
            },
            connection,
        )
        .await?;
    let prompt = Prompt {
        system: "Look up the answer",
        summary: "",
        history: &[],
        dynamic: "",
        input: "color?",
    };
    let tool = ToolDefinition::new(
        ToolName::new("lookup")?,
        "Look up a value",
        json!({"type":"object","properties":{"key":{"type":"string"}}}),
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let reply = model
        .respond(
            prompt,
            vec![tool],
            &CancellationToken::new(),
            Some(tx),
            |call| async move {
                assert_eq!(call.function.name, "lookup");
                assert_eq!(call.function.arguments["key"], "color");
                Ok(String::from("blue"))
            },
        )
        .await?;
    assert_eq!(reply.text, "The color is blue.");
    assert_eq!(rx.recv().await, Some(None));
    assert_eq!(rx.recv().await, Some(Some(reply.text)));
    let requests = requests.lock();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]["tools"][0]["functionDeclarations"][0]["name"],
        "lookup"
    );
    let history = requests[1]["contents"].as_array().unwrap();
    let assistant = history.iter().find(|m| m["role"] == "model").unwrap();
    let call = &assistant["parts"][0];
    assert_eq!(call["functionCall"]["name"], "lookup");
    assert_eq!(call["functionCall"]["args"]["key"], "color");
    assert_eq!(call["thoughtSignature"], SIGNATURE);
    let last = history.last().unwrap();
    assert_eq!(last["role"], "user");
    let result = &last["parts"][0]["functionResponse"];
    assert_eq!(result["name"], "lookup");
    assert_eq!(result["response"]["result"], "blue");
    Ok(())
}
