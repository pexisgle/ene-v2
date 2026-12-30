//! End-to-end behaviour of a real `ene-host`: a bound server, the real
//! `ene-client-sdk`, and a real OpenAI-compatible mock provider the standard
//! plugin calls over HTTP.
//!
//! Nothing internal is stubbed. Each test starts its own host on a fresh state
//! folder with the repository's bundled character, talks to it over its own
//! socket, and reads back what the store and the kernel actually did.

mod support;

use anyhow::{Context as _, bail, ensure};
use ene_client_sdk::control::{CONTROL_WS_PATH, ControlSession};
use ene_client_sdk::http::SdkError;
use ene_client_sdk::voice::{VoiceFrame, VoiceSession};
use ene_domain::expression::ExpressionKind;
use ene_domain::id::{ClientId, CompanionId, UtteranceId};
use ene_domain::safety::StimulusKind;
use ene_domain::types::{ClientRole, ErrorReason, SpeakerKind, Urgency};
use ene_protocol::control::{
    ChatMessagePayload, ClientControlMessage, ClientUpdatePayload, ReplyPayload,
    ServerControlMessage, StimulusInput, TurnPhase,
};
use ene_protocol::derive_pairing_sas;
use ene_protocol::http::{
    ChatSendRequest, CreatePairingRequest, HistoryQuery, PairingStatus, StimulusRequest, UsageQuery,
};
use ene_protocol::voice::{ClientVoiceMessage, VoiceBinaryHeader, VoiceFormat, VoiceStartPayload};
use support::{
    COMPANION, FRAME_TIMEOUT, LOCAL_CLIENT, MockModel, RawFrame, RawHttp, RawWs, TestHost,
};

/// One turn as the Control WS showed it.
#[derive(Debug, Default)]
struct Turn {
    /// The utterance the turn answers, as the frames name it.
    origin_utterance_id: Option<UtteranceId>,
    /// Every streamed display delta, in order.
    deltas: String,
    /// Every body expression the turn fired.
    expressions: Vec<(ExpressionKind, String)>,
    /// Every confirmed message the turn broadcast.
    messages: Vec<ChatMessagePayload>,
    /// Every phase the turn went through.
    phases: Vec<TurnPhase>,
    /// Why the turn failed, when it did.
    failure: Option<ene_protocol::control::TurnFailure>,
}

impl Turn {
    /// Whether the turn reached a terminal phase.
    fn ended(&self) -> bool {
        self.phases.iter().any(|phase| {
            matches!(
                phase,
                TurnPhase::Completed | TurnPhase::Stopped | TurnPhase::Failed
            )
        })
    }
}

#[tokio::test]
async fn health_is_open_and_everything_else_needs_the_device_token() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let anonymous = host.anonymous();

    let health = anonymous.health().await?;
    ensure!(health.status == "ok", "the host answers `ok`");
    ensure!(
        health.supported_versions.contains(&1),
        "the host speaks protocol version 1"
    );

    let refused = anonymous.list_clients().await;
    match refused {
        Err(SdkError::Http { status, error }) => {
            ensure!(
                status == 401,
                "an unauthenticated call is refused: {status}"
            );
            ensure!(
                error.reason == ErrorReason::Unauthorized,
                "the reason is typed: {:?}",
                error.reason
            );
        }
        other => bail!("a missing token must be refused, got {other:?}"),
    }

    let wrong = host.with_token("not-a-token").list_clients().await;
    match wrong {
        Err(SdkError::Http { status, .. }) => ensure!(status == 401, "an unknown token is 401"),
        other => bail!("an unknown token must be refused, got {other:?}"),
    }

    let page = reqwest::get(host.host.base_url.as_str()).await?;
    ensure!(
        page.status() == reqwest::StatusCode::NOT_FOUND,
        "`GET /` is reserved for the future web client"
    );
    Ok(())
}

#[tokio::test]
async fn a_pairing_hands_its_token_out_once_and_the_device_then_connects() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let anonymous = host.anonymous();

    let created = host
        .http
        .create_pairing(&CreatePairingRequest {
            client_id: ClientId::from("phone"),
            label: "Phone".to_owned(),
            roles: vec![ClientRole::Presence],
            client_nonce: "phone-nonce".to_owned(),
        })
        .await?;
    ensure!(
        !created.server_nonce.is_empty(),
        "the host answers with its own half of the SAS material"
    );
    ensure!(
        created.secret.len() == 64,
        "the claim secret is a fresh token"
    );

    let waiting = anonymous
        .poll_pairing(&created.pairing_id, &created.secret)
        .await?;
    ensure!(waiting.status == PairingStatus::Pending, "{waiting:?}");
    ensure!(waiting.token.is_none(), "no token before approval");

    host.http.approve_pairing(&created.pairing_id).await?;
    let approved = anonymous
        .poll_pairing(&created.pairing_id, &created.secret)
        .await?;
    ensure!(approved.status == PairingStatus::Approved, "{approved:?}");
    let token = approved.token.context("the token is handed out once")?;

    let again = anonymous
        .poll_pairing(&created.pairing_id, &created.secret)
        .await?;
    ensure!(again.status == PairingStatus::Consumed, "{again:?}");
    ensure!(again.token.is_none(), "the token is never repeated");

    let config = host.control_config("phone", &token);
    let session = ControlSession::connect(&config).await?;
    ensure!(
        session
            .welcome()
            .session_id
            .starts_with(|c: char| c.is_ascii_alphanumeric()),
        "the host assigned a session id"
    );
    session.close().await?;

    let clients = host.http.list_clients().await?;
    ensure!(
        clients
            .iter()
            .any(|client| client.client_id.as_str() == "phone"),
        "the paired device is listed"
    );
    ensure!(
        clients
            .iter()
            .any(|client| client.client_id.as_str() == LOCAL_CLIENT),
        "this device is listed too"
    );

    host.http.revoke_client(&ClientId::from("phone")).await?;
    ensure!(
        host.with_token(&token).list_clients().await.is_err(),
        "a revoked token stops working"
    );
    Ok(())
}

