//! End-to-end behaviour of a real `ene-host`: a bound server, the real
//! `ene-client-sdk`, and a real OpenAI-compatible mock provider the standard
//! plugin calls over HTTP.
//!
//! Nothing internal is stubbed. Each test starts its own host on a fresh state
//! folder with the repository's bundled character, talks to it over its own
//! socket, and reads back what the store and the kernel actually did.

mod support;

use anyhow::{Context as _, bail, ensure};
use ene_client_sdk::control::ControlSession;
use ene_client_sdk::http::SdkError;
use ene_client_sdk::voice::{VoiceFrame, VoiceSession};
use ene_domain::expression::ExpressionKind;
use ene_domain::id::{ClientId, CompanionId, UtteranceId};
use ene_domain::safety::StimulusKind;
use ene_domain::types::{ClientRole, ErrorReason, SpeakerKind, Urgency};
use ene_protocol::control::{
    ChatMessagePayload, ClientControlMessage, ClientUpdatePayload, CompanionTarget, ReplyPayload,
    ServerControlMessage, StimulusContent, StimulusEmitPayload, TurnPhase, WelcomeMode,
};
use ene_protocol::http::{CreatePairingRequest, HistoryQuery, PairingStatus, UsageQuery};
use ene_protocol::voice::{ClientVoiceMessage, VoiceBinaryHeader, VoiceFormat, VoiceStartPayload};
use support::{COMPANION, FRAME_TIMEOUT, LOCAL_CLIENT, MockModel, RawFrame, RawWs, TestHost};

