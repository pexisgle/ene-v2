//! The async HTTP client for the `/v1/*` API, and the error type every SDK
//! transport shares. Bodies and answers are the [`ene_protocol::http`] DTOs; a
//! refusal with the typed `ErrorResponse` body is [`SdkError::Http`], an
//! ill-formed answer is [`SdkError::Transport`] or [`SdkError::Protocol`].
//!
//! This module holds the transport and nothing else: the endpoint methods live
//! in the `generated` submodule, which `tools/ene-codegen` renders from
//! `schemas/openapi.json`, so a route and its client method cannot drift apart.

mod generated;

use std::fmt;

use ene_protocol::control::ErrorPayload;
use ene_protocol::http::ErrorResponse;
use reqwest::{Method, RequestBuilder};
use serde::{Serialize, de::DeserializeOwned};
use url::Url;

#[derive(Debug)]
pub enum SdkError {
    /// The host answered a non-success status with its typed `ErrorResponse`.
    Http { status: u16, error: ErrorPayload },
    /// The request never reached the host, or the socket broke mid-session.
    Transport(anyhow::Error),
    /// The answer was not valid protocol, including an in-band WS `error` frame.
    Protocol(anyhow::Error),
}

impl SdkError {
    pub(crate) fn transport(error: impl Into<anyhow::Error>) -> Self {
        Self::Transport(error.into())
    }

    pub(crate) fn protocol(
        message: impl fmt::Display + fmt::Debug + Send + Sync + 'static,
    ) -> Self {
        Self::Protocol(anyhow::Error::msg(message))
    }

    /// The typed payload of an in-band WS `error` frame, when this is one.
    pub fn remote_error(&self) -> Option<&ErrorPayload> {
        let Self::Protocol(error) = self else {
            return None;
        };
        error.downcast_ref::<RemoteError>().map(|r| &r.0)
    }
}

impl fmt::Display for SdkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { status, error } => {
                let (reason, message) = (&error.reason, &error.message);
                write!(f, "host answered HTTP {status}: {reason:?}: {message}")
            }
            Self::Transport(error) => write!(f, "transport failed: {error}"),
            Self::Protocol(error) => write!(f, "protocol violation: {error}"),
        }
    }
}

impl std::error::Error for SdkError {}

/// An `error` frame the host sent inside a WebSocket session; see [`SdkError::remote_error`].
#[derive(Debug)]
pub struct RemoteError(pub ErrorPayload);

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let RemoteError(error) = self;
        write!(f, "host error frame: {:?}: {}", error.reason, error.message)
    }
}

impl std::error::Error for RemoteError {}

/// A typed client for the host's `/v1/*` HTTP API. `base_url` is normalized to
/// end in `/`; the token goes out as `Authorization: Bearer <token>` when present.
#[derive(Debug, Clone)]
pub struct HostHttpClient {
    client: reqwest::Client,
    base: Url,
    token: Option<String>,
}

impl HostHttpClient {
    /// A client with a default `reqwest` transport.
    pub fn new(base_url: Url, token: Option<String>) -> Self {
        Self::with_client(reqwest::Client::new(), base_url, token)
    }

    /// A client on a caller-supplied `reqwest` transport (timeouts, proxies).
    pub fn with_client(client: reqwest::Client, base_url: Url, token: Option<String>) -> Self {
        let mut base = base_url;
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        base.set_query(None);
        base.set_fragment(None);
        Self {
            client,
            base,
            token,
        }
    }

    /// The URL of one endpoint: the base URL with `segments` pushed onto its
    /// path.
    ///
    /// Every segment is percent-encoded by `url`, so an id holding `/`, `?`, `#`
    /// or a space addresses one path segment and can never escape the base path
    /// — including a base that carries a prefix of its own.
    fn endpoint(&self, segments: &[&str]) -> Result<Url, SdkError> {
        let mut url = self.base.clone();
        {
            let mut path = url.path_segments_mut().map_err(|()| {
                SdkError::protocol(format!("the base URL `{}` takes no path", self.base))
            })?;
            // The base always ends in `/`, so its last segment is the empty
            // remainder the next push would otherwise follow.
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        Ok(url)
    }

    /// Builds an authenticated request for one endpoint.
    pub(crate) fn request_segments(
        &self,
        method: Method,
        segments: &[&str],
    ) -> Result<RequestBuilder, SdkError> {
        let builder = self.client.request(method, self.endpoint(segments)?);
        Ok(match &self.token {
            Some(token) => builder.bearer_auth(token),
            None => builder,
        })
    }

    /// Builds an authenticated request with a JSON body (the workspace
    /// `reqwest` lacks its `json` feature).
    pub(crate) fn request_json_segments(
        &self,
        method: Method,
        segments: &[&str],
        body: &impl Serialize,
    ) -> Result<RequestBuilder, SdkError> {
        let bytes = serde_json::to_vec(body).map_err(SdkError::protocol)?;
        Ok(self
            .request_segments(method, segments)?
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(bytes))
    }

    /// Executes one request: the answer's bytes, or the typed [`SdkError`].
    async fn roundtrip(&self, builder: RequestBuilder) -> Result<Vec<u8>, SdkError> {
        let response = builder.send().await.map_err(SdkError::transport)?;
        if !response.status().is_success() {
            return Err(decode_error(response).await);
        }
        let bytes = response.bytes().await.map_err(SdkError::transport)?;
        Ok(bytes.to_vec())
    }

    async fn decode<T: DeserializeOwned>(&self, builder: RequestBuilder) -> Result<T, SdkError> {
        serde_json::from_slice(&self.roundtrip(builder).await?).map_err(SdkError::protocol)
    }

    /// One `GET`-like call: the JSON answer, decoded.
    pub(crate) async fn send_segments<T: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
    ) -> Result<T, SdkError> {
        self.decode(self.request_segments(method, segments)?).await
    }

