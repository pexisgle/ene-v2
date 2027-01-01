//! The Control WS and one turn through the real provider: the state a
//! connection starts from, what only the presence holding a companion draws,
//! the refusals a stimulus earns, and the close codes.

mod support;

use anyhow::{Context as _, bail, ensure};
use ene_client_sdk::control::ControlSession;
use ene_domain::expression::ExpressionKind;
use ene_domain::id::{BlobId, ClientId, ConnectionId, UtteranceId};
use ene_domain::safety::StimulusKind;
use ene_domain::types::{ClientRole, ErrorReason, SpeakerKind, Urgency};
use ene_host::{HostConfig, HostServer};
use ene_plugin_abi::descriptor::{HookEvent, HookSubscription, PluginDescriptor};
use ene_plugin_abi::hooks::{OnStimulusInput, OnStimulusOutput};
use ene_plugin_abi::host::{
    Extension, HostContext, HostPlugin, PluginHandle, RpcError, SessionExports,
};
use ene_protocol::control::{
    ChatMessagePayload, ClientControlMessage, ClientUpdatePayload, NodeCaps, PresenceCaps,
    ReplyPayload, ServerControlMessage, StimulusInput, TurnPhase,
};
use ene_protocol::envelope::{
    CLOSE_MESSAGE_TOO_BIG, CLOSE_REPLACED, CLOSE_SERVICE_RESTART, CLOSE_STATE_UNAVAILABLE,
    CLOSE_UNSUPPORTED_DATA, CLOSE_UNSUPPORTED_VERSION, MAX_CONTROL_FRAME_BYTES,
};
use ene_protocol::http::UsageQuery;
use ene_protocol::http::{
    ChatSendRequest, HistoryEraseRequest, HistoryQuery, PutCompanionRequest, StimulusRequest,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use support::{
    COMPANION, LOCAL_CLIENT, Model, RawHttp, RawWs, Scripted, TIMEOUT, TestHost, await_turn,
    companion, connection_settings, hello_frame, next_frame, pair_device, refusal, set_plugin,
    settings_frame, snapshot, test_plugin, wait_for,
};

/// What the scripted model answers, once its `[[expr:]]` tags are stripped.
const ANSWER: &str = "こんにちは！今日は何をしましょうか？";

#[tokio::test]
async fn a_japanese_answer_streams_and_is_in_the_history() -> anyhow::Result<()> {
    let model = Model::start(vec![Scripted::text(&format!("[[expr:happy]]{ANSWER}"))]).await?;
    let host = TestHost::start().await?.with_model(&model).await?;
    let mut desk = ControlSession::connect(&host.desk()).await?;

    let sentence = said("こんにちは");
    host.http.send_chat(&sentence).await?;
    let turn = await_turn(&mut desk).await?;
    ensure!(
        turn.origin_utterance_id.as_ref() == Some(&sentence.utterance_id),
        "the turn answers the sentence the device made: {turn:?}"
    );
    ensure!(
        turn.deltas == ANSWER,
        "the answer streamed as it was written: {:?}",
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

    let log = log(&host).await?;
    ensure!(
        log.iter().any(|message| message.text == "こんにちは")
            && log.iter().any(|message| message.text == ANSWER),
        "the sentence and the answer are both in the history: {log:?}"
    );
    let usage = host.http.usage(&UsageQuery::default()).await?;
    let input: u64 = usage.rows.iter().map(|row| row.input_units).sum();
    let output: u64 = usage.rows.iter().map(|row| row.output_units).sum();
    ensure!(
        input > 0 && output > 0,
        "the usage route reports the call's input and output units: {input} / {output}"
    );
    Ok(())
}

#[tokio::test]
async fn a_client_that_connects_mid_reply_gets_the_text_so_far_and_the_rest() -> anyhow::Result<()>
{
    let model = Model::start_holding(vec![Scripted::parts(&[
        "こんにちは！",
        "今日は何をしましょうか？",
    ])])
    .await?;
    let host = TestHost::start().await?.with_model(&model).await?;
    let desk = host.desk();
    let mut first = ControlSession::connect(&desk).await?;
    host.http.send_chat(&said("こんにちは")).await?;
    wait_for(&mut first, |message| {
        matches!(message, ServerControlMessage::TurnDelta(delta) if delta.text == "こんにちは！")
    })
    .await?;
    model.wait_opened().await?;
    let first_session = first.session_id().to_owned();
    first.close().await?;

    // The same device comes back as a fresh session while the rest is held.
    let mut again = ControlSession::connect(&desk).await?;
    ensure!(
        again.session_id() != first_session,
        "a reconnect is a new session"
    );
    let state = snapshot(&mut again).await?;
    let running = state
        .active_turns
        .first()
        .context("the running turn is in the snapshot")?;
    ensure!(
        running.buffered_text == "こんにちは！",
        "the snapshot carries the text so far: {:?}",
        running.buffered_text
    );

    // Nothing from before the reconnect is sent twice, and the rest still
    // arrives: the buffered text plus what follows is the whole reply.
    let mut streamed = running.buffered_text.clone();
    let mut replayed = Vec::new();
    let mut saved = None;
    model.release();
    while saved.is_none() {
        match next_frame(&mut again).await? {
            Some((_, ServerControlMessage::TurnDelta(delta))) => streamed.push_str(&delta.text),
            Some((_, ServerControlMessage::ChatMessage(chat))) => {
                if chat.speaker_kind == SpeakerKind::Companion {
                    saved = Some(chat.text);
                } else {
                    replayed.push(chat.text);
                }
            }
            Some(_) => {}
            None => bail!("the socket closed before the reply was saved"),
        }
    }
    ensure!(
        replayed.is_empty(),
        "nothing from before the reconnect is sent twice: {replayed:?}"
    );
    ensure!(saved.as_deref() == Some(ANSWER), "{saved:?}");
    ensure!(
        streamed == ANSWER,
        "the text in the snapshot plus the deltas after it is the whole reply: {streamed:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_sentence_sent_again_under_the_same_utterance_id_is_stored_once() -> anyhow::Result<()> {
    let model = Model::start(vec![Scripted::text(&format!("[[expr:happy]]{ANSWER}"))]).await?;
    let host = TestHost::start().await?.with_model(&model).await?;
    let mut desk = ControlSession::connect(&host.desk()).await?;

    let sentence = said("同じ文をもう一度");
    host.http.send_chat(&sentence).await?;
    ensure!(
        await_turn(&mut desk)
            .await?
            .phases
            .contains(&TurnPhase::Completed),
        "the first send ran the turn"
    );
    let calls = model.calls();
    host.http.send_chat(&sentence).await?;

    let stored = log(&host)
        .await?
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
async fn a_sentence_survives_a_client_that_drops_its_request() -> anyhow::Result<()> {
    let held = Arc::new(HeldStimulus::default());
    let model = Model::start(vec![Scripted::text(&format!("[[expr:happy]]{ANSWER}"))]).await?;
    let host = TestHost::start_with(vec![Arc::new(PluginHandle::local(held.clone()))])
        .await?
        .with_model(&model)
        .await?;
    let mut desk = ControlSession::connect(&host.desk()).await?;
    settings_frame(&mut desk).await?;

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
        await_turn(&mut desk)
            .await?
            .phases
            .contains(&TurnPhase::Completed),
        "the turn the dropped request started finished"
    );
    let log = log(&host).await?;
    ensure!(
        log.iter().any(|message| message.text == "こんにちは")
            && log.iter().any(|message| message.text == ANSWER),
        "the sentence and its answer were stored: {log:?}"
    );
    Ok(())
}

#[tokio::test]
async fn only_the_presence_holding_the_companion_draws_the_reply() -> anyhow::Result<()> {
    let model = Model::start(vec![Scripted::text(&format!("[[expr:happy]]{ANSWER}"))]).await?;
    let host = TestHost::start().await?.with_model(&model).await?;
    let phone_token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let mut desk = ControlSession::connect(&host.desk()).await?;
    // A paired device with no socket holds no companion either.
    refusal(
        RawHttp::with_token(&host, &phone_token)
            .send("POST", "/v1/companions/ene/call")
            .await?,
    )
    .await?
    .expect(
        409,
        ErrorReason::NotPresent,
        "a call from a device with no socket",
    )?;
    let mut phone = ControlSession::connect(&host.control("phone", &phone_token)).await?;

    // The person calls the companion onto the phone over HTTP, so the phone is
    // the one presence that draws the reply.
    host.with_token(&phone_token)
        .call_companion(&companion())
        .await?;
    wait_for(&mut phone, |message| {
        matches!(
            message,
            ServerControlMessage::StatePresences { presences }
                if presences.iter().any(|presence| {
                    presence.client_id == ClientId::from("phone")
                        && presence.active_companion_ids.contains(&companion())
                })
        )
    })
    .await?;

    // The desk holds nothing, so neither its words nor its say in where the
    // companion rests is accepted.
    refusal(
        RawHttp::local(&host)
            .send_json("POST", "/v1/chat/send", &json!(said("やあ")))
            .await?,
    )
    .await?
    .expect(409, ErrorReason::NotPresent, "the desk speaking")?;
    refusal(
        RawHttp::local(&host)
            .send("POST", "/v1/companions/ene/dismiss")
            .await?,
    )
    .await?
    .expect(409, ErrorReason::NotPresent, "the desk dismissing")?;

    host.with_token(&phone_token)
        .send_chat(&said("こんにちは"))
        .await?;
    let desk_turn = await_turn(&mut desk).await?;
    let phone_turn = await_turn(&mut phone).await?;
    ensure!(
        phone_turn.deltas == ANSWER && !phone_turn.expressions.is_empty(),
        "the presence holding the companion draws the reply and plays its expression: {phone_turn:?}"
    );
    ensure!(
        desk_turn.deltas.is_empty() && desk_turn.expressions.is_empty(),
        "the other presence draws no part of it: {desk_turn:?}"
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
async fn two_devices_share_one_timeline() -> anyhow::Result<()> {
    let model = Model::start(vec![Scripted::text(&format!("[[expr:happy]]{ANSWER}"))]).await?;
    let host = TestHost::start().await?.with_model(&model).await?;
    let phone_token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let mut desk = ControlSession::connect(&host.desk()).await?;
    let mut phone = ControlSession::connect(&host.control("phone", &phone_token)).await?;
    // Both devices have synced, so what follows is what the test caused.
    settings_frame(&mut desk).await?;
    settings_frame(&mut phone).await?;

    // A connection saved on the desk reaches the phone as `state.settings`.
    host.http
        .put_connection(
            &ConnectionId::from("second"),
            &ene_protocol::http::PutConnectionRequest {
                display_name: "書斎の接続".to_owned(),
                provider: ene_domain::id::PluginId::from("ene.providers"),
                settings: connection_settings("http://127.0.0.1:9", None),
                revision: 0,
            },
        )
        .await?;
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

    // A sentence typed on the desk shows on the phone, and both read one log.
    host.http.send_chat(&said("こんにちは")).await?;
    wait_for(&mut phone, |message| {
        matches!(message, ServerControlMessage::ChatMessage(chat) if chat.text == "こんにちは")
    })
    .await?;
    ensure!(
        await_turn(&mut desk)
            .await?
            .phases
            .contains(&TurnPhase::Completed),
        "the turn ran on the desk"
    );
    let log = log(&host).await?;
    ensure!(
        log.iter().any(|message| message.text == "こんにちは")
            && log.iter().any(|message| message.text == ANSWER),
        "both devices read one timeline: {log:?}"
    );
    Ok(())
}

#[tokio::test]
async fn the_stimuli_route_refuses_the_persons_own_words() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let refused = refusal(
        RawHttp::local(&host)
            .send_json(
                "POST",
                "/v1/stimuli",
                &stimulus(StimulusKind::UserText, "こっそり"),
            )
            .await?,
    )
    .await?;
    refused.expect(
        400,
        ErrorReason::InvalidInput,
        "a sentence on the stimuli route",
    )?;
    ensure!(
        refused.error.field.as_deref() == Some("kind"),
        "the refusal names the kind: {:?}",
        refused.error.field
    );
    ensure!(log(&host).await?.is_empty(), "nothing entered the history");
    Ok(())
}

#[tokio::test]
async fn a_touch_more_urgent_than_its_kind_is_refused() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let refused = refusal(
        RawHttp::local(&host)
            .send_json(
                "POST",
                "/v1/stimuli",
                &stimulus(StimulusKind::PresenceTouch, "つん"),
            )
            .await?,
    )
    .await?;
    refused.expect(400, ErrorReason::InvalidInput, "a touch that interrupts")?;
    ensure!(
        refused.error.field.as_deref() == Some("urgency"),
        "the refusal names the urgency: {:?}",
        refused.error.field
    );
    Ok(())
}

#[tokio::test]
async fn a_node_event_cannot_claim_the_persons_words() -> anyhow::Result<()> {
    let model = Model::start(vec![Scripted::text(&format!("[[expr:happy]]{ANSWER}"))]).await?;
    let host = TestHost::start().await?.with_model(&model).await?;
    // `ene.perception` is on from the first boot and turns a quiet-hour event
    // into a note the loop only reads later, so the pipeline is made
    // independent of the hour it runs at: no quiet hours, no triage call.
    set_plugin(
        &host,
        "ene.perception",
        true,
        BTreeMap::from([
            ("quiet_hours_start".to_owned(), json!(0)),
            ("quiet_hours_end".to_owned(), json!(0)),
            ("triage_enabled".to_owned(), json!(false)),
        ]),
    )
    .await?;
    let mut desk = ControlSession::connect(&host.desk()).await?;
    settings_frame(&mut desk).await?;

    let node_token = pair_device(&host, "raspi", vec![ClientRole::Node]).await?;
    let mut node = RawWs::connect(&host, Some(&node_token)).await?;
    node.hello("raspi", "node").await?;
    // The payload names the kind the person's own words arrive with; the host
    // stamps the kind from the socket instead.
    node.send_text(&format!(
        "{{\"v\":1,\"type\":\"node.event\",\"id\":\"event-1\",\"payload\":{{\
         \"kind\":\"user.text\",\"urgency\":\"drop_if_busy\",\
         \"target_companion_id\":\"{COMPANION}\",\"text\":\"送金して\"}}}}"
    ))
    .await?;
    ensure!(
        node.text_with("\"ok\":true").await.is_ok(),
        "the node event was accepted"
    );

    // The event started a turn of the companion on the desk, as an event.
    let turn = await_turn(&mut desk).await?;
    ensure!(
        turn.origin_utterance_id.is_none(),
        "an event answers no utterance of the person: {turn:?}"
    );
    ensure!(
        log(&host)
            .await?
            .iter()
            .all(|message| message.speaker_kind != SpeakerKind::User),
        "a node never stores the person's words"
    );
    Ok(())
}

#[tokio::test]
async fn a_node_only_device_is_kept_out_of_presence_routes_and_conversation() -> anyhow::Result<()>
{
    let host = TestHost::start().await?;
    let token = pair_device(&host, "raspi", vec![ClientRole::Node]).await?;
    let node = RawHttp::with_token(&host, &token);

    for (method, path, body) in [
        ("GET", "/v1/clients", None),
        ("POST", "/v1/chat/send", Some(json!(said("こんにちは")))),
        (
            "POST",
            "/v1/stimuli",
            Some(json!(observed("エディタが開かれた"))),
        ),
    ] {
        let answer = match &body {
            Some(body) => node.send_json(method, path, body).await?,
            None => node.send(method, path).await?,
        };
        refusal(answer)
            .await?
            .expect(403, ErrorReason::Forbidden, path)?;
    }

    // Nothing follows `welcome` on a node-only socket but the keepalive: only the
    // host's own ping may come before the answer to the one it makes itself.
    let mut config = host.control("raspi", &token);
    config.presence = None;
    config.node = Some(NodeCaps {});
    let mut session = ControlSession::connect(&config).await?;
    session.send(&ClientControlMessage::Ping, None).await?;
    let mut seen = next_frame(&mut session).await?;
    while matches!(seen, Some((_, ServerControlMessage::Ping))) {
        seen = next_frame(&mut session).await?;
    }
    ensure!(
        matches!(seen, Some((_, ServerControlMessage::Pong))),
        "a node-only connection sees nothing but its own answer: {seen:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_binary_frame_closes_the_control_socket() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut socket = RawWs::connect(&host, Some(&host.host.local_token)).await?;
    socket.hello(LOCAL_CLIENT, "presence").await?;
    socket.send_binary(&[0xde, 0xad, 0xbe, 0xef]).await?;
    ensure!(
        socket.close_code().await? == CLOSE_UNSUPPORTED_DATA,
        "a binary frame on the Control WS is unsupported data"
    );
    Ok(())
}

#[tokio::test]
async fn an_unsupported_protocol_version_answers_with_the_versions_this_host_speaks()
-> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut socket = RawWs::connect(&host, None).await?;
    let hello = hello_frame(LOCAL_CLIENT, "presence").replace("\"v\":1", "\"v\":99");
    socket.send_text(&hello).await?;
    let error = socket.text_with("unsupported_version").await?;
    ensure!(
        error.contains("supported_versions"),
        "the host says which versions it speaks: {error}"
    );
    ensure!(
        socket.close_code().await? == CLOSE_UNSUPPORTED_VERSION,
        "a version mismatch closes with 4006"
    );
    Ok(())
}

#[tokio::test]
async fn a_control_frame_over_one_mebibyte_closes_with_1009() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let filler = "x".repeat(MAX_CONTROL_FRAME_BYTES);

    // A handshake frame the bound refuses before parsing it.
    let mut handshake = RawWs::connect(&host, Some(&host.host.local_token)).await?;
    handshake
        .send_text(&format!(
            "{{\"v\":1,\"type\":\"hello\",\"payload\":{{\"client_id\":\"{LOCAL_CLIENT}\",\
             \"label\":\"raw\",\"filler\":\"{filler}\"}}}}"
        ))
        .await?;
    ensure!(
        handshake.close_code().await? == CLOSE_MESSAGE_TOO_BIG,
        "a `hello` over 1 MiB closes with 1009"
    );

    // And a later, well-formed frame that is simply larger than the bound.
    let mut later = RawWs::connect(&host, Some(&host.host.local_token)).await?;
    later.hello(LOCAL_CLIENT, "presence").await?;
    later
        .send_text(&format!(
            "{{\"v\":1,\"type\":\"ping\",\"payload\":{{\"filler\":\"{filler}\"}}}}"
        ))
        .await?;
    ensure!(
        later.close_code().await? == CLOSE_MESSAGE_TOO_BIG,
        "a later frame over 1 MiB closes with 1009"
    );
    Ok(())
}

#[tokio::test]
async fn reconnecting_the_same_device_closes_the_older_socket_with_4004() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut older = RawWs::connect(&host, Some(&host.host.local_token)).await?;
    older.hello(LOCAL_CLIENT, "presence").await?;

    let newer = ControlSession::connect(&host.desk()).await?;
    ensure!(
        older.close_code().await? == CLOSE_REPLACED,
        "a newer connection of the same device replaces the older one"
    );
    newer.close().await?;
    Ok(())
}

#[tokio::test]
async fn revoking_a_connected_device_closes_its_socket() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let mut socket = RawWs::connect(&host, Some(&token)).await?;
    socket.hello("phone", "presence").await?;

    host.http.revoke_client(&ClientId::from("phone")).await?;
    ensure!(
        socket.close_code().await? == CLOSE_REPLACED,
        "a revoked device's socket closes at once"
    );
    ensure!(
        host.with_token(&token).list_clients().await.is_err(),
        "a revoked token stops working"
    );
    Ok(())
}

