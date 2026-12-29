//! Faults this host once had, each kept from coming back: a device that
//! updates itself, parked tokens, saved settings and the images of a message.

mod support;

use anyhow::{Context as _, bail, ensure};
use ene_client_sdk::SdkError;
use ene_client_sdk::control::ControlSession;
use ene_domain::id::{BlobId, CompanionId, ConnectionId, PluginId};
use ene_domain::types::{ClientRole, ErrorReason};
use ene_protocol::control::{
    ClientControlMessage, ClientUpdatePayload, CompanionTarget, ModelAssignmentEntry,
    ServerControlMessage, TurnPhase,
};
use ene_protocol::http::PutModelAssignmentsRequest;
use ene_protocol::http::{ChatSendRequest, PutCompanionRequest, PutConnectionRequest};
use serde_json::json;
use std::collections::BTreeMap;
use support::{
    COMPANION, FRAME_TIMEOUT, LOCAL_CLIENT, MockModel, TestHost, pair_device, read_settings_frame,
};

#[tokio::test]
async fn a_device_that_updates_itself_keeps_its_socket() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut session = ControlSession::connect(&config).await?;
    session
        .send(
            &ClientControlMessage::ClientUpdate(ClientUpdatePayload {
                label: Some("書斎の PC".to_owned()),
                watch_kinds: None,
                presence: config.presence.clone(),
                node: None,
            }),
            None,
        )
        .await?;
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    loop {
        let Some((_, message)) = tokio::time::timeout_at(deadline, session.recv()).await?? else {
            bail!("the socket closed on a `client.update`");
        };
        if let ServerControlMessage::StatePresences { ref presences, .. } = message
            && presences
                .iter()
                .any(|presence| presence.label == "書斎の PC")
        {
            return Ok(());
        }
    }
}

#[tokio::test]
async fn a_collected_token_leaves_no_file_behind() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    ensure!(
        parked_tokens(&host)?.is_empty(),
        "the token was handed out, so no copy may stay on disk: {:?}",
        parked_tokens(&host)?
    );
    Ok(())
}

/// The token files waiting for a device.
fn parked_tokens(host: &TestHost) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let folder = host.state_dir().join("runtime/pairings");
    if !folder.exists() {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        found.push(entry?.path());
    }
    found.retain(|path| path.extension().is_some_and(|name| name == "token"));
    Ok(found)
}

