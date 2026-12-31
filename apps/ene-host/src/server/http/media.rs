//! The binary routes: short-lived blobs and content-addressed avatars.
//!
//! Blobs are the only way bytes travel beside the pure-JSON Control WS
//! (`docs/api.md` section 1); a `presence` may read any live blob and a `node`
//! only the ones it uploaded or one `node.invoke` opened for it. Avatars are
//! content-addressed by their SHA-256, so a model the host already holds is
//! never uploaded twice.

use crate::blobs::OCTET_STREAM;
use crate::server::auth::AuthPrincipal;
use crate::server::error::ApiResult;
use crate::server::state::HostState;
use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Path, State},
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};
use ene_domain::id::BlobId;
use ene_protocol::http::BlobUploadResponse;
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
        .put(&body, &content_type, &principal.client_id)?;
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
) -> ApiResult<Json<serde_json::Value>> {
    Ok(Json(serde_json::json!({
        "sha256": state.avatars.put(&body)?,
    })))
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
