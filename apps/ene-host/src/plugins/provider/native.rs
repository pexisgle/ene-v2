//! A Rig adapter selected by a package sends through the same receiver and credential grant as Wasm.
use super::{HttpGrants, PluginProvider, plugin_error, routing};
use http::{Request, Response};
use rig_core::http_client::{
    self, Bytes, HttpClientExt, LazyBody, MultipartForm, StreamingResponse,
};

#[derive(Clone)]
pub(crate) struct PackageHttp {
    pub(super) provider: PluginProvider,
    transport: rig_reqwest::ReqwestClient,
}

impl PackageHttp {
    pub(crate) fn new(provider: PluginProvider, client: reqwest::Client) -> Self {
        Self {
            provider,
            transport: client.into(),
        }
    }

    async fn prepare<T>(&self, mut request: Request<T>) -> Result<Request<T>, ene_plugin::Failure> {
        let url = url::Url::parse(&request.uri().to_string())
            .map_err(|_| ene_plugin::Failure::new("invalid_url"))?;
        let grant = &self.provider.grant;
        if !grant.allows(&grant.provider, &url) {
            return Err(ene_plugin::Failure::new("destination_denied"));
        }
        // Rig uses a placeholder key to build native wire requests. Only this host
        // grant supplies authentication on the actual network request.
        for name in [
            "authorization",
            "proxy-authorization",
            "cookie",
            "host",
            "x-api-key",
            "x-goog-api-key",
        ] {
            request.headers_mut().remove(name);
        }
        self.provider
            .authorize_async(&grant.provider, request.headers_mut())
            .await?;
        Ok(request)
    }

    fn verified(&self, response: Response<LazyBody>) -> Response<LazyBody> {
        let provider = self.provider.clone();
        response.map(move |body| {
            Box::pin(async move {
                let bytes = body.await?;
                provider.check_current().await.map_err(|_| plugin_error())?;
                Ok(bytes)
            }) as LazyBody
        })
    }

    fn route(&self, mut request: Request<Bytes>) -> Request<Bytes> {
        *request.body_mut() =
            routing::apply(&self.provider.routing, std::mem::take(request.body_mut()));
        request
    }
}

impl HttpClientExt for PackageHttp {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let this = self.clone();
        async move {
            this.transport
                .send(
                    this.prepare(this.route(request))
                        .await
                        .map_err(|_| plugin_error())?,
                )
                .await
                .map(|response| this.verified(response))
        }
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let this = self.clone();
        async move {
            this.transport
                .send_multipart(this.prepare(request).await.map_err(|_| plugin_error())?)
                .await
                .map(|response| this.verified(response))
        }
    }

    async fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> http_client::Result<StreamingResponse> {
        use futures_util::StreamExt as _;
        let response = self
            .transport
            .send_streaming(
                self.prepare(self.route(request))
                    .await
                    .map_err(|_| plugin_error())?,
            )
            .await?;
        let provider = self.provider.clone();
        Ok(response.map(move |mut body| {
            Box::pin(async_stream::try_stream! {
                while let Some(chunk) = body.next().await {
                    provider.check_current().await.map_err(|_| plugin_error())?;
                    yield chunk?;
                }
                provider.check_current().await.map_err(|_| plugin_error())?;
            }) as rig_core::http_client::BoxedStream
        }))
    }
}
