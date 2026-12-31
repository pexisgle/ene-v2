//! The raw HTTP plumbing the calls travel on: endpoint URLs, JSON posts,
//! and bounded answer reading.

use std::time::Duration;

use anyhow::{Result, anyhow};
use ene_plugin_abi::model::{ProviderError, ProviderErrorKind};
use serde_json::Value;

use super::{Connection, failure, status_kind};

/// The most one answer's body may carry, in bytes.
const MAX_BODY: usize = 32 * 1024 * 1024;

pub(super) fn endpoint_url(base: &str, path: &str, pairs: &[(&str, &str)]) -> Result<String> {
    let mut url = url::Url::parse(&format!("{base}{path}"))
        .map_err(|_| anyhow!("the endpoint is not a URL"))?;
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in pairs {
            query.append_pair(key, value);
        }
    }
    Ok(url.into())
}

pub(super) fn post_json(
    conn: &Connection,
    url: String,
    body: &Value,
) -> Result<reqwest::RequestBuilder> {
    Ok(conn
        .http
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(body)?))
}

/// Sends one request, refusing a non-success answer with its status and the
/// wait it asks for: the body is never read into an error, so nothing it
/// echoes leaks.
pub(super) async fn send(
    conn: &Connection,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, ProviderError> {
    let response = request.send().await.map_err(|error| {
        failure(
            ProviderErrorKind::Unreachable,
            conn.sanitize(error).to_string(),
            None,
        )
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    Err(failure(
        status_kind(status.as_u16()),
        format!("the provider answered HTTP {status}"),
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse().ok())
            .map(Duration::from_secs),
    ))
}

pub(super) async fn get_json(conn: &Connection, url: String) -> Result<Value, ProviderError> {
    read_json(send(conn, conn.http.get(url)).await?).await
}

/// Reads one answer's body whole, bounded, as JSON.
pub(super) async fn read_json(response: reqwest::Response) -> Result<Value, ProviderError> {
    let bytes = read_bytes(response).await?;
    serde_json::from_slice(&bytes).map_err(|_| {
        failure(
            ProviderErrorKind::Other,
            "the provider's answer is not JSON",
            None,
        )
    })
}

/// Reads one answer's body whole, bounded.
pub(super) async fn read_bytes(response: reqwest::Response) -> Result<Vec<u8>, ProviderError> {
    let bytes = response.bytes().await.map_err(|_| {
        failure(
            ProviderErrorKind::Unreachable,
            "the answer's body could not be read",
            None,
        )
    })?;
    if bytes.len() > MAX_BODY {
        return Err(failure(
            ProviderErrorKind::Other,
            "the answer's body is too large",
            None,
        ));
    }
    Ok(bytes.to_vec())
}