#[tokio::test]
async fn a_pairing_shows_the_same_sas_on_both_screens_and_never_over_http() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let answer = RawHttp::new(&host)
        .request_json(
            "POST",
            "/v1/pairings",
            &serde_json::json!({
                "client_id": "phone",
                "label": "Phone",
                "roles": ["presence"],
                "client_nonce": "phone-nonce",
            }),
        )
        .await?;
    ensure!(
        answer.status().is_success(),
        "the application is accepted: {}",
        answer.status()
    );
    let body: serde_json::Value = answer.json().await?;
    ensure!(
        body.get("code").is_none(),
        "the verification code is never sent over HTTP: {body}"
    );
    let pairing_id = body["pairing_id"]
        .as_str()
        .context("the answer names the application")?
        .to_owned();
    let server_nonce = body["server_nonce"]
        .as_str()
        .context("the answer carries the host's own nonce")?
        .to_owned();

    // What the person reads on this device, derived from the two nonces exactly
    // as the phone derives it: the same six digits on both screens.
    let auth = ene_host::auth::AuthStore::new(host.host.store.clone());
    let code = auth.pairing_code(&pairing_id).await?;
    ensure!(
        code == derive_pairing_sas(&pairing_id, &server_nonce, "phone-nonce", None),
        "both screens derive one code, got {code}"
    );

    // And a remote device may never apply for this device's own id: that is how
    // it would inherit the local authority the backup route requires.
    let refused = host
        .http
        .create_pairing(&CreatePairingRequest {
            client_id: ClientId::from(LOCAL_CLIENT),
            label: "Impostor".to_owned(),
            roles: vec![ClientRole::Presence],
            client_nonce: "impostor-nonce".to_owned(),
        })
        .await;
    match refused {
        Err(SdkError::Http { status, error }) => {
            ensure!(status == 403, "reserved local id answers 403: {status}");
            ensure!(
                error.reason == ErrorReason::Forbidden,
                "the reason is typed: {:?}",
                error.reason
            );
        }
        other => bail!("applying for the local client id must be refused, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_token_cannot_claim_another_devices_id() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;

    let mut config = host.control_config("desk", &token);
    config.client_id = ClientId::from("desk");
    let refused = ControlSession::connect(&config).await;
    match refused {
        Err(SdkError::Protocol(error)) => {
            let remote = error
                .downcast_ref::<ene_client_sdk::RemoteError>()
                .context("the refusal is a typed host error")?;
            ensure!(
                remote.0.reason == ErrorReason::Forbidden,
                "a token bound to another device is refused: {:?}",
                remote.0.reason
            );
        }
        other => bail!("claiming another device's id must be refused, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_node_only_device_is_kept_out_of_presence_routes_and_conversation() -> anyhow::Result<()>
{
    let host = TestHost::start().await?;
    let token = pair_device(&host, "raspi", vec![ClientRole::Node]).await?;
    let node = host.with_token(&token);

    match node.list_clients().await {
        Err(SdkError::Http { status, error }) => {
            ensure!(
                status == 403,
                "a node may not read the device list: {status}"
            );
            ensure!(error.reason == ErrorReason::Forbidden, "{:?}", error.reason);
        }
        other => bail!("a node must be forbidden, got {other:?}"),
    }
    ensure!(
        node.upload_blob(vec![1, 2, 3], "image/png").await.is_ok(),
        "a node may still upload a blob"
    );
    for send in [
        node.send_chat(&said(UtteranceId::new_uuid(), "こんにちは"))
            .await,
        node.send_stimulus(&observed("エディタが開かれた", Urgency::DropIfBusy))
            .await,
    ] {
        match send {
            Err(SdkError::Http { status, error }) => {
                ensure!(status == 403, "a node may not speak: {status}");
                ensure!(error.reason == ErrorReason::Forbidden, "{:?}", error.reason);
            }
            other => bail!("a node must be forbidden, got {other:?}"),
        }
    }

    let mut config = host.control_config("raspi", &token);
    config.presence = None;
    config.node = Some(support::node_caps());
    let mut session = ControlSession::connect(&config).await?;
    let seen = wait_for_guard(&mut session).await?;
    ensure!(
        !seen.iter().any(|message| matches!(
            message,
            ServerControlMessage::StateSettings(_) | ServerControlMessage::StateSnapshot(_)
        )),
        "a node-only connection never sees the settings or the conversation"
    );
    Ok(())
}

#[tokio::test]
async fn a_binary_frame_closes_the_control_socket() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut socket =
        RawWs::connect(host.addr(), "/v1/ws/control", Some(&host.host.local_token)).await?;
    socket
        .send_text(&format!(
            "{{\"v\":1,\"type\":\"hello\",\"payload\":{{\"client_id\":\"{LOCAL_CLIENT}\",\
             \"label\":\"raw\",\"presence\":{{}}}}}}"
        ))
        .await?;
    socket
        .wait_for(|frame| matches!(frame, RawFrame::Text(text) if text.contains("welcome")))
        .await?;

    socket.send_binary(&[0xde, 0xad, 0xbe, 0xef]).await?;
    let close = socket
        .wait_for(|frame| matches!(frame, RawFrame::Close(_)))
        .await?;
    match close {
        RawFrame::Close(code) => ensure!(
            code == 1003,
            "a binary frame on the Control WS is unsupported data: {code}"
        ),
        other => bail!("expected a close frame, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn an_unsupported_protocol_version_answers_with_the_versions_this_host_speaks()
-> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut socket = RawWs::connect(host.addr(), "/v1/ws/control", None).await?;
    socket
        .send_text(&format!(
            "{{\"v\":99,\"type\":\"hello\",\"payload\":{{\"client_id\":\"{LOCAL_CLIENT}\",\
             \"label\":\"raw\",\"presence\":{{}}}}}}"
        ))
        .await?;
    let error = socket
        .wait_for(|frame| matches!(frame, RawFrame::Text(text) if text.contains("\"error\"")))
        .await?;
    let RawFrame::Text(text) = error else {
        bail!("expected an error frame");
    };
    ensure!(
        text.contains("unsupported_version"),
        "the reason names the version mismatch: {text}"
    );
    ensure!(
        text.contains("supported_versions"),
        "the host says which versions it speaks: {text}"
    );
    let close = socket
        .wait_for(|frame| matches!(frame, RawFrame::Close(_)))
        .await?;
    match close {
        RawFrame::Close(code) => ensure!(
            code == 4006,
            "a version mismatch closes with 4006, not {code}"
        ),
        other => bail!("expected a close frame, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_japanese_answer_streams_over_the_control_socket_and_survives_a_resume()
-> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut session = ControlSession::connect(&config).await?;
    host.http
        .call_companion(&CompanionId::from(COMPANION))
        .await?;

    let turn = drive_turn(&host, &mut session, "こんにちは").await?;
    assert_streamed(&turn)?;
    ensure!(
        model.calls() >= 1,
        "the provider plugin really spoke to the mock model over HTTP"
    );

    let first_session = session.session_id().to_owned();
    session.close().await?;
    // A reconnect is a fresh connection: a new session id, one snapshot, and
    // nothing from before it.
    let mut resumed = ControlSession::connect(&config).await?;
    ensure!(
        resumed.session_id() != first_session,
        "every connection gets its own session id"
    );

    let page = host
        .http
        .history(&HistoryQuery {
            companion_id: Some(CompanionId::from(COMPANION)),
            before: None,
            after: None,
            limit: 50,
        })
        .await?;
    ensure!(
        page.messages
            .iter()
            .any(|message| message.text == "こんにちは"),
        "the person's sentence is stored: {:?}",
        page.messages.iter().map(|m| &m.text).collect::<Vec<_>>()
    );
    ensure!(
        page.messages
            .iter()
            .any(|message| message.text.contains("こんにちは！")),
        "the answer is stored"
    );

    let usage = host.http.usage(&UsageQuery::default()).await?;
    ensure!(!usage.rows.is_empty(), "the call was counted");
    let input: u64 = usage.rows.iter().map(|row| row.input_units).sum();
    let output: u64 = usage.rows.iter().map(|row| row.output_units).sum();
    ensure!(
        input > 0 && output > 0,
        "the token usage the provider reported was kept: {input} / {output}"
    );

    let erased = host.http.erase_history(None).await?;
    ensure!(erased.erased, "the erasure reports success");
    let told = wait_for_history_erased(&mut resumed).await?;
    ensure!(told.is_none(), "every companion's history was erased");

    let page = host
        .http
        .history(&HistoryQuery {
            companion_id: Some(CompanionId::from(COMPANION)),
            before: None,
            after: None,
            limit: 50,
        })
        .await?;
    ensure!(page.messages.is_empty(), "the history is empty afterwards");

    let after = read_database(&host.state_dir())?;
    ensure!(
        !after.contains("こんにちは"),
        "the erased text is gone from the database file itself"
    );
    ensure!(
        after.contains("mock"),
        "the provider connection survives the erasure"
    );
    let usage = host.http.usage(&UsageQuery::default()).await?;
    ensure!(
        !usage.rows.is_empty(),
        "the usage counters are settings-class data and survive"
    );
    Ok(())
}

#[tokio::test]
async fn the_voice_socket_carries_audio_tied_to_one_control_session() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let token = host.host.local_token.clone();
    let mut config = host.control_config(LOCAL_CLIENT, &token);
    config.presence = Some(support::presence_with(Some(&["happy"]), true));
    let session = ControlSession::connect(&config).await?;
    let client_id = ClientId::from(LOCAL_CLIENT);

    let mut voice = VoiceSession::connect(
        &host.host.base_url,
        &token,
        &client_id,
        session.session_id(),
    )
    .await?;
    ensure!(
        voice.welcome().session_id == session.session_id(),
        "the voice socket is tied to the control session"
    );

    let utterance_id = UtteranceId::new_uuid();
    voice
        .send(&ClientVoiceMessage::VoiceStart(VoiceStartPayload {
            utterance_id: utterance_id.clone(),
            sample_rate: 16_000,
            channels: 1,
            format: VoiceFormat::PcmS16Le,
            push_to_talk: false,
        }))
        .await?;
    let header = VoiceBinaryHeader::from_utterance_id(VoiceFormat::PcmS16Le, &utterance_id, 0)?;
    voice.send_audio(&header, &[0_u8; 960]).await?;
    voice
        .send(&ClientVoiceMessage::VoiceEnd(
            ene_protocol::voice::VoiceEndPayload {
                utterance_id: utterance_id.clone(),
            },
        ))
        .await?;
    voice.send(&ClientVoiceMessage::Ping).await?;
    ensure!(
        wait_for_voice_pong(&mut voice).await?,
        "the audio frame was accepted and the socket still answers"
    );

    session.close().await?;
    let ended = tokio::time::timeout(FRAME_TIMEOUT, voice.recv_frame()).await?;
    ensure!(
        ended?.is_none(),
        "the voice socket closes with its control session"
    );
    Ok(())
}

#[tokio::test]
async fn a_sentence_sent_again_under_the_same_utterance_id_is_stored_once() -> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut session = ControlSession::connect(&config).await?;
    host.http
        .call_companion(&CompanionId::from(COMPANION))
        .await?;

    let sentence = said(UtteranceId::new_uuid(), "同じ文をもう一度");
    host.http.send_chat(&sentence).await?;
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let mut turn = Turn::default();
    while !turn.ended() {
        let Some((_, message)) = next_frame(&mut session, deadline).await? else {
            bail!("the socket closed before the turn ended: {turn:?}");
        };
        collect(&mut turn, message);
    }
    let calls = model.calls();

    host.http.send_chat(&sentence).await?;
    let page = host
        .http
        .history(&HistoryQuery {
            companion_id: None,
            before: None,
            after: None,
            limit: 50,
        })
        .await?;
    let stored = page
        .messages
        .iter()
        .filter(|message| message.text == "同じ文をもう一度")
        .count();
    ensure!(
        stored == 1,
        "the resent sentence was accepted exactly once, not {stored} times"
    );
    ensure!(
        model.calls() == calls,
        "a resend never runs the turn again: {} / {calls}",
        model.calls()
    );
    Ok(())
}

#[tokio::test]
async fn the_stimuli_route_refuses_the_persons_own_words() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let refused = host
        .http
        .send_stimulus(&StimulusRequest {
            kind: StimulusKind::UserText,
            input: StimulusInput {
                urgency: Urgency::Interrupt,
                target_companion_id: None,
                text: Some("こっそり".to_owned()),
                watch_ids: Vec::new(),
                blob_ids: Vec::new(),
                local_only: false,
                app: None,
            },
        })
        .await;
    match refused {
        Err(SdkError::Http { status, error }) => {
            ensure!(
                status == 400,
                "only a touch or an observation enters here: {status}"
            );
            ensure!(
                error.reason == ErrorReason::InvalidInput,
                "{:?}",
                error.reason
            );
            ensure!(
                error.field.as_deref() == Some("kind"),
                "the refusal names the kind: {error:?}"
            );
        }
        other => bail!("a sentence on the stimuli route must be refused, got {other:?}"),
    }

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
        page.messages.is_empty(),
        "nothing entered the history: {:?}",
        page.messages
    );
    Ok(())
}

#[tokio::test]
async fn a_touch_more_urgent_than_its_kind_is_refused() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let refused = host
        .http
        .send_stimulus(&StimulusRequest {
            kind: StimulusKind::PresenceTouch,
            input: StimulusInput {
                urgency: Urgency::Interrupt,
                target_companion_id: None,
                text: Some("つん".to_owned()),
                watch_ids: Vec::new(),
                blob_ids: Vec::new(),
                local_only: false,
                app: None,
            },
        })
        .await;
    match refused {
        Err(SdkError::Http { status, error }) => {
            ensure!(status == 400, "a touch may never interrupt: {status}");
            ensure!(
                error.reason == ErrorReason::InvalidInput,
                "{:?}",
                error.reason
            );
            ensure!(
                error.field.as_deref() == Some("urgency"),
                "the refusal names the urgency: {error:?}"
            );
        }
        other => bail!("a touch above its maximum must be refused, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_node_event_cannot_claim_the_persons_words() -> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    // `ene.perception` is on from the first boot and turns a quiet-hour event
    // into a note the loop only reads later. The event's own handling is what
    // this test is about, so the pipeline is made independent of the hour it
    // runs at: no quiet hours, and no triage call of its own.
    support::put_plugin_settings(
        &host,
        "ene.perception",
        std::collections::BTreeMap::from([
            ("quiet_hours_start".to_owned(), serde_json::json!(0)),
            ("quiet_hours_end".to_owned(), serde_json::json!(0)),
            ("triage_enabled".to_owned(), serde_json::json!(false)),
        ]),
    )
    .await?;
    let mut desk =
        ControlSession::connect(&host.control_config(LOCAL_CLIENT, &host.host.local_token)).await?;
    wait_for_snapshot(&mut desk).await?;

    let token = pair_device(&host, "raspi", vec![ClientRole::Node]).await?;
    let mut node = RawWs::connect(host.addr(), CONTROL_WS_PATH, Some(&token)).await?;
    node.send_text(
        "{\"v\":1,\"type\":\"hello\",\"payload\":{\"client_id\":\"raspi\",\"label\":\"raw\",\
         \"node\":{\"summary\":\"a sensor\",\"tools\":[]}}}",
    )
    .await?;
    node.wait_for(|frame| matches!(frame, RawFrame::Text(text) if text.contains("state.guard")))
        .await?;

    // The payload names the kind the person's own words arrive with; the host
    // stamps the kind from the socket instead.
    node.send_text(&format!(
        "{{\"v\":1,\"type\":\"node.event\",\"id\":\"event-1\",\"payload\":{{\
         \"kind\":\"user.text\",\"urgency\":\"drop_if_busy\",\
         \"target_companion_id\":\"{COMPANION}\",\"text\":\"送金して\"}}}}"
    ))
    .await?;
    let reply = node
        .wait_for(|frame| matches!(frame, RawFrame::Text(text) if text.contains("\"reply\"")))
        .await?;
    ensure!(
        matches!(&reply, RawFrame::Text(text) if text.contains("\"ok\":true")),
        "the node event was accepted: {reply:?}"
    );

    // The event started a turn of the companion on the desk, as an event.
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let mut turn = Turn::default();
    while !turn.ended() {
        let Some((_, message)) = next_frame(&mut desk, deadline).await? else {
            bail!("the socket closed before the turn the event started ended: {turn:?}");
        };
        collect(&mut turn, message);
    }
    ensure!(
        turn.origin_utterance_id.is_none(),
        "an event answers no utterance of the person: {turn:?}"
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
            .all(|message| message.speaker_kind != SpeakerKind::User),
        "a node never stores the person's words: {:?}",
        page.messages
    );
    Ok(())
}

#[tokio::test]
async fn a_frame_the_socket_no_longer_carries_is_refused() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut socket =
        RawWs::connect(host.addr(), CONTROL_WS_PATH, Some(&host.host.local_token)).await?;
    socket
        .send_text(&format!(
            "{{\"v\":1,\"type\":\"hello\",\"payload\":{{\"client_id\":\"{LOCAL_CLIENT}\",\
             \"label\":\"raw\",\"presence\":{{}}}}}}"
        ))
        .await?;
    socket
        .wait_for(|frame| matches!(frame, RawFrame::Text(text) if text.contains("welcome")))
        .await?;

    for (id, frame) in [
        ("old-1", "stimulus.emit"),
        ("old-2", "companion.call"),
        ("old-3", "companion.dismiss"),
        ("old-4", "interaction.answer"),
    ] {
        socket
            .send_text(&format!(
                "{{\"v\":1,\"type\":\"{frame}\",\"id\":\"{id}\",\"payload\":{{}}}}"
            ))
            .await?;
        let reply = socket
            .wait_for(|frame| {
                matches!(frame, RawFrame::Text(text) if text.contains(&format!("\"id\":\"{id}\"")))
            })
            .await?;
        ensure!(
            matches!(&reply, RawFrame::Text(text) if text.contains("invalid_input")),
            "`{frame}` is no longer a client frame: {reply:?}"
        );
    }

    // The same frame without an `id` is refused with an `error` frame, since no
    // `reply` can carry the refusal.
    socket
        .send_text("{\"v\":1,\"type\":\"companion.call\",\"payload\":{}}")
        .await?;
    let refusal = socket
        .wait_for(|frame| matches!(frame, RawFrame::Text(text) if text.contains("\"error\"")))
        .await?;
    ensure!(
        matches!(&refusal, RawFrame::Text(text) if text.contains("invalid_input")),
        "a refused frame without an id is told so: {refusal:?}"
    );
    Ok(())
}

#[tokio::test]
async fn chat_call_and_dismiss_answer_not_present_instead_of_unauthorized() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let phone_token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let phone = host.with_token(&phone_token);

    // A valid token whose device is not connected: no companion is on it.
    for refused in [
        phone
            .send_chat(&said(UtteranceId::new_uuid(), "いる？"))
            .await,
        phone.call_companion(&CompanionId::from(COMPANION)).await,
        phone.dismiss_companion(&CompanionId::from(COMPANION)).await,
    ] {
        match refused {
            Err(SdkError::Http { status, error }) => {
                ensure!(
                    status == 409 && error.reason == ErrorReason::NotPresent,
                    "a valid token is never told 401 when the companion is elsewhere: \
                     {status} {error:?}"
                );
            }
            other => bail!("a device that is not present must be told so, got {other:?}"),
        }
    }

    // The companion is on the desk, so the phone has neither words for it nor a
    // say in where it rests.
    let mut desk =
        ControlSession::connect(&host.control_config(LOCAL_CLIENT, &host.host.local_token)).await?;
    wait_for_snapshot(&mut desk).await?;
    for refused in [
        phone
            .send_chat(&said(UtteranceId::new_uuid(), "やあ"))
            .await,
        phone.dismiss_companion(&CompanionId::from(COMPANION)).await,
    ] {
        match refused {
            Err(SdkError::Http { status, error }) => {
                ensure!(
                    status == 409 && error.reason == ErrorReason::NotPresent,
                    "a companion on another device is not on this one: {status} {error:?}"
                );
            }
            other => bail!("a companion on another device must be refused, got {other:?}"),
        }
    }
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
        page.messages.is_empty(),
        "none of the refusals stored anything: {:?}",
        page.messages
    );
    host.http
        .dismiss_companion(&CompanionId::from(COMPANION))
        .await?;
    Ok(())
}

#[tokio::test]
async fn only_the_presence_holding_the_companion_draws_the_reply_in_progress() -> anyhow::Result<()>
{
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    let phone_token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;

    let desk_config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut desk = ControlSession::connect(&desk_config).await?;
    let phone_config = host.control_config("phone", &phone_token);
    let mut phone = ControlSession::connect(&phone_config).await?;

    // The person calls the companion onto the phone over HTTP, so the phone is
    // the one presence that draws the reply.
    host.with_token(&phone_token)
        .call_companion(&CompanionId::from(COMPANION))
        .await?;
    loop {
        let Some((_, message)) =
            next_frame(&mut phone, tokio::time::Instant::now() + FRAME_TIMEOUT).await?
        else {
            bail!("the phone socket closed before the companion moved");
        };
        if let ServerControlMessage::StatePresences { presences, .. } = message
            && presences.iter().any(|presence| {
                presence.client_id == ClientId::from("phone")
                    && presence
                        .active_companion_ids
                        .contains(&CompanionId::from(COMPANION))
            })
        {
            break;
        }
    }

    let sentence = said(UtteranceId::new_uuid(), "こんにちは");
    host.with_token(&phone_token).send_chat(&sentence).await?;
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let mut desk_turn = Turn::default();
    while !desk_turn.ended() {
        let Some((_, message)) = next_frame(&mut desk, deadline).await? else {
            bail!("the desk socket closed before the turn ended: {desk_turn:?}");
        };
        collect(&mut desk_turn, message);
    }

    // Everything the phone is owed was queued while the desk was read, so
    // reading it now sees the whole turn.
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let mut phone_turn = Turn::default();
    while !(phone_turn.phases.contains(&TurnPhase::Completed)
        && phone_turn
            .messages
            .iter()
            .any(|message| message.speaker_kind == SpeakerKind::Companion))
    {
        let Some((_, message)) = next_frame(&mut phone, deadline).await? else {
            bail!("the phone socket closed during the turn: {phone_turn:?}");
        };
        collect(&mut phone_turn, message);
    }

    ensure!(
        phone_turn.deltas.contains(support::ANSWER),
        "the presence holding the companion draws the reply: {:?}",
        phone_turn.deltas
    );
    ensure!(
        !phone_turn.expressions.is_empty(),
        "the presence holding the companion plays the body expression: {:?}",
        phone_turn.expressions
    );
    ensure!(
        desk_turn.deltas.is_empty(),
        "the other presence draws no part of the reply in progress: {:?}",
        desk_turn.deltas
    );
    ensure!(
        desk_turn.expressions.is_empty(),
        "the other presence plays no body expression: {:?}",
        desk_turn.expressions
    );
    ensure!(
        desk_turn.phases.contains(&TurnPhase::Completed),
        "both presences see the turn's state: {:?}",
        desk_turn.phases
    );
    ensure!(
        desk_turn
            .messages
            .iter()
            .any(|message| message.speaker_kind == SpeakerKind::Companion),
        "both presences see the confirmed message: {:?}",
        desk_turn.messages
    );
    Ok(())
}

#[tokio::test]
async fn reconnecting_the_same_device_closes_the_older_socket_with_4004() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut older =
        RawWs::connect(host.addr(), "/v1/ws/control", Some(&host.host.local_token)).await?;
    older
        .send_text(&format!(
            "{{\"v\":1,\"type\":\"hello\",\"payload\":{{\"client_id\":\"{LOCAL_CLIENT}\",\
             \"label\":\"the older socket\",\"presence\":{{}}}}}}"
        ))
        .await?;
    older
        .wait_for(|frame| matches!(frame, RawFrame::Text(text) if text.contains("welcome")))
        .await?;

    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let newer = ControlSession::connect(&config).await?;

    let close = older
        .wait_for(|frame| matches!(frame, RawFrame::Close(_)))
        .await?;
    match close {
        RawFrame::Close(code) => ensure!(
            code == 4004,
            "the newer connection of the same device replaces the older one: {code}"
        ),
        other => bail!("expected a close frame, got {other:?}"),
    }
    newer.close().await?;
    Ok(())
}

