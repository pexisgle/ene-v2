//! The HTTP client of one model connection: it sends only to the connection's
//! own origin and attaches the stored credential the way its API expects.
use crate::local::{Endpoint, Lease};
use futures_util::Stream;
use http::{HeaderName, HeaderValue, Request, Response};
use rig_core::http_client::{
    self, BoxedStream, Bytes, HttpClientExt, LazyBody, MultipartForm, StreamingResponse,
};
use std::{
    pin::Pin,
    task::{Context, Poll},
};

#[derive(Clone)]
pub(crate) struct ConnectionHttp {
    origin: url::Origin,
    headers: Vec<(HeaderName, HeaderValue)>,
    transport: rig_reqwest::ReqwestClient,
    /// The local server this connection reaches, if it reaches one: every
    /// request holds it for as long as the request lasts, so its idle time to
    /// live only runs between requests.
    local: Option<Endpoint>,
}

/// The header an adapter's credential travels in.
fn credential_header(adapter: &str, credential: &str) -> anyhow::Result<(HeaderName, HeaderValue)> {
    let (name, value) = match adapter {
        "anthropic" => ("x-api-key", credential.to_owned()),
        "gemini" => ("x-goog-api-key", credential.to_owned()),
        _ => ("authorization", format!("Bearer {credential}")),
    };
    let mut value = HeaderValue::from_str(&value)?;
    value.set_sensitive(true);
    Ok((HeaderName::from_static(name), value))
}

impl ConnectionHttp {
    pub(crate) fn new(
        connection: &ene_rpc::Connection,
        endpoint: &url::Url,
        credential: Option<&str>,
        client: reqwest::Client,
    ) -> anyhow::Result<Self> {
        let mut headers = Vec::new();
        for (name, value) in &connection.headers {
            headers.push((
                HeaderName::try_from(name.as_str())?,
                HeaderValue::from_str(value)?,
            ));
        }
        if let Some(credential) = credential {
            headers.push(credential_header(&connection.adapter, credential)?);
        }
        Ok(Self {
            origin: endpoint.origin(),
            headers,
            transport: client.into(),
            local: None,
        })
    }

    /// Reaches `local`, the host's own server: every request to it holds the
    /// server until the request, or the stream that answers it, ends.
    pub(crate) fn serving(mut self, local: Option<Endpoint>) -> Self {
        self.local = local;
        self
    }

    /// The hold one request takes on the local server it reaches, if any.
    fn hold(&self) -> Option<Lease> {
        self.local.as_ref().map(Endpoint::hold)
    }

    /// Checks the request stays on the endpoint's origin and authenticates it;
    /// `None` means it left.
    fn prepare<T>(&self, mut request: Request<T>) -> Option<Request<T>> {
        let allowed = url::Url::parse(&request.uri().to_string())
            .is_ok_and(|url| url.origin() == self.origin);
        if !allowed {
            return None;
        }
        // Rig builds requests with a placeholder key; only this client
        // authenticates the request that is actually sent.
        for name in [
            "authorization",
            "proxy-authorization",
            "cookie",
            "x-api-key",
            "x-goog-api-key",
        ] {
            request.headers_mut().remove(name);
        }
        for (name, value) in &self.headers {
            request.headers_mut().insert(name.clone(), value.clone());
        }
        Some(request)
    }
}

fn left_endpoint() -> http_client::Error {
    http_client::Error::permanent(std::io::Error::other("request left the provider endpoint"))
}

/// `response` with the hold taken on its server carried by its body: the body
/// is read after the request returns, and the server stays held until it is.
fn held(response: Response<LazyBody>, lease: Option<Lease>) -> Response<LazyBody> {
    let Some(lease) = lease else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let body: LazyBody = Box::pin(async move {
        let _lease = lease;
        body.await
    });
    Response::from_parts(parts, body)
}

/// `response` with the hold taken on its server carried by its stream: an
/// answer that streams keeps the server held until its last chunk arrives.
fn streamed(response: StreamingResponse, lease: Option<Lease>) -> StreamingResponse {
    let Some(lease) = lease else {
        return response;
    };
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Box::pin(Held {
            body,
            _lease: lease,
        }),
    )
}

/// A server's streaming answer, which holds the server until it ends.
struct Held {
    body: BoxedStream,
    _lease: Lease,
}

impl Stream for Held {
    type Item = http_client::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().body).poll_next(cx)
    }
}

impl HttpClientExt for ConnectionHttp {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let prepared = self.prepare(request);
        let transport = self.transport.clone();
        let lease = self.hold();
        async move {
            let answer = transport.send(prepared.ok_or_else(left_endpoint)?).await?;
            Ok(held(answer, lease))
        }
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let prepared = self.prepare(request);
        let transport = self.transport.clone();
        let lease = self.hold();
        async move {
            let answer = transport
                .send_multipart(prepared.ok_or_else(left_endpoint)?)
                .await?;
            Ok(held(answer, lease))
        }
    }

    async fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> http_client::Result<StreamingResponse> {
        let lease = self.hold();
        let answer = self
            .transport
            .send_streaming(self.prepare(request).ok_or_else(left_endpoint)?)
            .await?;
        Ok(streamed(answer, lease))
    }
}
