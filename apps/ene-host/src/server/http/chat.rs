//! Dialogue routes: sending text and stimuli, stopping a turn, and reading
//! history.
//!
//! Everything the person does on a `presence` device enters here, and the host
//! stamps the stimulus kind from the route it arrived on (`docs/api.md` 3-4), so
//! a client cannot name one. The `utterance_id` of `POST /v1/chat/send` is the
//! id the device made for the sentence: a resend is accepted once, and the turns
//! that sentence started carry it as their `origin_utterance_id`.

use crate::server::auth::AuthPrincipal;
use crate::server::error::{ApiError, ApiResult};
use crate::server::state::HostState;
use axum::{
    Json,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
};
use ene_domain::id::{MessageId, TurnId, UtteranceId};
use ene_domain::safety::{Attachment, Stimulus, StimulusKind};
use ene_domain::types::Urgency;
use ene_protocol::control::StimulusInput;
use ene_protocol::http::{
    ChatSendRequest, HistoryEraseRequest, HistoryEraseResponse, HistoryQuery, HistoryResponse,
    StimulusRequest,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// `POST /v1/chat/send`: a typed sentence, accepted as the utterance its device
/// made. The answer is `202` with no body: the reply arrives over the Control WS.
#[utoipa::path(
    post,
    path = "/v1/chat/send",
    tag = "chat",
    operation_id = "send_chat",
    security(("bearer_auth" = [])),
    request_body = ChatSendRequest,
    responses((status = 202, description = "The sentence was accepted"))
)]
pub async fn send_chat(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(request): Json<ChatSendRequest>,
) -> ApiResult<StatusCode> {
    if request.text.trim().is_empty()
        && request.attachments.is_empty()
        && request.blob_ids.is_empty()
    {
        return Err(ApiError::invalid("text", "a message needs some content"));
    }
    if uuid::Uuid::parse_str(request.utterance_id.as_str()).is_err() {
        return Err(ApiError::invalid(
            "utterance_id",
            "the utterance id the device makes is a UUID",
        ));
    }
    let input = StimulusInput {
        urgency: Urgency::Interrupt,
        target_companion_id: request.companion_id,
        text: Some(request.text),
        blob_ids: request.blob_ids,
        local_only: false,
        app: None,
    };
    submit(
        &state,
        &principal,
        StimulusKind::UserText,
        input,
        Some(request.utterance_id),
        request.attachments,
    )
    .await?;
    Ok(StatusCode::ACCEPTED)
}

/// `POST /v1/stimuli`: a touch or an observation. The person's own words and a
/// node's events have entrances of their own, so they are refused here.
#[utoipa::path(
    post,
    path = "/v1/stimuli",
    tag = "chat",
    operation_id = "send_stimulus",
    security(("bearer_auth" = [])),
    request_body = StimulusRequest,
    responses((status = 202, description = "The stimulus was accepted"))
)]
pub async fn send_stimulus(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(request): Json<StimulusRequest>,
) -> ApiResult<StatusCode> {
    if !matches!(
        request.kind,
        StimulusKind::PresenceTouch | StimulusKind::PresenceObservation
    ) {
        return Err(ApiError::invalid(
            "kind",
            format!("{:?} is not sent to this route", request.kind),
        ));
    }
    submit(
        &state,
        &principal,
        request.kind,
        request.input,
        None,
        Vec::new(),
    )
    .await?;
    Ok(StatusCode::ACCEPTED)
}

/// Hands one stimulus to the kernel, to the end.
///
/// The kind and, but for the person's own words, the id are the host's: the id
/// of `user.text` stays the one the device made, because a resend of that
/// sentence is recognized by it. The submission runs in a task of its own and is
/// awaited here, because axum drops a handler's future when the client
/// disconnects: a sentence must never be saved without its turn starting.
pub(crate) async fn submit(
    state: &Arc<HostState>,
    principal: &AuthPrincipal,
    kind: StimulusKind,
    input: StimulusInput,
    utterance_id: Option<UtteranceId>,
    attachments: Vec<Attachment>,
) -> ApiResult<()> {
    // The application a stimulus is about rides in its metadata, which the
    // hooks and the recall read; the person's own words name none.
    let app = input
        .app
        .as_deref()
        .map(str::trim)
        .filter(|app| !app.is_empty());
    let metadata = app.map_or_else(BTreeMap::new, |app| {
        BTreeMap::from([("app".to_owned(), Value::String(app.to_owned()))])
    });
    let stimulus = Stimulus {
        id: utterance_id.map_or_else(
            || uuid::Uuid::new_v4().to_string(),
            |utterance_id| utterance_id.to_string(),
        ),
        kind,
        urgency: input.urgency,
        source_client_id: Some(principal.client_id.clone()),
        target_companion_id: input.target_companion_id,
        text: input.text,
        attachments,
        blob_ids: input.blob_ids,
        local_only: input.local_only,
        expires_at: None,
        metadata,
    };
    // The bytes stay in the blob store: this only says that this device may
    // send them. The kernel reads them when the model is called.
    state.blobs.check_readable(&stimulus.blob_ids, principal)?;
    let kernel = state.kernel.clone();
    let client_id = principal.client_id.clone();
    let submission =
        tokio::spawn(async move { kernel.submit_stimulus(&client_id, stimulus).await })
            .await
            .map_err(|error| {
                ApiError::internal(format!("the stimulus was not accepted: {error}"))
            })?;
    submission?;
    Ok(())
}

