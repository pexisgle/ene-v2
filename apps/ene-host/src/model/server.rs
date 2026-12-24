//! The server one connection reaches: its address, and a client that sends
//! nowhere else and signs every request.

use super::{adapters::Adapter, provider_error};
use crate::{
    error::status_error,
    local::{Endpoint, Lease},
};
use anyhow::{Result, ensure};
use futures_util::StreamExt as _;
use http::{HeaderName, HeaderValue, Request, Response};
use reqwest_websocket::{Upgrade as _, WebSocket};
use rig_core::http_client::{
    self, Bytes, DynHttpClient, HttpClientExt, LazyBody, MultipartForm, StreamingResponse,
};

/// The server one connection reaches: its base address, and a client that sends
/// nowhere else and signs every request.
#[derive(Clone)]
pub(crate) struct Server {
    /// The address every request of this connection starts at, without its
    /// trailing slash.
    base: String,
    signing: Signing,
}

impl Server {
    /// The server `base` reaches. Every request carries `key` in the header
    /// `adapter` names, and holds `serving` while one of the host's own engines
    /// answers.
    pub(crate) fn new(
        adapter: Adapter,
        base: &str,
        key: Option<&str>,
        client: reqwest::Client,
        serving: Option<Endpoint>,
    ) -> Result<Self> {
        let base = base.trim_end_matches('/').to_owned();
        let signing = Signing {
            origin: url::Url::parse(&base)?.origin(),
            credential: key.map(|key| credential(adapter, key)).transpose()?,
            transport: client.clone().into(),
            client,
            local: serving,
        };
        Ok(Self { base, signing })
    }

    /// The address its paths hang off.
    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    /// The client every request of this server travels on.
    pub(crate) fn client(&self) -> DynHttpClient {
        DynHttpClient::new(self.signing.clone())
    }

    /// Sends a request of a route Rig does not speak. A refusal reads like any
    /// other provider's, so nothing the server said reaches an error.
    pub(crate) async fn send(&self, request: Request<Bytes>) -> Result<StreamingResponse> {
        self.client()
            .send_streaming(request)
            .await
            .map_err(provider_error)
    }

    /// Sends such a request and reads an answer of at most `limit` bytes.
    pub(crate) async fn fetch(&self, request: Request<Bytes>, limit: usize) -> Result<Vec<u8>> {
        read_stream(self.send(request).await?, limit).await
    }

    /// Opens a WebSocket at `path`, signed as every request is.
    pub(crate) async fn socket(&self, path: &str) -> Result<WebSocket> {
        let mut request = self.signing.client.get(format!("{}{path}", self.base));
        if let Some((name, value)) = &self.signing.credential {
            request = request.header(name, value);
        }
        let answer = request.upgrade().send().await;
        let answer = answer.map_err(|_| status_error(None))?;
        let status = answer.status();
        let opened = answer.into_websocket().await;
        Ok(opened.map_err(|_| status_error(Some(status)))?)
    }
}

/// The answer of one request, read whole, up to `limit` bytes.
async fn read_stream(response: StreamingResponse, limit: usize) -> Result<Vec<u8>> {
    let mut stream = response.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| anyhow::anyhow!("response body could not be read"))?;
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "response body exceeds limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// The transport a server's requests travel on: one origin, and the header that
/// authenticates them.
#[derive(Clone)]
struct Signing {
    origin: url::Origin,
    credential: Option<(HeaderName, HeaderValue)>,
    client: reqwest::Client,
    /// The same client as Rig sends through it.
    transport: rig_reqwest::ReqwestClient,
    /// The local server this connection reaches, if it reaches one: every request
    /// holds it, so its idle time to live only runs between requests.
    local: Option<Endpoint>,
}

