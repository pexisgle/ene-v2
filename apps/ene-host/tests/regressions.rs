//! Faults this host once had, each kept from coming back: a device that
//! updates itself, parked tokens, saved settings and the images of a message.

mod support;

use anyhow::{Context as _, bail, ensure};
use ene_client_sdk::SdkError;
use ene_client_sdk::control::{CONTROL_WS_PATH, ControlSession};
use ene_client_sdk::voice::VOICE_WS_PATH;
use ene_domain::id::{BlobId, ClientId, CompanionId, ConnectionId, PluginId, UtteranceId};
use ene_domain::types::{ClientRole, ErrorReason, SpeakerKind};
use ene_host_kernel::models::{KIND_MODEL_ASSIGNMENT, StoredModelAssignment};
use ene_protocol::control::{
    ClientControlMessage, ClientUpdatePayload, HelloAuth, HelloPayload, ModelAssignmentEntry,
    ServerControlMessage, StateSnapshotPayload, TurnFailure, TurnPhase,
};
use ene_protocol::envelope::{CLOSE_FORBIDDEN, CLOSE_STATE_UNAVAILABLE};
use ene_protocol::http::PutModelAssignmentsRequest;
use ene_protocol::http::{
    ChatSendRequest, HistoryQuery, PutCompanionRequest, PutConnectionRequest,
};
use ene_protocol::voice::{ClientVoiceMessage, VoiceHelloPayload};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use support::{
    ANSWER, COMPANION, FRAME_TIMEOUT, HeldModel, HeldStimulus, LOCAL_CLIENT, MockModel, RawFrame,
    RawWs, TestHost, UnconfirmedDelete, assign_language_model, pair_device, presence_with,
    read_settings_frame,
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
async fn a_host_wide_save_keeps_a_companion_override_the_route_cannot_name() -> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    // An override stored under the id the route never names, as another scope
    // would keep it.
    let override_assignment = StoredModelAssignment {
        slot: "language".to_owned(),
        companion_id: Some(CompanionId::from(COMPANION)),
        connection_id: ConnectionId::from("mock"),
        model_id: "companion-model".to_owned(),
        settings: Default::default(),
    };
    host.host
        .store
        .put_record(
            KIND_MODEL_ASSIGNMENT,
            &override_assignment.key(),
            0,
            &override_assignment,
            "2026-01-01T00:00:00Z",
        )
        .await?;
    // The route saves only the host-wide slot, at the revision the screen
    // read after `with_language_model` stored it.
    host.http
        .put_model_assignments(&PutModelAssignmentsRequest {
            assignments: vec![ModelAssignmentEntry {
                slot: "language".to_owned(),
                connection_id: ConnectionId::from("mock"),
                model: "host-model".to_owned(),
                settings: BTreeMap::new(),
                revision: 1,
            }],
        })
        .await?;
    let kept = host.host.kernel.list_model_assignments().await?;
    ensure!(kept.len() == 2, "{kept:?}");
    ensure!(
        kept.iter().any(|a| {
            a.companion_id == Some(CompanionId::from(COMPANION)) && a.model_id == "companion-model"
        }),
        "the override survives the route: {kept:?}"
    );
    ensure!(
        kept.iter()
            .any(|a| a.companion_id.is_none() && a.model_id == "host-model"),
        "the host-wide slot was saved: {kept:?}"
    );
    Ok(())
}

#[tokio::test]
async fn an_uploaded_image_reaches_the_model() -> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut session = ControlSession::connect(&config).await?;
    let image = host.http.upload_blob(vec![1, 2, 3], "image/png").await?;
    let mut message = ChatSendRequest {
        utterance_id: UtteranceId::new_uuid(),
        companion_id: None,
        text: String::new(),
        attachments: Vec::new(),
        blob_ids: vec![image.blob_id],
    };
    host.http.send_chat(&message).await?;
    ensure!(wait_for_turn(&mut session).await? == TurnPhase::Completed);
    let asked = serde_json::to_string(&*model.requests.lock().expect("requests"))?;
    ensure!(asked.contains("data:image/png;base64,AQID"), "{asked}");

    message.utterance_id = UtteranceId::new_uuid();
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