/// `POST /v1/utterances/{id}/stop`: stop every turn one sentence started.
#[utoipa::path(
    post,
    path = "/v1/utterances/{utterance_id}/stop",
    tag = "chat",
    operation_id = "stop_utterance",
    security(("bearer_auth" = [])),
    responses((status = 204, description = "Every turn of the sentence is stopped"))
)]
pub async fn stop_utterance(
    State(state): State<Arc<HostState>>,
    Path(utterance_id): Path<String>,
) -> ApiResult<StatusCode> {
    state
        .kernel
        .stop_utterance(&UtteranceId::from(utterance_id))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/turns/{id}/stop`: stop one turn.
///
/// A turn this host never streamed, or one that already ended, is a `404`.
#[utoipa::path(
    post,
    path = "/v1/turns/{turn_id}/stop",
    tag = "chat",
    operation_id = "stop_turn",
    security(("bearer_auth" = [])),
    responses((status = 204, description = "The turn is stopped"))
)]
pub async fn stop_turn(
    State(state): State<Arc<HostState>>,
    Path(turn_id): Path<String>,
) -> ApiResult<StatusCode> {
    state.kernel.stop_turn(&TurnId::from(turn_id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/history`: one page of a companion's timeline, or of the person's
/// master log. `before` / `after` name a message id, so a resumed client fills
/// its gap without duplicates. A message that is no longer in the log is a
/// `410 Gone` (`reason: "cursor_gone"`), telling the client to read the history
/// again rather than to stop (docs/api.md 3-1).
#[utoipa::path(
    get,
    path = "/v1/history",
    tag = "chat",
    operation_id = "history",
    security(("bearer_auth" = [])),
    extensions(("x-ene-query-schema" = json!("HistoryQuery"))),
    responses((
        status = 200,
        description = "One page of the timeline, newest last",
        body = HistoryResponse
    ))
)]
pub async fn history(
    State(state): State<Arc<HostState>>,
    Query(query): Query<HistoryQuery>,
) -> ApiResult<Json<HistoryResponse>> {
    let before_seq = resolve_cursor(&state, query.before.as_ref()).await?;
    let after_seq = resolve_cursor(&state, query.after.as_ref()).await?;
    Ok(Json(
        state
            .history(
                query.companion_id.as_ref(),
                before_seq,
                after_seq,
                query.limit,
            )
            .await?,
    ))
}

/// The stored sequence one `before` / `after` cursor names, or the `410` that
/// tells the client its cursor has gone.
async fn resolve_cursor(
    state: &Arc<HostState>,
    cursor: Option<&MessageId>,
) -> ApiResult<Option<i64>> {
    let Some(message_id) = cursor else {
        return Ok(None);
    };
    state
        .store
        .message_seq(message_id)
        .await?
        .map(Some)
        .ok_or_else(|| {
            ApiError::cursor_gone(format!(
                "message {message_id} is no longer in this host's history"
            ))
        })
}

/// `POST /v1/history/erase`: physically erase conversation history while the
/// host keeps running, then broadcast `history.erased`. An empty body erases
/// every companion's history.
#[utoipa::path(
    post,
    path = "/v1/history/erase",
    tag = "chat",
    operation_id = "erase_history",
    security(("bearer_auth" = [])),
    request_body = HistoryEraseRequest,
    responses((
        status = 200,
        description = "What was erased, and which plugin could not erase its part",
        body = HistoryEraseResponse
    ))
)]
pub async fn erase_history(
    State(state): State<Arc<HostState>>,
    Json(request): Json<HistoryEraseRequest>,
) -> ApiResult<Json<HistoryEraseResponse>> {
    state
        .kernel
        .erase_history(request.companion_id.as_ref())
        .await?;
    Ok(Json(HistoryEraseResponse {
        erased: true,
        failed_plugins: Vec::new(),
    }))
}