/// The header an adapter's key travels in.
fn credential(adapter: Adapter, key: &str) -> Result<(HeaderName, HeaderValue)> {
    let (name, value) = match adapter.key_header {
        Some(name) => (name, key.to_owned()),
        None => ("authorization", format!("Bearer {key}")),
    };
    let mut value = HeaderValue::from_str(&value)?;
    value.set_sensitive(true);
    Ok((HeaderName::from_static(name), value))
}

/// An answer that keeps its server running until its body is read.
fn holding(
    answer: http_client::Result<Response<LazyBody>>,
    held: Option<Lease>,
) -> http_client::Result<Response<LazyBody>> {
    let (parts, body) = answer?.into_parts();
    let body: LazyBody = Box::pin(async move {
        let _held = held;
        body.await
    });
    Ok(Response::from_parts(parts, body))
}

impl Signing {
    fn hold(&self) -> Option<Lease> {
        self.local.as_ref().and_then(Endpoint::hold)
    }

    /// The request as this client sends it: on the endpoint's origin and
    /// authenticated, or the error of one that left.
    fn prepared<T>(&self, mut request: Request<T>) -> http_client::Result<Request<T>> {
        let allowed = url::Url::parse(&request.uri().to_string())
            .is_ok_and(|url| url.origin() == self.origin);
        if !allowed {
            return Err(left_endpoint());
        }
        // Rig builds requests with a placeholder key; only this client authenticates
        // the request that is actually sent.
        for name in [
            "authorization",
            "proxy-authorization",
            "cookie",
            "x-api-key",
            "x-goog-api-key",
        ] {
            request.headers_mut().remove(name);
        }
        if let Some((name, value)) = &self.credential {
            request.headers_mut().insert(name.clone(), value.clone());
        }
        Ok(request)
    }
}

fn left_endpoint() -> http_client::Error {
    http_client::Error::permanent(std::io::Error::other("request left the provider endpoint"))
}

impl HttpClientExt for Signing {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let transport = self.transport.clone();
        let held = self.hold();
        let prepared = self.prepared(request);
        async move { holding(transport.send(prepared?).await, held) }
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let transport = self.transport.clone();
        let held = self.hold();
        let prepared = self.prepared(request);
        async move { holding(transport.send_multipart(prepared?).await, held) }
    }

    async fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> http_client::Result<StreamingResponse> {
        let held = self.hold();
        let (parts, body) = self
            .transport
            .send_streaming(self.prepared(request)?)
            .await?
            .into_parts();
        let body = body.inspect(move |_| {
            let _held = &held;
        });
        Ok(Response::from_parts(parts, Box::pin(body)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::adapters::COMPATIBLE, testing::serve};
    use axum::{Router, http::HeaderMap, routing::get};
    use http::header::AUTHORIZATION;
    use parking_lot::Mutex;
    use std::sync::Arc;

    /// The key a connection keeps signs the request that is sent, whatever key
    /// the caller built it with, and a request for another origin never leaves.
    #[tokio::test]
    async fn every_request_is_signed_with_the_connections_key() -> Result<()> {
        let signed = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&signed);
        let models = get(async move |headers: HeaderMap| {
            record.lock().push(headers[AUTHORIZATION].clone());
        });
        let (_serving, base) = serve(Router::new().route("/v1/models", models)).await?;
        let endpoint = format!("{base}/v1");
        let client = crate::net::client_builder().build()?;
        let key = Some("sk-the-key");
        let server = Server::new(COMPATIBLE, &format!("{endpoint}/"), key, client, None)?;
        assert_eq!(server.base(), endpoint);
        let request = |url: String| {
            http::Request::get(url)
                .header(AUTHORIZATION, "Bearer placeholder")
                .body(Bytes::new())
        };
        let own = request(format!("{endpoint}/models"))?;
        server.fetch(own, 1024).await?;
        let other = request("http://elsewhere.example/v1/models".into())?;
        assert!(server.fetch(other, 1024).await.is_err());
        assert_eq!(*signed.lock(), ["Bearer sk-the-key"]);
        Ok(())
    }
}