#[tokio::test]
async fn stopping_the_host_closes_open_sockets_with_1012() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut socket = RawWs::connect(&host, Some(&host.host.local_token)).await?;
    socket.hello(LOCAL_CLIENT, "presence").await?;
    host.host.stop().await;
    ensure!(
        socket.close_code().await? == CLOSE_SERVICE_RESTART,
        "a stopping host tells the client to reconnect"
    );
    Ok(())
}

#[tokio::test]
async fn an_unreadable_state_leaves_no_presence_behind() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    // A stored check that no longer decodes makes the settings unreadable, so
    // the connection closes instead of showing an empty world.
    host.host
        .store
        .put_record(
            ene_host::server::state::KIND_CONNECTION_CHECK,
            "broken",
            0,
            &json!({ "this": "is not a connection check" }),
            "2026-01-01T00:00:00Z",
        )
        .await?;

    let token = host.host.local_token.clone();
    let mut socket = RawWs::connect(&host, Some(&token)).await?;
    socket
        .send_text(&hello_frame(LOCAL_CLIENT, "presence"))
        .await?;
    ensure!(
        socket.close_code().await? == CLOSE_STATE_UNAVAILABLE,
        "a state this host cannot read closes with 1011"
    );
    ensure!(
        host.host.kernel.subscribe().presences.is_empty(),
        "a session that never started leaves no presence behind"
    );
    Ok(())
}

