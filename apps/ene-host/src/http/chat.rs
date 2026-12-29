#![forbid(unsafe_code)]

//! Dialogue and work routes: sending text, stopping a turn, reading history,
//! answering a card, and listing or stopping work.
//!
//! Sending is the HTTP twin of `stimulus.emit` (`docs/api.md` section 3-4): the
//! `message_id` is the idempotency key and the answer is the `utterance_id`
//! every turn of that sentence carries as its `origin_utterance_id`.

use super::WorkSessionListResponse;
use crate::auth::AuthPrincipal;
use crate::error::{ApiError, ApiResult};
use crate::state::HostState;
use axum::{
    Json,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
};
use ene_domain::id::{InteractionId, MessageId, TurnId, UtteranceId, WorkSessionId};
use ene_domain::safety::{Stimulus, StimulusKind};
use ene_domain::types::Urgency;
use ene_protocol::http::{
    ChatSendRequest, ChatSendResponse, HistoryQuery, HistoryResponse, InteractionAnswerRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;

/// `POST /v1/chat/send`: a typed sentence, accepted with its utterance id.
pub async fn send_chat(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Json(request): Json<ChatSendRequest>,
) -> ApiResult<(StatusCode, Json<ChatSendResponse>)> {
    if request.text.trim().is_empty()
        && request.attachments.is_empty()
        && request.blob_ids.is_empty()
    {
        return Err(ApiError::invalid("text", "a message needs some content"));
    }
    if request.message_id.trim().is_empty() {
        return Err(ApiError::invalid(
            "message_id",
            "a message needs its idempotency id",
        ));
    }
    let images = state.blobs.images(&request.blob_ids, &principal)?;
    let stimulus = Stimulus {
        id: request.message_id.clone(),
        kind: StimulusKind::UserText,
        urgency: Urgency::Interrupt,
        source_client_id: Some(principal.client_id.clone()),
        target_companion_id: request.companion_id,
        text: Some(request.text),
        attachments: request.attachments,
        watch_ids: Vec::new(),
        blob_ids: request.blob_ids,
        local_only: false,
        metadata: BTreeMap::new(),
    };
    let accepted = state
        .kernel
        .submit_stimulus(&principal.client_id, stimulus, images)
        .await?;
    state.remember_utterance(&accepted.utterance_id, &request.message_id);
    Ok((
        StatusCode::ACCEPTED,
        Json(ChatSendResponse {
            utterance_id: accepted.utterance_id,
        }),
    ))
}

/// `POST /v1/utterances/{id}/stop`: stop every turn one sentence started.
pub async fn stop_utterance(
    State(state): State<Arc<HostState>>,
    Path(utterance_id): Path<UtteranceId>,
) -> ApiResult<StatusCode> {
    let client_message_id = state
        .client_message_of(&utterance_id)
        .unwrap_or_else(|| utterance_id.to_string());
    state.kernel.stop_utterance(&client_message_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/turns/{id}/stop`: stop the turn one companion is streaming.
///
/// The kernel stops work per companion, so the companion the turn belongs to
/// is resolved first; a turn this host never streamed is a `404`.
pub async fn stop_turn(
    State(state): State<Arc<HostState>>,
    Path(turn_id): Path<TurnId>,
) -> ApiResult<StatusCode> {
    let turn = state
        .turn(&turn_id)
        .ok_or_else(|| ApiError::not_found(format!("turn {turn_id}")))?;
    state.kernel.stop_turn(&turn.companion_id).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/history`: one page of a companion's timeline, or of the person's
/// master log. `before` / `after` name a message id, so a resumed client fills
/// its gap without duplicates. A message that is no longer in the log is a
/// `410 Gone` (`reason: "cursor_gone"`), telling the client to read the history
/// again rather than to stop (docs/api.md 3-1).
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

/// `POST /v1/interactions/{id}/answer`: the HTTP twin of `interaction.answer`.
///
/// This host runs no work engine, so no confirmation is ever open here; an
/// answer to one is a `404` rather than a silent success.
pub async fn answer_interaction(
    State(_state): State<Arc<HostState>>,
    Path(interaction_id): Path<InteractionId>,
    Json(_request): Json<InteractionAnswerRequest>,
) -> ApiResult<StatusCode> {
    Err(ApiError::not_found(format!(
        "interaction {interaction_id} is not waiting on this host"
    )))
}

/// `GET /v1/work/sessions`: the work sessions this host knows.
pub async fn list_work_sessions(
    State(state): State<Arc<HostState>>,
) -> ApiResult<Json<WorkSessionListResponse>> {
    Ok(Json(WorkSessionListResponse {
        work_sessions: state.work_sessions().await,
    }))
}

/// `POST /v1/work/sessions/{id}/stop`: interrupt one work session.
///
/// Nothing executes work in this wiring, so stopping means the session is
/// removed and its run rows cascade away with it.
pub async fn stop_work_session(
    State(state): State<Arc<HostState>>,
    Path(session_id): Path<WorkSessionId>,
) -> ApiResult<StatusCode> {
    let known = state
        .store
        .get_work_session(&session_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("work session {session_id}")))?;
    state.store.delete_work_session(&known.id).await?;
    state.bump_host_version();
    Ok(StatusCode::NO_CONTENT)
}
