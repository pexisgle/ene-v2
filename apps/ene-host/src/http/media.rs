#![forbid(unsafe_code)]

//! The binary and companion routes: short-lived blobs, content-addressed
//! avatars, and creating or deleting a companion.
//!
//! Blobs are the only way bytes travel beside the pure-JSON Control WS
//! (`docs/api.md` section 1); a `presence` may read any live blob and a `node`
//! only the ones it uploaded or one `node.invoke` opened for it.

use super::{AvatarResponse, SharedMessagesQuery};
use crate::auth::AuthPrincipal;
use crate::blobs::OCTET_STREAM;
use crate::error::ApiResult;
use crate::state::{Area, HostState};
use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use ene_domain::id::{BlobId, CompanionId};
use ene_protocol::http::{BlobUploadResponse, PutCompanionRequest};
use ene_store::companions::NewCompanion;
use std::sync::Arc;

/// `POST /v1/blobs`: upload a short-lived binary and answer its id.
pub async fn upload_blob(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<BlobUploadResponse>> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or(OCTET_STREAM)
        .to_owned();
    let uploaded = state
        .blobs
        .put(body.to_vec(), &content_type, &principal.client_id)?;
    Ok(Json(uploaded))
}

/// `GET /v1/blobs/{id}`: download a blob's bytes.
pub async fn download_blob(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(blob_id): Path<BlobId>,
) -> ApiResult<Response> {
    let (bytes, content_type) = state.blobs.get(&blob_id, &principal)?;
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `PUT /v1/avatars`: register an avatar and answer the SHA-256 that names it.
pub async fn put_avatar(
    State(state): State<Arc<HostState>>,
    body: Bytes,
) -> ApiResult<Json<AvatarResponse>> {
    let sha256 = state.avatars.put(&body)?;
    Ok(Json(AvatarResponse { sha256 }))
}

/// `GET /v1/avatars/{sha256}`: fetch an avatar's bytes.
pub async fn get_avatar(
    State(state): State<Arc<HostState>>,
    Path(sha256): Path<String>,
) -> ApiResult<Response> {
    let bytes = state.avatars.get(&sha256)?;
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("model/gltf-binary"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    Ok(response)
}

/// `PUT /v1/companions/{id}`: create or replace a companion. The request names
/// no voices, so the saved ones stay as they are.
pub async fn put_companion(
    State(state): State<Arc<HostState>>,
    Path(companion_id): Path<CompanionId>,
    Json(request): Json<PutCompanionRequest>,
) -> ApiResult<StatusCode> {
    let voices_json = state
        .store
        .get_companion(&companion_id)
        .await?
        .map_or_else(|| "[]".to_owned(), |saved| saved.voices_json);
    let companion = NewCompanion {
        id: companion_id,
        avatar_sha256: request.avatar_sha256,
        profile: request.profile,
        voices_json,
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