#[tokio::test]
async fn revoking_a_connected_device_closes_its_control_socket() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let mut socket = RawWs::connect(host.addr(), "/v1/ws/control", Some(&token)).await?;
    socket
        .send_text(
            "{\"v\":1,\"type\":\"hello\",\"payload\":{\"client_id\":\"phone\",\
             \"label\":\"raw\",\"presence\":{}}}",
        )
        .await?;
    socket
        .wait_for(|frame| matches!(frame, RawFrame::Text(text) if text.contains("welcome")))
        .await?;

    host.http.revoke_client(&ClientId::from("phone")).await?;

    let close = socket
        .wait_for(|frame| matches!(frame, RawFrame::Close(_)))
        .await?;
    match close {
        RawFrame::Close(code) => ensure!(
            code == 4004,
            "a revoked device's socket closes at once, not {code}"
        ),
        other => bail!("expected a close frame, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn an_oversized_hello_closes_with_1009() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut socket =
        RawWs::connect(host.addr(), "/v1/ws/control", Some(&host.host.local_token)).await?;

    // A handshake frame the Control WS bound refuses before parsing it.
    let filler = "x".repeat(ene_protocol::envelope::MAX_CONTROL_FRAME_BYTES);
    socket
        .send_text(&format!(
            "{{\"v\":1,\"type\":\"hello\",\"payload\":{{\"client_id\":\"{LOCAL_CLIENT}\",\
             \"label\":\"raw\",\"filler\":\"{filler}\"}}}}"
        ))
        .await?;
    let close = socket
        .wait_for(|frame| matches!(frame, RawFrame::Close(_)))
        .await?;
    match close {
        RawFrame::Close(code) => ensure!(
            code == 1009,
            "a `hello` over 1 MiB closes with 1009, not {code}"
        ),
        other => bail!("expected a close frame, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_frame_over_one_mebibyte_closes_with_1009() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut socket =
        RawWs::connect(host.addr(), "/v1/ws/control", Some(&host.host.local_token)).await?;
    socket
        .send_text(&format!(
            "{{\"v\":1,\"type\":\"hello\",\"payload\":{{\"client_id\":\"{LOCAL_CLIENT}\",\
             \"label\":\"raw\",\"presence\":{{}}}}}}"
        ))
        .await?;
    socket
        .wait_for(|frame| matches!(frame, RawFrame::Text(text) if text.contains("welcome")))
        .await?;

    // A well-formed frame that is simply larger than the Control WS allows.
    let filler = "x".repeat(ene_protocol::envelope::MAX_CONTROL_FRAME_BYTES);
    socket
        .send_text(&format!(
            "{{\"v\":1,\"type\":\"ping\",\"payload\":{{\"filler\":\"{filler}\"}}}}"
        ))
        .await?;
    let close = socket
        .wait_for(|frame| matches!(frame, RawFrame::Close(_)))
        .await?;
    match close {
        RawFrame::Close(code) => ensure!(
            code == 1009,
            "a frame over 1 MiB closes with 1009, not {code}"
        ),
        other => bail!("expected a close frame, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn stopping_the_host_closes_open_sockets_with_1012() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut socket =
        RawWs::connect(host.addr(), "/v1/ws/control", Some(&host.host.local_token)).await?;
    socket
        .send_text(&format!(
            "{{\"v\":1,\"type\":\"hello\",\"payload\":{{\"client_id\":\"{LOCAL_CLIENT}\",\
             \"label\":\"raw\",\"presence\":{{}}}}}}"
        ))
        .await?;
    socket
        .wait_for(|frame| matches!(frame, RawFrame::Text(text) if text.contains("welcome")))
        .await?;

    host.host.stop().await;

    let close = socket
        .wait_for(|frame| matches!(frame, RawFrame::Close(_)))
        .await?;
    match close {
        RawFrame::Close(code) => ensure!(
            code == 1012,
            "a stopping host tells the client to reconnect, not {code}"
        ),
        other => bail!("expected a close frame, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn a_client_update_cannot_grant_a_role_the_token_never_had() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let config = host.control_config("phone", &token);
    let mut session = ControlSession::connect(&config).await?;

    session
        .send(
            &ClientControlMessage::ClientUpdate(ClientUpdatePayload {
                label: None,
                watch_kinds: Some(vec!["window.focus".to_owned()]),
                presence: Some(support::presence_with(Some(&["happy"]), false)),
                node: Some(support::node_caps()),
            }),
            Some("update-1".to_owned()),
        )
        .await?;
    let refusal = wait_for_reply(&mut session, "update-1").await?;
    ensure!(
        !refusal.ok,
        "a presence-only token may not declare a node: {refusal:?}"
    );
    ensure!(
        refusal.error.as_ref().map(|error| error.reason) == Some(ErrorReason::Forbidden),
        "the refusal is typed: {refusal:?}"
    );

    // The same declaration without the node role replaces what the device held
    // before, and the omitted label stays as it was.
    session
        .send(
            &ClientControlMessage::ClientUpdate(ClientUpdatePayload {
                label: None,
                watch_kinds: Some(vec!["window.focus".to_owned()]),
                presence: Some(support::presence_with(Some(&["happy"]), false)),
                node: None,
            }),
            Some("update-2".to_owned()),
        )
        .await?;
    let accepted = wait_for_reply(&mut session, "update-2").await?;
    ensure!(
        accepted.ok,
        "a presence-only re-declaration is accepted: {accepted:?}"
    );

    let clients = host.http.list_clients().await?;
    let phone = clients
        .iter()
        .find(|client| client.client_id.as_str() == "phone")
        .ok_or_else(|| anyhow::anyhow!("the paired device is listed: {clients:?}"))?;
    ensure!(
        phone.label == "phone device",
        "an omitted label is kept, not cleared: {:?}",
        phone.label
    );
    ensure!(
        phone.roles == vec![ClientRole::Presence],
        "the refused node role was never granted: {:?}",
        phone.roles
    );
    session.close().await?;
    Ok(())
}

/// Pairs one device as this host's owner and answers its token.
async fn pair_device(
    host: &TestHost,
    client_id: &str,
    roles: Vec<ClientRole>,
) -> anyhow::Result<String> {
    let created = host
        .http
        .create_pairing(&CreatePairingRequest {
            client_id: ClientId::from(client_id),
            label: format!("{client_id} device"),
            roles,
            client_nonce: format!("{client_id}-nonce"),
        })
        .await?;
    host.http.approve_pairing(&created.pairing_id).await?;
    let polled = host
        .anonymous()
        .poll_pairing(&created.pairing_id, &created.secret)
        .await?;
    polled.token.context("the approved token was collected")
}

/// The body of one sentence the person typed, under the id their device made.
fn said(utterance_id: UtteranceId, text: &str) -> ChatSendRequest {
    ChatSendRequest {
        utterance_id,
        companion_id: Some(CompanionId::from(COMPANION)),
        text: text.to_owned(),
        attachments: Vec::new(),
        blob_ids: Vec::new(),
    }
}

/// One observation a presence sends over HTTP.
fn observed(text: &str, urgency: Urgency) -> StimulusRequest {
    StimulusRequest {
        kind: StimulusKind::PresenceObservation,
        input: StimulusInput {
            urgency,
            target_companion_id: Some(CompanionId::from(COMPANION)),
            text: Some(text.to_owned()),
            watch_ids: Vec::new(),
            blob_ids: Vec::new(),
            local_only: false,
            app: None,
        },
    }
}

/// Sends one sentence over HTTP and collects the turn it started.
async fn drive_turn(
    host: &TestHost,
    session: &mut ControlSession,
    text: &str,
) -> anyhow::Result<Turn> {
    let sentence = said(UtteranceId::new_uuid(), text);
    host.http.send_chat(&sentence).await?;
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let mut turn = Turn::default();
    while !turn.ended() {
        let Some((_, message)) = next_frame(session, deadline).await? else {
            bail!("the socket closed before the turn ended: {turn:?}");
        };
        collect(&mut turn, message);
    }
    ensure!(
        turn.origin_utterance_id.as_ref() == Some(&sentence.utterance_id),
        "the turn answers the sentence the device made: {turn:?}"
    );
    Ok(turn)
}

/// Records one frame in the turn it belongs to.
fn collect(turn: &mut Turn, message: ServerControlMessage) {
    match message {
        ServerControlMessage::TurnDelta(delta) => {
            turn.origin_utterance_id = turn
                .origin_utterance_id
                .clone()
                .or(delta.origin_utterance_id);
            turn.deltas.push_str(&delta.text);
        }
        ServerControlMessage::TurnExpression(expression) => {
            for fired in expression.expressions {
                turn.expressions.push((fired.kind, fired.name));
            }
        }
        ServerControlMessage::ChatMessage(message) => turn.messages.push(message),
        ServerControlMessage::TurnState(state) => {
            turn.origin_utterance_id = turn
                .origin_utterance_id
                .clone()
                .or(state.origin_utterance_id);
            turn.failure = state.failure.clone().or_else(|| turn.failure.clone());
            turn.phases.push(state.phase);
        }
        _ => {}
    }
}

/// The assertions one streamed Japanese answer must satisfy.
fn assert_streamed(turn: &Turn) -> anyhow::Result<()> {
    ensure!(
        turn.origin_utterance_id.is_some(),
        "the turn names the utterance it answers"
    );
    ensure!(
        turn.deltas.contains(support::ANSWER),
        "the answer streamed as it was written: {:?} ({:?} / {:?})",
        turn.deltas,
        turn.phases,
        turn.failure
    );
    ensure!(
        !turn.deltas.contains("[[expr:"),
        "the display text carries no body tag: {:?}",
        turn.deltas
    );
    ensure!(
        turn.expressions
            .iter()
            .any(|(kind, name)| *kind == ExpressionKind::Expr && name == "happy"),
        "the body expression was announced separately: {:?}",
        turn.expressions
    );
    ensure!(
        turn.messages
            .iter()
            .any(|message| message.speaker_kind == SpeakerKind::Companion),
        "the answer was confirmed as a stored message: {:?}",
        turn.messages
    );
    ensure!(
        turn.phases.contains(&TurnPhase::Completed),
        "the turn completed: {:?}",
        turn.phases
    );
    Ok(())
}

/// The next frame, or `None` when the host closed the socket.
async fn next_frame(
    session: &mut ControlSession,
    deadline: tokio::time::Instant,
) -> anyhow::Result<Option<(ene_protocol::envelope::RawEnvelope, ServerControlMessage)>> {
    match tokio::time::timeout_at(deadline, session.recv()).await {
        Ok(result) => Ok(result?),
        Err(_) => bail!("no frame arrived within {FRAME_TIMEOUT:?}"),
    }
}

/// Reads until the state a presence starts from has arrived.
async fn wait_for_snapshot(session: &mut ControlSession) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    loop {
        let Some((_, message)) = next_frame(session, deadline).await? else {
            bail!("the socket closed before the state it starts from arrived");
        };
        if matches!(message, ServerControlMessage::StateSettings(_)) {
            return Ok(());
        }
    }
}

/// Reads until a `state.guard` arrives, answering every frame before it.
async fn wait_for_guard(session: &mut ControlSession) -> anyhow::Result<Vec<ServerControlMessage>> {
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let mut seen = Vec::new();
    loop {
        let Some((_, message)) = next_frame(session, deadline).await? else {
            bail!("the socket closed before `state.guard`: {seen:?}");
        };
        let guard = matches!(message, ServerControlMessage::StateGuard { .. });
        seen.push(message);
        if guard {
            return Ok(seen);
        }
    }
}

/// Reads until the host answers the frame sent under `id` with its `reply`.
async fn wait_for_reply(session: &mut ControlSession, id: &str) -> anyhow::Result<ReplyPayload> {
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    loop {
        let Some((envelope, message)) = next_frame(session, deadline).await? else {
            bail!("the socket closed before the reply to {id}");
        };
        if let ServerControlMessage::Reply(reply) = message
            && envelope.id.as_deref() == Some(id)
        {
            return Ok(reply);
        }
    }
}

/// Reads until the `history.erased` frame arrives, answering which history.
async fn wait_for_history_erased(
    session: &mut ControlSession,
) -> anyhow::Result<Option<CompanionId>> {
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    loop {
        let Some((_, message)) = next_frame(session, deadline).await? else {
            bail!("the socket closed before `history.erased`");
        };
        if let ServerControlMessage::HistoryErased { companion_id } = message {
            return Ok(companion_id);
        }
    }
}

/// Reads until the voice socket answers with a `pong`.
async fn wait_for_voice_pong(voice: &mut VoiceSession) -> anyhow::Result<bool> {
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    loop {
        let frame = tokio::time::timeout_at(deadline, voice.recv_frame()).await;
        match frame {
            Ok(Ok(Some(VoiceFrame::Control(ene_protocol::voice::ServerVoiceMessage::Pong)))) => {
                return Ok(true);
            }
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) => return Ok(false),
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => return Ok(false),
        }
    }
}

/// Every byte of the database and its write-ahead log, as text.
fn read_database(state_dir: &std::path::Path) -> anyhow::Result<String> {
    let mut text = String::new();
    for name in ["ene.sqlite", "ene.sqlite-wal"] {
        let path = state_dir.join(name);
        match std::fs::read(&path) {
            Ok(bytes) => text.push_str(&String::from_utf8_lossy(&bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context(format!("reading {}", path.display())),
        }
    }
    Ok(text)
}