/// Reads until a turn ends, answering how; an `error` frame is a failure.
async fn wait_for_turn(session: &mut ControlSession) -> anyhow::Result<TurnPhase> {
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    loop {
        let Some((_, message)) = tokio::time::timeout_at(deadline, session.recv()).await?? else {
            bail!("the socket closed before the turn ended");
        };
        match message {
            ServerControlMessage::TurnState(state)
                if matches!(
                    state.phase,
                    TurnPhase::Completed | TurnPhase::Failed | TurnPhase::Stopped
                ) =>
            {
                return Ok(state.phase);
            }
            ServerControlMessage::Error(error) => bail!("the host refused: {error:?}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn saving_a_connection_again_keeps_its_key_until_it_is_emptied() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let id = ConnectionId::from("cloud");
    let save = async |name: &str, key: Option<serde_json::Value>, revision: u64| {
        let mut settings = BTreeMap::from([("adapter".to_owned(), json!("openai_compatible"))]);
        settings.insert("endpoint".to_owned(), json!("http://127.0.0.1:9/v1"));
        if let Some(key) = key {
            settings.insert("api_key".to_owned(), key);
        }
        host.http
            .put_connection(
                &id,
                &PutConnectionRequest {
                    display_name: name.to_owned(),
                    provider: PluginId::from("ene.providers"),
                    settings,
                    revision,
                },
            )
            .await
    };
    let shown = async || -> anyhow::Result<serde_json::Value> {
        let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
        let mut session = ControlSession::connect(&config).await?;
        let frame = read_settings_frame(&mut session).await?;
        frame.connections().pop().context("the saved connection")
    };

    save("Cloud", Some(json!("sk-secret")), 0).await?;
    // The two ways a screen that never sees the key can save the rest.
    save("Renamed", None, 1).await?;
    save("Renamed again", Some(json!(null)), 2).await?;
    let view = shown().await?;
    ensure!(!view.to_string().contains("sk-secret"), "{view}");
    ensure!(
        view["settings"].get("api_key") == Some(&json!(null)),
        "a saved key shows as null: {view}"
    );

    save("Cloud", Some(json!("")), 3).await?;
    let view = shown().await?;
    ensure!(
        view["settings"].get("api_key").is_none(),
        "a removed key does not show at all: {view}"
    );
    Ok(())
}

#[tokio::test]
async fn a_stale_screen_cannot_undo_a_model_assignment() -> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    let save = async |name: &str, revision: u64| {
        host.http
            .put_model_assignments(&PutModelAssignmentsRequest {
                assignments: vec![ModelAssignmentEntry {
                    slot: "language".to_owned(),
                    connection_id: ConnectionId::from("mock"),
                    model: name.to_owned(),
                    settings: BTreeMap::new(),
                    revision,
                }],
            })
            .await
    };
    save("newer-model", 1).await?;
    match save("older-model", 1).await {
        Err(SdkError::Http { status, error }) => ensure!(
            status == 409 && error.reason == ErrorReason::ChangedElsewhere,
            "{status} {error:?}"
        ),
        other => bail!("a stale save was accepted: {other:?}"),
    }
    let kept = host.host.kernel.list_model_assignments().await?;
    ensure!(kept[0].model_id == "newer-model", "{kept:?}");
    Ok(())
}

#[tokio::test]
async fn an_uploaded_image_reaches_the_model() -> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut session = ControlSession::connect(&config).await?;
    session
        .send(
            &ClientControlMessage::CompanionCall(CompanionTarget {
                companion_id: CompanionId::from(COMPANION),
            }),
            None,
        )
        .await?;
    let image = host.http.upload_blob(vec![1, 2, 3], "image/png").await?;
    let mut message = ChatSendRequest {
        message_id: "m-1".to_owned(),
        companion_id: None,
        text: String::new(),
        attachments: Vec::new(),
        blob_ids: vec![image.blob_id],
    };
    host.http.send_chat(&message).await?;
    ensure!(wait_for_turn(&mut session).await? == TurnPhase::Completed);
    let asked = serde_json::to_string(&*model.requests.lock().expect("requests"))?;
    ensure!(asked.contains("data:image/png;base64,AQID"), "{asked}");

    message.message_id = "m-2".to_owned();
    message.blob_ids = vec![BlobId::from("gone")];
    match host.http.send_chat(&message).await {
        Err(SdkError::Http { status: 404, .. }) => Ok(()),
        other => bail!("a message lost its image in silence: {other:?}"),
    }
}

#[tokio::test]
async fn editing_a_companion_keeps_its_voices() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let id = CompanionId::from(COMPANION);
    let store = &host.host.store;
    let saved = store.get_companion(&id).await?.context("the companion")?;
    let voices = r#"[{"adapter":"local","voice":"v1"}]"#;
    let revision = store
        .put_companion(
            saved.revision,
            &ene_store::companions::NewCompanion {
                id: id.clone(),
                avatar_sha256: saved.avatar_sha256.clone(),
                profile: saved.profile.clone(),
                voices_json: voices.to_owned(),
            },
            "2026-01-01T00:00:00Z",
        )
        .await?;
    let mut profile = saved.profile;
    profile.persona = "少し落ち着いた".to_owned();
    host.http
        .put_companion(
            &id,
            &PutCompanionRequest {
                profile,
                avatar_sha256: saved.avatar_sha256,
                revision,
            },
        )
        .await?;
    let edited = store.get_companion(&id).await?.context("the companion")?;
    ensure!(edited.profile.persona == "少し落ち着いた");
    ensure!(edited.voices_json == voices, "{}", edited.voices_json);
    Ok(())
}
