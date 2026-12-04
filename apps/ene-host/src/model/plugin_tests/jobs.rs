use super::*;
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    routing::get,
};
use rig_core::message::ToolName;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
struct Jobs {
    requests: parking_lot::Mutex<Vec<Value>>,
    received: parking_lot::Mutex<Vec<HeaderMap>>,
    polls: AtomicUsize,
    cancelled_job_polled: Notify,
    release_answer: Notify,
}

async fn submit(State(jobs): State<Arc<Jobs>>, Json(body): Json<Value>) -> Json<Value> {
    let mut requests = jobs.requests.lock();
    let id = match body["deployment"].as_str() {
        Some("cancel") => "cancel",
        _ if requests.is_empty() => "lookup",
        _ => "answer",
    };
    requests.push(body);
    Json(json!({"id": id}))
}

async fn poll(State(jobs): State<Arc<Jobs>>, Path(id): Path<String>) -> Json<Value> {
    let poll = jobs.polls.fetch_add(1, Ordering::SeqCst);
    Json(match id.as_str() {
        "cancel" => {
            jobs.cancelled_job_polled.notify_one();
            json!({"state":"pending","retry_ms":30000})
        }
        "lookup" if poll == 0 => json!({"state":"pending","retry_ms":1}),
        "lookup" => json!({
            "state":"tool", "id":"call-7", "name":"lookup",
            "arguments":{"q":7}, "context":{"ticket":"abc"}
        }),
        "answer" if poll == 2 => json!({"state":"progress","text":"answer: "}),
        "answer" => {
            jobs.release_answer.notified().await;
            json!({"state":"finished","text":"done","usage":{"total_tokens":555}})
        }
        _ => unreachable!(),
    })
}

async fn deployments(
    State(jobs): State<Arc<Jobs>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, u32>>,
) -> Json<Value> {
    assert_eq!(headers["x-organization"], "jobs-example");
    jobs.received.lock().push(headers);
    Json(match query.get("page") {
        Some(1) => json!({"models":[{"id":"jobs"}], "next_page":2}),
        Some(2) => json!({"models":[{"id":"jobs-2"}]}),
        _ => panic!("unexpected deployments page"),
    })
}

async fn chat(
    State(jobs): State<Arc<Jobs>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Json<Value> {
    jobs.received.lock().push(headers);
    assert_eq!(request["model"], "jobs");
    assert!(request["messages"].is_array());
    Json(
        json!({"id":"req-1","object":"chat.completion","created":1,"model":"jobs", "choices":[
            {"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"from Rig"}}
        ]}),
    )
}

async fn fixture(
    hybrid: bool,
) -> Result<(
    tempfile::TempDir,
    Models,
    Connection,
    Arc<Jobs>,
    tokio_util::task::AbortOnDropHandle<std::io::Result<()>>,
)> {
    let jobs = Arc::new(Jobs::default());
    let server = Router::new()
        .route("/v1/deployments", get(deployments))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/jobs", post(submit))
        .route("/v1/jobs/{id}", get(poll))
        .with_state(jobs.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/v1", listener.local_addr()?);
    let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, server).await
    }));
    let root = tempfile::tempdir()?;
    let path = root.path().join("plugin");
    fs::create_dir(&path)?;
    let mut manifest: Value = serde_json::from_str(include_str!(
        "../../../../../plugins/examples/job-provider/manifest.json"
    ))?;
    let provider = &mut manifest["entrypoints"][0]["provider"];
    provider["destinations"] = json!([endpoint]);
    if hybrid {
        provider["operations"] = json!({"llm":{"route":{"rig":"sakura"}}});
        provider["auth"] = json!({"type":"header","name":"x-test-token"});
    }
    fs::write(path.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    fs::copy(
        std::env::var("ENE_TEST_JOB_PROVIDER_WASM")?,
        path.join("provider.wasm"),
    )?;
    let (models, mut connection) = fixture_models(root.path(), &path, "llm", endpoint).await?;
    if hybrid {
        let package = Package::load(&path)?;
        let declared = package.entry("llm")?.provider.as_ref().unwrap();
        let identity = crate::plugins::catalog::auth_identity(declared)?;
        let mut tx = models.db.begin().await?;
        let mut plugin: Plugin = store::get(&mut tx, "plugin", &connection.plugin_id)
            .await?
            .unwrap();
        plugin
            .provider_auth_identities
            .insert(connection.entrypoint.clone(), identity.clone());
        store::put_setting(&mut tx, plugin.revision, &mut plugin).await?;
        connection.provider_auth_identity = identity;
        // This fixture-owned environment variable contains only the path of our test binary.
        connection.credential_env = Some("ENE_TEST_JOB_PROVIDER_WASM".into());
        store::put_setting(&mut tx, connection.revision, &mut connection).await?;
        tx.commit().await?;
    }
    Ok((root, models, connection, jobs, server))
}