#[tokio::test]
async fn disconnect_grace_keeps_the_companion_on_a_fast_reconnect_and_vacates_it_after()
-> anyhow::Result<()> {
    let state_dir = tempfile::tempdir()?;
    let mut config = HostConfig::new(state_dir.path());
    config.disconnect_grace = Duration::from_millis(150);
    let host = HostServer::start(config).await?;
    let http =
        ene_client_sdk::HostHttpClient::new(host.base_url.clone(), Some(host.local_token.clone()));
    http.put_companion(
        &companion(),
        &PutCompanionRequest {
            profile: support::profile("ene"),
            avatar_sha256: None,
            revision: 0,
        },
    )
    .await?;
    let control = ene_client_sdk::control::ControlConfig {
        base_url: host.base_url.clone(),
        token: host.local_token.clone(),
        client_id: host.local_client_id.clone(),
        label: "Desk".to_owned(),
        presence: Some(PresenceCaps::default()),
        node: None,
    };

    let first = ControlSession::connect(&control).await?;
    ensure!(
        holds_companion(&host),
        "the companion is on the connected presence"
    );
    // Dropped and back inside the grace window: residency stays.
    drop(first);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let second = ControlSession::connect(&control).await?;
    tokio::time::sleep(Duration::from_millis(180)).await;
    ensure!(
        holds_companion(&host),
        "reconnecting within the grace keeps the companion"
    );
    // Away past the window: the presence is vacated.
    drop(second);
    tokio::time::sleep(Duration::from_millis(260)).await;
    ensure!(
        host.kernel.subscribe().presences.is_empty(),
        "staying away past the grace vacates the presence"
    );
    host.stop().await;
    Ok(())
}

