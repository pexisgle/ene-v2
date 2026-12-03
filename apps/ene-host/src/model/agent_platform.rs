use crate::error::{invalid, missing};
use anyhow::{Context as _, Result};
use bytes::Bytes;
use ene_core::agent_platform::Options;
use ene_rpc::Connection;
use http::{HeaderValue, Method, Request, Response, Uri};
use rig_core::{
    catalog::Catalog,
    http_client::{self, HttpClientExt, LazyBody, MultipartForm, StreamingResponse},
    operation::Completion,
    providers::{
        gemini::{GeminiConfig, completion::GenerateContent},
        registry::ProviderId,
    },
};
use std::{future::Future, time::Duration};

pub(super) const ENDPOINT: &str = "https://aiplatform.googleapis.com";

const CANDIDATES: &[&str] = &[
    "gemini-4-pro",
    "gemini-4-flash",
    "gemini-3.8-flash",
    "gemini-3.7-flash",
    "gemini-3.6-flash",
    "gemini-3.5-flash",
    "gemini-3.5-flash-lite",
    "gemini-3.1-flash-lite",
    "gemini-3.1-pro-preview",
    "gemini-3.1-pro-preview-customtools",
    "gemini-3-flash-preview",
    "gemini-2.5-flash",
    "gemini-2.5-pro",
];

pub(crate) fn publisher(connection: &Connection) -> Result<String> {
    let options = Options::parse(&connection.options_json)
        .ok_or_else(|| invalid("invalid Google Agent Platform options"))?;
    let project = options.project_id.trim();
    let location = options.location.trim();
    if connection.endpoint.trim_end_matches('/') != ENDPOINT {
        return Err(invalid("invalid Google Agent Platform endpoint"));
    }
    if project.is_empty() {
        return if location.is_empty() {
            Ok(format!("{ENDPOINT}/v1/publishers/google/models"))
        } else {
            Err(invalid(
                "Google project is required when specifying a location",
            ))
        };
    }
    let location = if location.is_empty() {
        "global"
    } else {
        location
    };
    if !valid_resource(project) || !valid_resource(location) {
        return Err(invalid("invalid Google Agent Platform project or location"));
    }
    let host = match location {
        "global" => ENDPOINT.to_owned(),
        "us" | "eu" => format!("https://aiplatform.{location}.rep.googleapis.com"),
        _ => format!("https://{location}-aiplatform.googleapis.com"),
    };
    Ok(format!(
        "{host}/v1/projects/{project}/locations/{location}/publishers/google/models"
    ))
}

fn valid_resource(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn valid_model(model: &str) -> bool {
    model.starts_with("gemini-")
        && model.len() > "gemini-".len()
        && model.len() <= 100
        && model.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-' | b'_')
        })
}

#[derive(Clone)]
pub(super) struct AgentPlatform {
    http: http_client::DynHttpClient,
    publisher: String,
    key: HeaderValue,
}

impl AgentPlatform {
    pub(super) fn new(
        http: http_client::DynHttpClient,
        connection: &Connection,
        secret: Option<&str>,
    ) -> Result<Self> {
        let publisher = publisher(connection)?;
        let mut key = HeaderValue::from_str(secret.filter(|key| !key.is_empty()).ok_or({
            crate::error::ApiError(
                connectrpc::ErrorCode::Unauthenticated,
                "Google API key missing",
            )
        })?)
        .map_err(|_| invalid("invalid Google API key"))?;
        key.set_sensitive(true);
        Ok(Self {
            http,
            publisher,
            key,
        })
    }

    pub(super) fn completion(&self, model: &str) -> Result<rig_core::DynModel<Completion>> {
        if !valid_model(model) {
            return Err(invalid("invalid Google Agent Platform model ID"));
        }
        let provider =
            ProviderId::catalog("gcp.gemini").context("Gemini is absent from Rig's catalog")?;
        let wire = GenerateContent::new(GeminiConfig::new("").with_base_url(ENDPOINT), model)
            .with_facts(Catalog::builtin().facts(provider, model));
        Ok(rig_core::Model::new(
            wire,
            PublisherHttp {
                http: self.http.clone(),
                publisher: self.publisher.clone(),
                key: self.key.clone(),
            },
        )
        .erase())
    }

    pub(super) async fn models(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for batch in CANDIDATES.chunks(4) {
            let requests = batch.iter().map(|&model| self.verify_model(model));
            for result in futures_util::future::join_all(requests).await {
                if let Some(model) = result? {
                    names.push(model.to_owned());
                }
            }
        }
        if names.is_empty() {
            return Err(missing("no Google Agent Platform models could be verified"));
        }
        Ok(names)
    }