#[tokio::test]
async fn a_reconnected_device_gets_a_snapshot_and_not_the_frames_from_before() -> anyhow::Result<()>
{
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut first = ControlSession::connect(&config).await?;
    let first_session = first.session_id().to_owned();

    // A sentence the person typed, which the timeline keeps.
    host.http.send_chat(&said("むかしの話")).await?;
    wait_for(&mut first, |message| {
        matches!(message, ServerControlMessage::ChatMessage(chat) if chat.text == "むかしの話")
    })
    .await?;
    ensure!(wait_for_turn(&mut first).await? == TurnPhase::Completed);
    drop(first);

    // The same device comes back as a new session, and the old frames are old
    // news: the snapshot already carries where they left off.
    let mut second = ControlSession::connect(&config).await?;
    ensure!(
        second.session_id() != first_session,
        "a reconnect is a new session"
    );
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let mut started = Vec::new();
    loop {
        let Some((_, message)) = tokio::time::timeout_at(deadline, second.recv()).await?? else {
            bail!("the socket closed before the state it starts from arrived");
        };
        let ended = matches!(message, ServerControlMessage::StateSettings(_));
        started.push(message);
        if ended {
            break;
        }
    }
    let snapshot = started
        .iter()
        .find_map(|message| match message {
            ServerControlMessage::StateSnapshot(snapshot) => Some(snapshot.as_ref()),
            _ => None,
        })
        .context("the connection starts from a snapshot")?;
    ensure!(
        snapshot.latest_message_id.is_some(),
        "the snapshot knows where the timeline stands"
    );
    ensure!(
        !started.iter().any(|message| matches!(
            message,
            ServerControlMessage::ChatMessage(_) | ServerControlMessage::TurnDelta(_)
        )),
        "nothing from before the reconnect is sent twice: {started:?}"
    );

    // A sentence typed now arrives at once, so the silence above was real.
    host.http.send_chat(&said("あたらしい話")).await?;
    wait_for(&mut second, |message| {
        matches!(message, ServerControlMessage::ChatMessage(chat) if chat.text == "あたらしい話")
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_device_that_connects_mid_reply_gets_the_text_so_far_and_the_rest() -> anyhow::Result<()>
{
    let model = HeldModel::start().await?;
    let host = TestHost::start()
        .await?
        .with_language_endpoint(&model.base_url)
        .await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut desk = ControlSession::connect(&config).await?;

    host.http.send_chat(&said("こんにちは")).await?;
    // The first words reach the desk, and the rest of the reply is held back.
    wait_for(&mut desk, |message| {
        matches!(message, ServerControlMessage::TurnDelta(delta) if delta.text == "こんにちは！")
    })
    .await?;
    model.wait_opened().await?;
    drop(desk);

    let mut again = ControlSession::connect(&config).await?;
    let state = snapshot(&mut again).await?;
    let turn = state
        .active_turns
        .first()
        .context("the running turn is in the snapshot")?;
    ensure!(
        turn.buffered_text == "こんにちは！",
        "{:?}",
        turn.buffered_text
    );

    model.release();
    let mut streamed = turn.buffered_text.clone();
    let saved = loop {
        match next_frame(&mut again).await? {
            ServerControlMessage::TurnDelta(delta) => streamed.push_str(&delta.text),
            ServerControlMessage::ChatMessage(chat)
                if chat.speaker_kind == SpeakerKind::Companion =>
            {
                break chat;
            }
            _ => {}
        }
    };
    ensure!(saved.text == ANSWER, "{:?}", saved.text);
    ensure!(
        streamed == ANSWER,
        "the text in the snapshot plus the deltas after it is the whole reply: {streamed:?}"
    );
    Ok(())
}

#[tokio::test]
async fn two_devices_share_one_timeline_and_one_companion() -> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    let phone_token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let mut desk =
        ControlSession::connect(&host.control_config(LOCAL_CLIENT, &host.host.local_token)).await?;
    let mut phone = ControlSession::connect(&host.control_config("phone", &phone_token)).await?;
    // Both devices have synced, so what follows is what the test caused.
    read_settings_frame(&mut desk).await?;
    read_settings_frame(&mut phone).await?;

    // A connection saved on the desk reaches the phone as `state.settings`.
    save_connection(&host, "書斎の接続").await?;
    wait_for(&mut phone, |message| {
        matches!(
            message,
            ServerControlMessage::StateSettings(settings)
                if settings
                    .connections
                    .iter()
                    .any(|saved| saved.display_name == "書斎の接続")
        )
    })
    .await?;

    // A sentence typed on the desk shows on the phone as `chat.message`.
    host.http.send_chat(&said("こんにちは")).await?;
    wait_for(&mut phone, |message| {
        matches!(message, ServerControlMessage::ChatMessage(chat) if chat.text == "こんにちは")
    })
    .await?;
    ensure!(wait_for_turn(&mut desk).await? == TurnPhase::Completed);

    // The person calls the companion onto the phone over HTTP, and the phone
    // speaks from then on: a sentence is only for the companion on its device.
    let phone_http = host.with_token(&phone_token);
    phone_http
        .call_companion(&CompanionId::from(COMPANION))
        .await?;
    wait_for(&mut phone, |message| {
        matches!(
            message,
            ServerControlMessage::StatePresences { presences, .. }
                if presences.iter().any(|presence| {
                    presence.client_id == ClientId::from("phone")
                        && presence
                            .active_companion_ids
                            .contains(&CompanionId::from(COMPANION))
                })
        )
    })
    .await?;
    match host.http.send_chat(&said("もう一度")).await {
        Err(SdkError::Http { status, error }) => ensure!(
            status == 409 && error.reason == ErrorReason::NotPresent,
            "the desk may not speak while the phone holds the companion: {status} {error:?}"
        ),
        other => bail!("a companion on another device must be refused, got {other:?}"),
    }

    phone_http.send_chat(&said("もう一度")).await?;
    let mut on_phone = String::new();
    loop {
        match next_frame(&mut phone).await? {
            ServerControlMessage::TurnDelta(delta) => on_phone.push_str(&delta.text),
            ServerControlMessage::TurnState(state)
                if matches!(
                    state.phase,
                    TurnPhase::Completed | TurnPhase::Failed | TurnPhase::Stopped
                ) =>
            {
                break;
            }
            _ => {}
        }
    }
    ensure!(
        on_phone == ANSWER,
        "the phone draws the reply: {on_phone:?}"
    );

    // The desk sees the turn's state and draws no part of the reply.
    let mut drawn = 0;
    loop {
        match next_frame(&mut desk).await? {
            ServerControlMessage::TurnDelta(_) => drawn += 1,
            ServerControlMessage::TurnState(state)
                if matches!(
                    state.phase,
                    TurnPhase::Completed | TurnPhase::Failed | TurnPhase::Stopped
                ) =>
            {
                break;
            }
            _ => {}
        }
    }
    ensure!(
        drawn == 0,
        "the desk draws nothing while the phone holds it"
    );
    Ok(())
}

#[tokio::test]
async fn history_epoch_moves_when_the_timeline_loses_a_message() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    // A connection that never answers, so every turn fails before it speaks and
    // the sentence the person typed is taken back.
    assign_language_model(&host.http, "http://127.0.0.1:9").await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut session = ControlSession::connect(&config).await?;
    let before = snapshot(&mut session).await?.history_epoch;

    host.http.send_chat(&said("これは失敗する")).await?;
    let (phase, failure) = wait_for_ending(&mut session).await?;
    ensure!(phase == TurnPhase::Failed, "{phase:?}");
    let retracted = failure.and_then(|failure| failure.retracted_text);
    ensure!(
        retracted.as_deref() == Some("これは失敗する"),
        "the unanswered sentence goes back to the input box: {retracted:?}"
    );

    let mut after_retraction = ControlSession::connect(&config).await?;
    let retraction = snapshot(&mut after_retraction).await?.history_epoch;
    ensure!(
        retraction > before,
        "a retracted message moves the epoch on: {before} -> {retraction}"
    );

    host.http.erase_history(None).await?;
    wait_for(&mut after_retraction, |message| {
        matches!(message, ServerControlMessage::HistoryErased { .. })
    })
    .await?;
    let mut after_erase = ControlSession::connect(&config).await?;
    let erased = snapshot(&mut after_erase).await?.history_epoch;
    ensure!(
        erased > retraction,
        "erasing the history moves the epoch on: {retraction} -> {erased}"
    );
    Ok(())
}

#[tokio::test]
async fn a_voice_socket_naming_a_previous_session_is_refused() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let token = host.host.local_token.clone();
    let config = host.control_config(LOCAL_CLIENT, &token);
    let first = ControlSession::connect(&config).await?;
    let stale = first.session_id().to_owned();
    drop(first);

    // The device reconnects, so the session the old socket named is gone.
    let second = ControlSession::connect(&config).await?;
    ensure!(second.session_id() != stale, "a reconnect is a new session");

    let mut voice = RawWs::connect(host.addr(), VOICE_WS_PATH, Some(&token)).await?;
    voice.send_text(&voice_hello(&token, &stale)?).await?;
    let refused = voice
        .wait_for(|frame| matches!(frame, RawFrame::Close(_)))
        .await?;
    ensure!(
        refused == RawFrame::Close(CLOSE_FORBIDDEN),
        "the voice socket refuses a session the device no longer holds: {refused:?}"
    );

    // The session the device does hold is still welcome.
    let mut live = RawWs::connect(host.addr(), VOICE_WS_PATH, Some(&token)).await?;
    live.send_text(&voice_hello(&token, second.session_id())?)
        .await?;
    let welcome = live
        .wait_for(|frame| matches!(frame, RawFrame::Text(_)))
        .await?;
    ensure!(
        matches!(&welcome, RawFrame::Text(text) if text.contains(second.session_id())),
        "the voice socket names the current session: {welcome:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_connection_whose_state_cannot_be_read_leaves_no_presence_behind() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    // A stored check that no longer decodes makes the settings unreadable, so
    // the connection closes with `1011` instead of showing an empty world.
    host.host
        .store
        .put_record(
            ene_host::state::KIND_CONNECTION_CHECK,
            "broken",
            0,
            &json!({ "this": "is not a connection check" }),
            "2026-01-01T00:00:00Z",
        )
        .await?;

    let token = host.host.local_token.clone();
    let mut raw = RawWs::connect(host.addr(), CONTROL_WS_PATH, Some(&token)).await?;
    raw.send_text(&control_hello(&token)?).await?;
    let refused = raw
        .wait_for(|frame| matches!(frame, RawFrame::Close(_)))
        .await?;
    ensure!(
        refused == RawFrame::Close(CLOSE_STATE_UNAVAILABLE),
        "a state this host cannot read closes with 1011: {refused:?}"
    );

    // The session that never finished starting leaves no ghost behind, so it
    // holds no companion either.
    let presences = host.host.kernel.subscribe().presences;
    ensure!(
        presences.is_empty(),
        "no presence is left behind: {presences:?}"
    );
    Ok(())
}

/// A control `hello` as a client writes it on the wire.
fn control_hello(token: &str) -> anyhow::Result<String> {
    let hello = ClientControlMessage::Hello(HelloPayload {
        auth: Some(HelloAuth {
            token: token.to_owned(),
        }),
        client_id: ClientId::from(LOCAL_CLIENT),
        label: "書斎の PC".to_owned(),
        watch_kinds: Vec::new(),
        presence: Some(presence_with(None, false)),
        node: None,
    });
    Ok(serde_json::to_string(&hello.to_envelope(None)?)?)
}

#[tokio::test]
async fn a_deleted_companion_is_announced_even_when_a_plugin_does_not_confirm() -> anyhow::Result<()>
{
    let host = TestHost::start_with(vec![Arc::new(UnconfirmedDelete)]).await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut desk = ControlSession::connect(&config).await?;
    read_settings_frame(&mut desk).await?;

    // The plugin never confirms, so the route answers the typed partial-erase
    // error even though the companion is gone.
    match host
        .http
        .delete_companion(&CompanionId::from(COMPANION), false)
        .await
    {
        Err(SdkError::Http { status, error }) => ensure!(
            status == 500 && error.reason == ErrorReason::PartialEraseFailed,
            "{status} {error:?}"
        ),
        other => bail!("a deletion without every confirmation must be reported: {other:?}"),
    }

    // The other devices are told what is left, instead of keeping a companion
    // that no longer exists.
    wait_for(&mut desk, |message| {
        matches!(
            message,
            ServerControlMessage::StateCompanions { companions }
                if companions
                    .iter()
                    .all(|companion| companion.companion_id != CompanionId::from(COMPANION))
        )
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_sentence_survives_a_client_that_drops_its_request() -> anyhow::Result<()> {
    let held = Arc::new(HeldStimulus::new());
    let model = MockModel::start().await?;
    let host = TestHost::start_with(vec![held.clone()])
        .await?
        .with_language_model(&model)
        .await?;
    let mut session =
        ControlSession::connect(&host.control_config(LOCAL_CLIENT, &host.host.local_token)).await?;
    read_settings_frame(&mut session).await?;

    // The request goes out and the client disappears while the hook still runs.
    let http = host.http.clone();
    let sentence = said("こんにちは");
    let request = tokio::spawn(async move { http.send_chat(&sentence).await });
    held.wait_entered().await?;
    request.abort();
    ensure!(
        request.await.is_err(),
        "the client dropped its request, so its answer is lost"
    );

    // The sentence the person sent runs to completion anyway.
    held.release();
    ensure!(
        wait_for_turn(&mut session).await? == TurnPhase::Completed,
        "the turn the dropped request started finished"
    );
    let page = host
        .http
        .history(&HistoryQuery {
            companion_id: None,
            before: None,
            after: None,
            limit: 50,
        })
        .await?;
    ensure!(
        page.messages
            .iter()
            .any(|message| message.text == "こんにちは"),
        "the sentence was stored: {:?}",
        page.messages
    );
    ensure!(
        page.messages.iter().any(|message| message.text == ANSWER),
        "the answer was stored too"
    );
    Ok(())
}

/// A voice `hello` as a client writes it on the wire.
fn voice_hello(token: &str, session_id: &str) -> anyhow::Result<String> {
    let hello = ClientVoiceMessage::Hello(VoiceHelloPayload {
        auth: Some(HelloAuth {
            token: token.to_owned(),
        }),
        client_id: ClientId::from(LOCAL_CLIENT),
        session_id: session_id.to_owned(),
    });
    Ok(serde_json::to_string(&hello.to_envelope(None)?)?)
}

/// The next frame, failing when the socket closed or nothing came.
async fn next_frame(session: &mut ControlSession) -> anyhow::Result<ServerControlMessage> {
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    match tokio::time::timeout_at(deadline, session.recv()).await? {
        Ok(Some((_, message))) => Ok(message),
        Ok(None) => bail!("the socket closed"),
        Err(_) => bail!("no frame arrived in {FRAME_TIMEOUT:?}"),
    }
}

/// Reads frames until one matches `wanted`, answering it.
async fn wait_for(
    session: &mut ControlSession,
    wanted: impl Fn(&ServerControlMessage) -> bool,
) -> anyhow::Result<ServerControlMessage> {
    loop {
        let message = next_frame(session).await?;
        if let ServerControlMessage::Error(error) = &message {
            bail!("the host refused: {error:?}");
        }
        if wanted(&message) {
            return Ok(message);
        }
    }
}

/// Reads until a turn ends, answering its phase and why it failed.
async fn wait_for_ending(
    session: &mut ControlSession,
) -> anyhow::Result<(TurnPhase, Option<TurnFailure>)> {
    loop {
        match next_frame(session).await? {
            ServerControlMessage::TurnState(state)
                if matches!(
                    state.phase,
                    TurnPhase::Completed | TurnPhase::Failed | TurnPhase::Stopped
                ) =>
            {
                return Ok((state.phase, state.failure));
            }
            ServerControlMessage::Error(error) => bail!("the host refused: {error:?}"),
            _ => {}
        }
    }
}

/// The `state.snapshot` a fresh connection starts from.
async fn snapshot(session: &mut ControlSession) -> anyhow::Result<StateSnapshotPayload> {
    let message = wait_for(session, |message| {
        matches!(message, ServerControlMessage::StateSnapshot(_))
    })
    .await?;
    let ServerControlMessage::StateSnapshot(snapshot) = message else {
        bail!("the frame was not a `state.snapshot`");
    };
    Ok(*snapshot)
}

/// The body the person's own sentence is sent with, under an id of its own.
fn said(text: &str) -> ChatSendRequest {
    ChatSendRequest {
        utterance_id: UtteranceId::new_uuid(),
        companion_id: Some(CompanionId::from(COMPANION)),
        text: text.to_owned(),
        attachments: Vec::new(),
        blob_ids: Vec::new(),
    }
}

/// Saves one provider connection, as a settings screen does.
async fn save_connection(host: &TestHost, name: &str) -> anyhow::Result<()> {
    let settings = BTreeMap::from([
        ("adapter".to_owned(), json!("openai_compatible")),
        ("endpoint".to_owned(), json!("http://127.0.0.1:9/v1")),
    ]);
    host.http
        .put_connection(
            &ConnectionId::from("second"),
            &PutConnectionRequest {
                display_name: name.to_owned(),
                provider: PluginId::from("ene.providers"),
                settings,
                revision: 0,
            },
        )
        .await?;
    Ok(())
}