#[tokio::test]
#[ignore = "requires the built job_provider Wasm example"]
async fn job_provider_round_trips_tool_results_and_cancels_polling() -> Result<()> {
    let (_root, models, connection, jobs, _server) = fixture(false).await?;
    let selection = |id: &str| ModelSelection {
        model: id.into(),
        ..Default::default()
    };
    let model = models.model(selection("jobs"), connection.clone()).await?;
    assert_eq!(model.models().await?, ["jobs", "jobs-2"]);
    let prompt = || Prompt {
        system: "policy",
        summary: "",
        history: &[],
        dynamic: "",
        input: "run",
    };
    let tool = ToolDefinition::new(
        ToolName::new("lookup")?,
        "Look up a value",
        json!({"type":"object"}),
    );
    let cancel = CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let answer = model.respond(prompt(), vec![tool], &cancel, Some(tx), |call| async move {
        assert_eq!(call.function.name, "lookup");
        assert_eq!(call.function.arguments["q"], 7);
        Ok(String::from("found"))
    });
    let watch = async {
        assert_eq!(rx.recv().await, Some(None)); // Reset tentative text before the tool round.
        assert_eq!(rx.recv().await, Some(Some("answer: ".into())));
        jobs.release_answer.notify_one();
        assert_eq!(rx.recv().await, Some(Some("done".into())));
        Ok(())
    };
    let (reply, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::try_join!(answer, watch)
    })
    .await??;
    assert_eq!(reply.text, "answer: done");
    assert_eq!(reply.usage.tokens, 555);
    {
        let sent = jobs.requests.lock();
        assert_eq!(sent.len(), 2);
        let history = sent[1]["conversation"].as_array().unwrap();
        assert!(
            history
                .iter()
                .any(|m| m["context"]["ticket"] == "abc" && m["content"][0]["id"] == "call-7")
        );
        let tool = &history.last().unwrap()["content"][0];
        assert_eq!(tool["id"], "call-7");
        assert_eq!(tool["content"][0]["text"], "found");
    }
    let model = models.model(selection("cancel"), connection).await?;
    let answer = model.respond(prompt(), vec![], &cancel, None, |_| async {
        Ok(String::new())
    });
    tokio::pin!(answer);
    tokio::select! {
        result = &mut answer => anyhow::bail!("poll completed before cancellation: {}", result.is_ok()),
        () = jobs.cancelled_job_polled.notified() => cancel.cancel(),
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(2), answer)
            .await?
            .is_err()
    );
    assert_eq!(jobs.polls.load(Ordering::SeqCst), 5);
    Ok(())
}

#[tokio::test]
#[ignore = "requires the built job_provider Wasm example"]
async fn job_provider_round_trips_a_rig_request_through_its_grant() -> Result<()> {
    let (_root, models, connection, jobs, _server) = fixture(true).await?;
    let model = models
        .model(
            ModelSelection {
                model: "jobs".into(),
                ..Default::default()
            },
            connection,
        )
        .await?;
    // A Rig route never runs the guest, so the request goes through the
    // package's grant without touching the job API.
    assert_eq!(model.text("system", "hello").await?, "from Rig");
    let received = jobs.received.lock();
    assert_eq!(received.len(), 1);
    let credential = std::env::var("ENE_TEST_JOB_PROVIDER_WASM")?;
    for headers in received.iter() {
        assert_eq!(headers["x-organization"], "jobs-example");
        assert_eq!(headers["x-test-token"].to_str()?, credential);
        assert!(!headers.contains_key("authorization"));
        assert!(
            headers.values().all(
                |value| value.as_bytes() != b"package" && value.as_bytes() != b"Bearer package"
            )
        );
    }
    assert!(jobs.requests.lock().is_empty());
    Ok(())
}