    async fn verify_model(&self, model: &'static str) -> Result<Option<&'static str>> {
        let request = Request::post(format!("{}/{model}:countTokens", self.publisher))
            .header("x-goog-api-key", self.key.clone())
            .header("content-type", "application/json")
            .body(Bytes::from_static(
                br#"{"contents":[{"role":"user","parts":[{"text":"Hi"}]}]}"#,
            ))?;
        let Ok(Ok(response)) =
            tokio::time::timeout(Duration::from_secs(4), self.http.send_streaming(request)).await
        else {
            return Ok(None);
        };
        match response.status() {
            http::StatusCode::UNAUTHORIZED => Err(crate::error::ApiError(
                connectrpc::ErrorCode::Unauthenticated,
                "provider rejected credentials",
            )
            .into()),
            http::StatusCode::FORBIDDEN => Err(crate::error::ApiError(
                connectrpc::ErrorCode::PermissionDenied,
                "provider denied access",
            )
            .into()),
            status if status.is_success() => {
                let Ok(Ok(bytes)) = tokio::time::timeout(
                    Duration::from_secs(4),
                    super::read_stream(response, 16 * 1024),
                )
                .await
                else {
                    return Ok(None);
                };
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                let valid = body
                    .get("totalTokens")
                    .and_then(serde_json::Value::as_u64)
                    .is_some();
                Ok(valid.then_some(model))
            }
            _ => Ok(None),
        }
    }
}

#[derive(Clone)]
struct PublisherHttp {
    http: http_client::DynHttpClient,
    publisher: String,
    key: HeaderValue,
}

impl PublisherHttp {
    fn route<T>(&self, mut request: Request<T>) -> Option<Request<T>> {
        if request.method() != Method::POST {
            return None;
        }
        let (model, verb) = request
            .uri()
            .path()
            .strip_prefix("/v1beta/models/")?
            .split_once(':')?;
        if !valid_model(model) {
            return None;
        }
        let suffix = match verb {
            "generateContent" => verb,
            "streamGenerateContent" => "streamGenerateContent?alt=sse",
            _ => return None,
        };
        *request.uri_mut() = format!("{}/{model}:{suffix}", self.publisher)
            .parse::<Uri>()
            .ok()?;
        request
            .headers_mut()
            .insert("x-goog-api-key", self.key.clone());
        Some(request)
    }
}

fn unsupported() -> http_client::Error {
    http_client::Error::permanent(std::io::Error::other(
        "unsupported Google Agent Platform operation",
    ))
}

impl HttpClientExt for PublisherHttp {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let sent = self.route(request).map(|request| self.http.send(request));
        async move { sent.ok_or_else(unsupported)?.await }
    }

    fn send_multipart(
        &self,
        _: Request<MultipartForm>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        std::future::ready(Err(unsupported()))
    }

    async fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> http_client::Result<StreamingResponse> {
        self.http
            .send_streaming(self.route(request).ok_or_else(unsupported)?)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn express_publisher_requires_the_google_endpoint_and_no_location() -> Result<()> {
        let mut connection = Connection {
            endpoint: ENDPOINT.into(),
            ..Default::default()
        };
        assert_eq!(
            publisher(&connection)?,
            format!("{ENDPOINT}/v1/publishers/google/models")
        );
        connection.options_json = r#"{"location":"eu"}"#.into();
        assert!(publisher(&connection).is_err());
        connection.options_json.clear();
        connection.endpoint = "https://other.example".into();
        assert!(publisher(&connection).is_err());
        Ok(())
    }

    #[test]
    fn publisher_routes_only_generate_content_and_sets_a_sensitive_key() -> Result<()> {
        let publisher = PublisherHttp {
            http: http_client::DynHttpClient::new(rig_reqwest::ReqwestClient::from(
                reqwest::Client::new(),
            )),
            publisher: publisher(&Connection {
                endpoint: ENDPOINT.into(),
                options_json: r#"{"project_id":"test-project","location":"asia-northeast1"}"#
                    .into(),
                ..Default::default()
            })?,
            key: {
                let mut key = HeaderValue::from_static("fixture");
                key.set_sensitive(true);
                key
            },
        };
        let request =
            Request::post("/v1beta/models/gemini-test:streamGenerateContent?alt=sse").body(())?;
        let routed = publisher.route(request).expect("Gemini generation route");
        assert_eq!(
            routed.uri().to_string(),
            "https://asia-northeast1-aiplatform.googleapis.com/v1/projects/test-project/locations/asia-northeast1/publishers/google/models/gemini-test:streamGenerateContent?alt=sse",
        );
        assert!(routed.headers()["x-goog-api-key"].is_sensitive());
        let other = Request::post("/v1beta/models/gemini-test:countTokens").body(())?;
        assert!(publisher.route(other).is_none());
        Ok(())
    }
}