    /// One call filtered by a typed query DTO: the JSON answer, decoded.
    pub(crate) async fn send_query_segments<T: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        query: &impl Serialize,
    ) -> Result<T, SdkError> {
        self.decode(self.request_segments(method, segments)?.query(query))
            .await
    }

    /// One call carrying a JSON body: the JSON answer, decoded.
    pub(crate) async fn send_json_segments<T: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        body: &impl Serialize,
    ) -> Result<T, SdkError> {
        self.decode(self.request_json_segments(method, segments, body)?)
            .await
    }

    /// One call carrying raw bytes under `content_type`: the JSON answer, decoded.
    pub(crate) async fn send_binary_segments<T: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<T, SdkError> {
        let builder = self
            .request_segments(method, segments)?
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(bytes);
        self.decode(builder).await
    }

    /// One call whose answer is raw bytes rather than JSON.
    pub(crate) async fn download_segments(
        &self,
        method: Method,
        segments: &[&str],
    ) -> Result<Vec<u8>, SdkError> {
        self.roundtrip(self.request_segments(method, segments)?)
            .await
    }

    /// One call with no body and no answer (a `202` or `204`).
    pub(crate) async fn send_empty_segments(
        &self,
        method: Method,
        segments: &[&str],
    ) -> Result<(), SdkError> {
        self.roundtrip(self.request_segments(method, segments)?)
            .await
            .map(|_| ())
    }

    /// One call carrying a JSON body and answering nothing (`204`).
    pub(crate) async fn send_empty_json_segments(
        &self,
        method: Method,
        segments: &[&str],
        body: &impl Serialize,
    ) -> Result<(), SdkError> {
        self.roundtrip(self.request_json_segments(method, segments, body)?)
            .await
            .map(|_| ())
    }

    /// One call filtered by a typed query DTO and answering nothing (`204`).
    pub(crate) async fn send_empty_query_segments(
        &self,
        method: Method,
        segments: &[&str],
        query: &impl Serialize,
    ) -> Result<(), SdkError> {
        self.roundtrip(self.request_segments(method, segments)?.query(query))
            .await
            .map(|_| ())
    }
}

/// Reads a refusal into [`SdkError::Http`], else [`SdkError::Protocol`] if untyped.
async fn decode_error(response: reqwest::Response) -> SdkError {
    let status = response.status().as_u16();
    let bytes = response.bytes().await.ok();
    let parsed: Option<ErrorResponse> = bytes.and_then(|b| serde_json::from_slice(&b).ok());
    match parsed.map(|body| body.error) {
        Some(error) => SdkError::Http { status, error },
        None => SdkError::protocol(format!("HTTP {status}: not an ErrorResponse body")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The URL one path is addressed at, under `base`.
    fn url_of(base: &str, segments: &[&str]) -> anyhow::Result<String> {
        let base: Url = base.parse()?;
        let client = HostHttpClient::new(base, None);
        Ok(client.endpoint(segments)?.to_string())
    }

    #[test]
    fn path_segments_are_pushed_onto_a_bare_base() -> anyhow::Result<()> {
        assert_eq!(
            url_of("http://host:8080", &["v1", "health"])?,
            "http://host:8080/v1/health"
        );
        Ok(())
    }

    #[test]
    fn path_segments_keep_the_bases_own_prefix() -> anyhow::Result<()> {
        assert_eq!(
            url_of("http://host:8080/ene/", &["v1", "health"])?,
            "http://host:8080/ene/v1/health"
        );
        assert_eq!(
            url_of("http://host/ene", &["v1", "health"])?,
            "http://host/ene/v1/health"
        );
        Ok(())
    }

    #[test]
    fn a_segment_holding_path_syntax_stays_one_segment() -> anyhow::Result<()> {
        assert_eq!(
            url_of("http://host", &["v1", "companions", "a/b?c#d e", "call"])?,
            "http://host/v1/companions/a%2Fb%3Fc%23d%20e/call"
        );
        Ok(())
    }

    #[test]
    fn a_base_query_and_fragment_are_dropped() -> anyhow::Result<()> {
        assert_eq!(
            url_of("http://host/ene/?x=1#y", &["v1"])?,
            "http://host/ene/v1"
        );
        Ok(())
    }
}
