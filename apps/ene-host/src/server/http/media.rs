//! The binary routes: short-lived blobs and content-addressed avatars.
//!
//! Blobs are the only way bytes travel beside the pure-JSON Control WS
//! (`docs/api.md` section 1); a `presence` may read any live blob and a `node`
//! only the ones it uploaded or one `node.invoke` opened for it. Avatars are
//! content-addressed by their SHA-256, so a model the host already holds is
//! never uploaded twice.

use crate::server::auth::AuthPrincipal;
use crate::server::blobs::OCTET_STREAM;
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
use ene_protocol::http::{BlobUploadResponse, PutAvatarResponse};
use headers::{CacheControl, ContentType, HeaderMapExt};
use std::sync::Arc;
use std::time::Duration;

/// The media type an avatar model travels as.
const GLTF_BINARY: &str = "model/gltf-binary";

/// Marker schema so binary request/response bodies render as OpenAPI
/// `{ "type": "string", "format": "binary" }` rather than an array of integers.
struct BinaryBody;

impl utoipa::PartialSchema for BinaryBody {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::ObjectBuilder::new()
            .schema_type(utoipa::openapi::schema::Type::String)
            .format(Some(utoipa::openapi::SchemaFormat::KnownFormat(
                utoipa::openapi::KnownFormat::Binary,
            )))
            .into()
    }
}

impl utoipa::ToSchema for BinaryBody {}

/// `POST /v1/blobs`: upload a short-lived binary and answer its id.
#[utoipa::path(
    post,
    path = "/v1/blobs",
    tag = "blobs",
    operation_id = "upload_blob",
    security(("bearer_auth" = [])),
    request_body(content = inline(BinaryBody), content_type = "application/octet-stream"),
    responses((
        status = 200,
        description = "The id the binary was stored under and when it expires",
        body = BlobUploadResponse
    ))
)]
pub async fn upload_blob(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<BlobUploadResponse>> {
    let content_type = headers
        .typed_get::<ContentType>()
        .map_or_else(|| OCTET_STREAM.to_owned(), |ct| ct.to_string());
    let uploaded = state
        .blobs
        .put(&body, &content_type, &principal.client_id)?;
    Ok(Json(uploaded))
}

/// `GET /v1/blobs/{id}`: download a blob's bytes.
#[utoipa::path(
    get,
    path = "/v1/blobs/{blob_id}",
    tag = "blobs",
    operation_id = "download_blob",
    security(("bearer_auth" = [])),
    responses((
        status = 200,
        description = "The binary's bytes, in the content type it was uploaded with",
        body = inline(BinaryBody),
        content_type = "application/octet-stream"
    ))
)]
pub async fn download_blob(
    State(state): State<Arc<HostState>>,
    Extension(principal): Extension<AuthPrincipal>,
    Path(blob_id): Path<String>,
) -> ApiResult<Response> {
    let (bytes, content_type) = state.blobs.get(&BlobId::from(blob_id), &principal)?;
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.typed_insert(CacheControl::new().with_no_store());
    Ok(response)
}

/// `PUT /v1/avatars`: register an avatar and answer the SHA-256 that names it.
#[utoipa::path(
    put,
    path = "/v1/avatars",
    tag = "avatars",
    operation_id = "put_avatar",
    security(("bearer_auth" = [])),
    request_body(content = inline(BinaryBody), content_type = "model/gltf-binary"),
    responses((
        status = 200,
        description = "The content hash the model was stored under",
        body = PutAvatarResponse
    ))
)]
pub async fn put_avatar(
    State(state): State<Arc<HostState>>,
    body: Bytes,
) -> ApiResult<Json<PutAvatarResponse>> {
    Ok(Json(PutAvatarResponse {
        sha256: state.avatars.put(&body)?,
    }))
}

/// `GET /v1/avatars/{sha256}`: fetch an avatar's bytes.
#[utoipa::path(
    get,
    path = "/v1/avatars/{sha256}",
    tag = "avatars",
    operation_id = "get_avatar",
    security(("bearer_auth" = [])),
    responses((
        status = 200,
        description = "The avatar model's bytes",
        body = inline(BinaryBody),
        content_type = "model/gltf-binary"
    ))
)]
pub async fn get_avatar(
    State(state): State<Arc<HostState>>,
    Path(sha256): Path<String>,
) -> ApiResult<Response> {
    let bytes = state.avatars.get(&sha256)?;
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(GLTF_BINARY));
    // Content-addressed, so a year of public caching is safe; `immutable`
    // keeps browsers from revalidating a model they already hold.
    headers.typed_insert(
        CacheControl::new()
            .with_public()
            .with_max_age(Duration::from_secs(31_536_000))
            .with_immutable(),
    );
    Ok(response)
}