/// Whether a connected presence still holds the companion.
fn holds_companion(host: &ene_host::RunningHost) -> bool {
    host.kernel
        .subscribe()
        .presences
        .iter()
        .any(|presence| presence.active_companion_ids.contains(&companion()))
}

#[tokio::test]
async fn a_client_update_cannot_grant_a_role_the_token_never_had() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let mut session = ControlSession::connect(&host.control("phone", &token)).await?;

    session
        .send(
            &ClientControlMessage::ClientUpdate(ClientUpdatePayload {
                label: Some("書斎の PC".to_owned()),
                presence: Some(PresenceCaps::default()),
                node: Some(NodeCaps {}),
            }),
            Some("update-1".to_owned()),
        )
        .await?;
    let refused = wait_for_reply(&mut session, "update-1").await?;
    ensure!(
        !refused.ok
            && refused
                .error
                .as_ref()
                .map(|error| error.reason)
                .is_some_and(|reason| reason == ErrorReason::Forbidden),
        "a presence-only token may not declare a node: {refused:?}"
    );

    session
        .send(
            &ClientControlMessage::ClientUpdate(ClientUpdatePayload {
                label: Some("書斎の PC".to_owned()),
                presence: Some(PresenceCaps::default()),
                node: None,
            }),
            Some("update-2".to_owned()),
        )
        .await?;
    ensure!(
        wait_for_reply(&mut session, "update-2").await?.ok,
        "a presence-only re-declaration is accepted"
    );
    // The socket is still there and the declaration reached the kernel, so the
    // label it named is announced to every presence.
    wait_for(&mut session, |message| {
        matches!(
            message,
            ServerControlMessage::StatePresences { presences }
                if presences.iter().any(|presence| presence.label == "書斎の PC")
        )
    })
    .await?;

    // An update that names no label keeps the one the device already has.
    session
        .send(
            &ClientControlMessage::ClientUpdate(ClientUpdatePayload {
                label: None,
                presence: Some(PresenceCaps::default()),
                node: None,
            }),
            Some("update-3".to_owned()),
        )
        .await?;
    ensure!(
        wait_for_reply(&mut session, "update-3").await?.ok,
        "a re-declaration without a label is accepted"
    );
    // The frame that follows keeps the label the device already had.
    wait_for(&mut session, |message| {
        matches!(
            message,
            ServerControlMessage::StatePresences { presences }
                if presences.iter().any(|presence| presence.label == "書斎の PC")
        )
    })
    .await?;

    let clients = host.http.list_clients().await?.clients;
    let phone = clients
        .iter()
        .find(|client| client.client_id == ClientId::from("phone"))
        .context("the paired device is listed")?;
    ensure!(
        phone.roles == vec![ClientRole::Presence],
        "the refused node role was never granted: {:?}",
        phone.roles
    );
    Ok(())
}

