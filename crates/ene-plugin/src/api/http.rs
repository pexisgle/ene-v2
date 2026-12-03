//! Host-brokered HTTP payloads.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Maximum number of response header fields in a brokered HTTP chunk.
pub const MAX_HTTP_HEADER_FIELDS: usize = 64;
/// Maximum combined name and value bytes in the response header fields.
pub const MAX_HTTP_HEADER_BYTES: usize = 8 * 1024;

/// One HTTP exchange the broker performs for the plugin.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpRequest {
    /// HTTP method, upper case.
    pub method: String,
    /// Absolute URL; the broker refuses anything off the connection origin.
    pub url: String,
    /// Extra request headers.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Request body, base64 encoded.
    #[serde(default)]
    pub body_base64: Option<String>,
    /// Ask the broker to hand chunks out as the network delivers them.
    #[serde(default)]
    pub stream: bool,
}

/// One chunk of a brokered response.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpChunk {
    /// Handle the rest of the response is read through.
    pub handle: String,
    /// HTTP status, repeated on every chunk.
    pub status: u16,
    /// Response headers, sent with the first chunk only.
    pub headers: BTreeMap<String, String>,
    /// Body bytes, base64 encoded.
    pub data_base64: String,
    /// Whether this is the last chunk.
    pub done: bool,
}

impl HttpRequest {
    /// An empty GET request to the specified URL.
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            url: url.into(),
            headers: BTreeMap::new(),
            body_base64: None,
            stream: false,
        }
    }

    /// A POST request carrying JSON, encoded for the broker.
    pub fn post_json(
        url: impl Into<String>,
        value: &impl Serialize,
    ) -> Result<Self, crate::Failure> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        Ok(Self {
            method: "POST".into(),
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body_base64: Some(STANDARD.encode(serde_json::to_vec(value)?)),
            ..Self::get(url)
        })
    }
}
