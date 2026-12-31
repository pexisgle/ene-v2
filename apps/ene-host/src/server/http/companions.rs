//! The companion routes: `/v1/companions*` creates, replaces, deletes, calls
//! and dismisses a companion (`docs/api.md` 3-2, コンパニオンの居場所).
//!
//! Every route sits behind the `presence` role. Calling and dismissing act with
//! this device's own authority: the companion moves onto, or rests away from,
//! the device its token is bound to.

use super::SharedMessagesQuery;
use crate::server::auth::AuthPrincipal;
use crate::server::error::ApiResult;
use crate::server::state::{Area, HostState};
use axum::{
    Json,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
};
use ene_domain::id::CompanionId;
use ene_protocol::http::PutCompanionRequest;
use ene_store::companions::NewCompanion;
use std::sync::Arc;

/// `PUT /v1/companions/{id}`: create or replace a companion.
pub async fn put_companion(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<CompanionId>,
    Json(request): Json<PutCompanionRequest>,
) -> ApiResult<StatusCode> {
    let companion = NewCompanion {
        id: companion_id,
        avatar_sha256: request.avatar_sha256,
        profile: request.profile,
    };
    state
        .kernel
        .put_companion(companion, request.revision)
        .await?;
    state.announce(Area::Companions).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/companions/{id}`: delete a companion and, with
/// `?shared_messages=delete`, its words in the companions that shared the
/// conversation.
pub async fn delete_companion(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<CompanionId>,
    Query(query): Query<SharedMessagesQuery>,
) -> ApiResult<StatusCode> {
    // A plugin that did not confirm is reported, but the companion is gone
    // either way, so the others are told before the answer goes out.
    let deleted = state
        .kernel
        .delete_companion(&companion_id, query.deletes_shared())
        .await;
    state.announce(Area::Companions).await;
    deleted?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/companions/{id}/call`: move a companion onto this device, which is
/// the one its token is bound to (`docs/api.md` 3-2, コンパニオンの居場所).
pub async fn call_companion(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(companion_id): Path<CompanionId>,
) -> ApiResult<StatusCode> {
    state
        .kernel
        .call_companion(&principal.client_id, &companion_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/companions/{id}/dismiss`: put a companion of this device to rest
/// until it is called again.
pub async fn dismiss_companion(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(companion_id): Path<CompanionId>,
) -> ApiResult<StatusCode> {
    state
        .kernel
        .dismiss_companion(&principal.client_id, &companion_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_message_switch_only_accepts_delete() {
        let query = SharedMessagesQuery {
            shared_messages: Some("delete".to_owned()),
        };
        assert!(query.deletes_shared());
        assert!(!SharedMessagesQuery::default().deletes_shared());
        assert!(
            !SharedMessagesQuery {
                shared_messages: Some("keep".to_owned()),
            }
            .deletes_shared()
        );
    }
}