/// One turn as the Control WS showed it.
#[derive(Debug, Default)]
struct Turn {
    /// The utterance the host accepted the sentence as.
    utterance_id: Option<UtteranceId>,
    /// The correlation id the acceptance carried.
    accepted_id: Option<String>,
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
        })
        .await?;
    ensure!(
        created.code.len() == 6,
        "the person compares a 6-digit code"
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
        session.welcome().mode == WelcomeMode::Snapshot,
        "a first connection takes a snapshot"
    );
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

    session
        .send(
            &ClientControlMessage::StimulusEmit(user_text("こんにちは")),
            Some("node-1".to_owned()),
        )
        .await?;
    let refusal = wait_for_reply(&mut session, "node-1").await?;
    ensure!(
        !refusal.ok,
        "a node may not speak for the person: {refusal:?}"
    );
    ensure!(
        refusal.error.as_ref().map(|error| error.reason) == Some(ErrorReason::Forbidden),
        "the refusal is typed: {refusal:?}"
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
    call_companion(&mut session).await?;

    let turn = drive_turn(&mut session, "client_msg_1", "こんにちは").await?;
    assert_streamed(&turn)?;
    ensure!(
        model.calls() >= 1,
        "the provider plugin really spoke to the mock model over HTTP"
    );

    let session_id = session.session_id().to_owned();
    let last_seq = session.last_seq().context("the host numbered its frames")?;
    session.close().await?;
    let mut resumed = ControlSession::resume(&config, &session_id, last_seq).await?;
    ensure!(
        resumed.welcome().mode == WelcomeMode::Resumed,
        "a reconnect inside the ring resumes instead of snapshotting"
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
async fn a_resent_frame_under_the_same_id_is_answered_from_the_same_reply() -> anyhow::Result<()> {
    let model = MockModel::start().await?;
    let host = TestHost::start().await?.with_language_model(&model).await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut session = ControlSession::connect(&config).await?;
    call_companion(&mut session).await?;

    let sentence = user_text("同じ文をもう一度");
    session
        .send(
            &ClientControlMessage::StimulusEmit(sentence.clone()),
            Some("resend-1".to_owned()),
        )
        .await?;
    let first = wait_for_reply(&mut session, "resend-1").await?;
    ensure!(first.ok, "the sentence was accepted: {first:?}");
    let utterance: UtteranceId = serde_json::from_value(
        first
            .result
            .as_ref()
            .and_then(|result| result.get("utterance_id"))
            .cloned()
            .context("the reply carries the utterance id")?,
    )?;

    session
        .send(
            &ClientControlMessage::StimulusEmit(sentence),
            Some("resend-1".to_owned()),
        )
        .await?;
    let second = wait_for_reply(&mut session, "resend-1").await?;
    ensure!(second.ok, "the resend is accepted too: {second:?}");
    ensure!(
        second.result == first.result,
        "a resend is answered with the very same reply: {:?} / {:?}",
        first.result,
        second.result
    );
    ensure!(
        second
            .result
            .as_ref()
            .and_then(|result| result.get("utterance_id"))
            .and_then(|id| serde_json::from_value::<UtteranceId>(id.clone()).ok())
            == Some(utterance.clone()),
        "the resend names the same utterance: {second:?}"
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
    let stored = page
        .messages
        .iter()
        .filter(|message| message.text == "同じ文をもう一度")
        .count();
    ensure!(
        stored == 1,
        "the resent sentence was accepted exactly once, not {stored} times"
    );
    Ok(())
}

#[tokio::test]
async fn a_user_text_without_an_id_is_refused() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let config = host.control_config(LOCAL_CLIENT, &host.host.local_token);
    let mut session = ControlSession::connect(&config).await?;

    session
        .send(
            &ClientControlMessage::StimulusEmit(user_text("id のない文")),
            None,
        )
        .await?;
    let refusal = wait_for_error(&mut session).await?;
    ensure!(
        refusal.reason == ErrorReason::InvalidInput,
        "`user.text` needs its id, so a resend can be accepted once: {:?}",
        refusal.reason
    );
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

    // The person calls the companion onto the phone, so the phone is the one
    // presence that draws the reply.
    phone
        .send(
            &ClientControlMessage::CompanionCall(CompanionTarget {
                companion_id: CompanionId::from(COMPANION),
            }),
            Some("call-1".to_owned()),
        )
        .await?;
    let called = wait_for_reply(&mut phone, "call-1").await?;
    ensure!(called.ok, "the companion was called: {called:?}");

    desk.send(
        &ClientControlMessage::StimulusEmit(user_text("こんにちは")),
        Some("fanout-1".to_owned()),
    )
    .await?;
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let mut desk_turn = Turn::default();
    while !desk_turn.ended() {
        let Some((envelope, message)) = next_frame(&mut desk, deadline).await? else {
            bail!("the desk socket closed before the turn ended: {desk_turn:?}");
        };
        collect(&mut desk_turn, envelope.id, message);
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
        let Some((envelope, message)) = next_frame(&mut phone, deadline).await? else {
            bail!("the phone socket closed during the turn: {phone_turn:?}");
        };
        collect(&mut phone_turn, envelope.id, message);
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
    ensure!(
        newer.welcome().mode == WelcomeMode::Snapshot,
        "the newer connection carries on with its own state"
    );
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
        })
        .await?;
    host.http.approve_pairing(&created.pairing_id).await?;
    let polled = host
        .anonymous()
        .poll_pairing(&created.pairing_id, &created.secret)
        .await?;
    polled.token.context("the approved token was collected")
}

/// The `stimulus.emit` payload of one typed sentence for the bundled companion.
fn user_text(text: &str) -> StimulusEmitPayload {
    StimulusEmitPayload {
        kind: StimulusKind::UserText,
        urgency: Urgency::Interrupt,
        target_companion_id: Some(CompanionId::from(COMPANION)),
        content: StimulusContent {
            text: Some(text.to_owned()),
            attachments: Vec::new(),
        },
        watch_ids: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
    }
}

/// Calls the bundled companion onto this device, as the person would.
async fn call_companion(session: &mut ControlSession) -> anyhow::Result<()> {
    session
        .send(
            &ClientControlMessage::CompanionCall(CompanionTarget {
                companion_id: CompanionId::from(COMPANION),
            }),
            None,
        )
        .await?;
    Ok(())
}

/// Sends one sentence and collects the turn it started.
async fn drive_turn(
    session: &mut ControlSession,
    client_message_id: &str,
    text: &str,
) -> anyhow::Result<Turn> {
    session
        .send(
            &ClientControlMessage::StimulusEmit(user_text(text)),
            Some(client_message_id.to_owned()),
        )
        .await?;
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    let mut turn = Turn::default();
    while !turn.ended() {
        let Some((envelope, message)) = next_frame(session, deadline).await? else {
            bail!("the socket closed before the turn ended: {turn:?}");
        };
        collect(&mut turn, envelope.id, message);
    }
    Ok(turn)
}

/// Records one frame in the turn it belongs to.
fn collect(turn: &mut Turn, id: Option<String>, message: ServerControlMessage) {
    match message {
        ServerControlMessage::Reply(reply) => {
            // The `reply` to `stimulus.emit` carries the utterance the sentence
            // was stored as (`docs/api.md` 3-4).
            let accepted = reply
                .result
                .as_ref()
                .and_then(|result| result.get("utterance_id"))
                .and_then(|id| serde_json::from_value::<UtteranceId>(id.clone()).ok());
            if let Some(utterance_id) = accepted {
                turn.utterance_id = Some(utterance_id);
                turn.accepted_id = id;
            }
        }
        ServerControlMessage::TurnDelta(delta) => turn.deltas.push_str(&delta.text),
        ServerControlMessage::TurnExpression(expression) => {
            for fired in expression.expressions {
                turn.expressions.push((fired.kind, fired.name));
            }
        }
        ServerControlMessage::ChatMessage(message) => turn.messages.push(message),
        ServerControlMessage::TurnState(state) => {
            turn.failure = state.failure.clone().or_else(|| turn.failure.clone());
            turn.phases.push(state.phase);
        }
        _ => {}
    }
}

/// The assertions one streamed Japanese answer must satisfy.
fn assert_streamed(turn: &Turn) -> anyhow::Result<()> {
    ensure!(
        turn.accepted_id.as_deref() == Some("client_msg_1"),
        "the `reply` echoes the sentence's own id: {:?}",
        turn.accepted_id
    );
    ensure!(
        turn.utterance_id.is_some(),
        "the acceptance carries the utterance id"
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

/// Reads until the host answers with an `error` frame.
async fn wait_for_error(
    session: &mut ControlSession,
) -> anyhow::Result<ene_protocol::control::ErrorPayload> {
    let deadline = tokio::time::Instant::now() + FRAME_TIMEOUT;
    loop {
        let Some((_, message)) = next_frame(session, deadline).await? else {
            bail!("the socket closed without an error frame");
        };
        if let ServerControlMessage::Error(error) = message {
            return Ok(error);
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