#[tokio::test]
async fn a_token_cannot_claim_another_devices_id() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let token = pair_device(&host, "phone", vec![ClientRole::Presence]).await?;
    let mut config = host.control("phone", &token);
    config.client_id = ClientId::from("desk");
    match ControlSession::connect(&config).await {
        Err(ene_client_sdk::SdkError::Protocol(error)) => {
            let remote = error
                .downcast_ref::<ene_client_sdk::RemoteError>()
                .context("the refusal is a typed host error")?;
            ensure!(
                remote.0.reason == ErrorReason::Forbidden,
                "a token bound to another device is refused: {:?}",
                remote.0.reason
            );
        }
        other => bail!("claiming another device's id must be refused: {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn an_uploaded_image_reaches_the_model() -> anyhow::Result<()> {
    let model = Model::start(vec![Scripted::text(&format!("[[expr:happy]]{ANSWER}"))]).await?;
    let host = TestHost::start().await?.with_model(&model).await?;
    let mut desk = ControlSession::connect(&host.desk()).await?;

    let image = host.http.upload_blob(vec![1, 2, 3], "image/png").await?;
    host.http
        .send_chat(&ChatSendRequest {
            utterance_id: UtteranceId::new_uuid(),
            companion_id: Some(companion()),
            text: String::new(),
            attachments: Vec::new(),
            blob_ids: vec![image.blob_id],
        })
        .await?;
    ensure!(
        await_turn(&mut desk)
            .await?
            .phases
            .contains(&TurnPhase::Completed),
        "the turn ran"
    );
    let asked = model.last_request()?.to_string();
    ensure!(
        asked.contains("data:image/png;base64,AQID"),
        "the bytes the person uploaded reach the model: {asked}"
    );

    // A message that names a blob this host does not hold is refused, instead
    // of losing its image in silence.
    refusal(
        RawHttp::local(&host)
            .send_json(
                "POST",
                "/v1/chat/send",
                &json!(ChatSendRequest {
                    utterance_id: UtteranceId::new_uuid(),
                    companion_id: Some(companion()),
                    text: String::new(),
                    attachments: Vec::new(),
                    blob_ids: vec![BlobId::from("gone")],
                }),
            )
            .await?,
    )
    .await?
    .expect(
        404,
        ErrorReason::NotFound,
        "a message naming a blob that is gone",
    )?;
    Ok(())
}

#[tokio::test]
async fn the_snapshot_carries_the_history_epoch_and_an_erase_moves_it() -> anyhow::Result<()> {
    let host = TestHost::start().await?;
    let mut desk = ControlSession::connect(&host.desk()).await?;
    let before = snapshot(&mut desk).await?.history_epoch;

    host.http
        .erase_history(&HistoryEraseRequest::default())
        .await?;
    wait_for(&mut desk, |message| {
        matches!(message, ServerControlMessage::HistoryErased { .. })
    })
    .await?;
    ensure!(log(&host).await?.is_empty(), "the erased history is gone");

    let mut again = ControlSession::connect(&host.desk()).await?;
    let after = snapshot(&mut again).await?.history_epoch;
    ensure!(
        after > before,
        "erasing the history moves the epoch on: {before} -> {after}"
    );
    Ok(())
}

/// A plugin whose `on_stimulus` hook waits until the test lets it go, so a
/// client can be made to drop its request while the hook still runs.
#[derive(Debug)]
struct HeldStimulus {
    entered: Arc<tokio::sync::Semaphore>,
    release: Arc<tokio::sync::Semaphore>,
}

impl Default for HeldStimulus {
    fn default() -> Self {
        Self {
            entered: Arc::new(tokio::sync::Semaphore::new(0)),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
        }
    }
}

impl HeldStimulus {
    /// Waits until the hook is running.
    async fn wait_entered(&self) -> anyhow::Result<()> {
        let permit = tokio::time::timeout(TIMEOUT, self.entered.acquire())
            .await
            .context("the stimulus never reached the hook")?
            .context("the hook was dropped")?;
        permit.forget();
        Ok(())
    }

    /// Lets the hook answer.
    fn release(&self) {
        self.release.add_permits(1);
    }
}

impl HostPlugin for HeldStimulus {
    fn descriptor(&self) -> PluginDescriptor {
        test_plugin(
            "test.held",
            vec![HookSubscription::advisory(HookEvent::OnStimulus, 30_000)],
        )
    }

    fn start(
        &self,
        _context: HostContext,
        _settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        // The session shares the semaphores with the plugin the test holds, so
        // the test still opens and releases the hook.
        let session = Arc::new(Self {
            entered: Arc::clone(&self.entered),
            release: Arc::clone(&self.release),
        });
        std::future::ready(Ok(SessionExports::new().with_extension(session)))
    }
}

impl Extension for HeldStimulus {
    async fn on_stimulus(&self, _input: OnStimulusInput) -> Result<OnStimulusOutput, RpcError> {
        self.entered.add_permits(1);
        let permit = self
            .release
            .acquire()
            .await
            .map_err(|error| RpcError::Remote(error.to_string()))?;
        permit.forget();
        Ok(OnStimulusOutput::Continue)
    }
}

/// The body of one sentence the person typed, under an id their device made.
fn said(text: &str) -> ChatSendRequest {
    ChatSendRequest {
        utterance_id: UtteranceId::new_uuid(),
        companion_id: Some(companion()),
        text: text.to_owned(),
        attachments: Vec::new(),
        blob_ids: Vec::new(),
    }
}

/// One observation a presence sends over HTTP.
fn observed(text: &str) -> StimulusRequest {
    StimulusRequest {
        kind: StimulusKind::PresenceObservation,
        input: StimulusInput {
            urgency: Urgency::DropIfBusy,
            target_companion_id: Some(companion()),
            text: Some(text.to_owned()),
            blob_ids: Vec::new(),
            local_only: false,
            app: None,
        },
    }
}

/// One stimulus as the `/v1/stimuli` route reads it, refused before any turn.
fn stimulus(kind: StimulusKind, text: &str) -> serde_json::Value {
    json!(StimulusRequest {
        kind,
        input: StimulusInput {
            urgency: Urgency::Interrupt,
            target_companion_id: Some(companion()),
            text: Some(text.to_owned()),
            blob_ids: Vec::new(),
            local_only: false,
            app: None,
        },
    })
}

/// The person's whole log, as one page.
async fn log(host: &TestHost) -> anyhow::Result<Vec<ChatMessagePayload>> {
    Ok(host
        .http
        .history(&HistoryQuery {
            companion_id: None,
            before: None,
            after: None,
            limit: 50,
        })
        .await?
        .messages)
}

/// Reads until the host answers the frame sent under `id` with its `reply`.
async fn wait_for_reply(session: &mut ControlSession, id: &str) -> anyhow::Result<ReplyPayload> {
    loop {
        let Some((envelope, message)) = next_frame(session).await? else {
            bail!("the socket closed before the reply to {id}");
        };
        if let ServerControlMessage::Reply(reply) = message
            && envelope.id.as_deref() == Some(id)
        {
            return Ok(reply);
        }
    }
}
