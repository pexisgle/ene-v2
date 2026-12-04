mod generation;
mod native;
mod routing;
mod token;
pub(crate) use native::PackageHttp;
mod stream;

use crate::plugins::services::state_unavailable;
use crate::{
    error::{denied, invalid},
    model::Models,
    plugins::runtime::{
        Package,
        instance::{Instance, Services},
        service::{HttpBroker, HttpGrants},
    },
    store,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ene_plugin::{
    Event, Failure, HttpRequest, Operation, ServiceRequest,
    provider::{AuthProfile, BrokerRouting},
};
use ene_rpc::{Connection, Plugin};
use futures_util::future::BoxFuture;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use rig_core::http_client::{
    Bytes, Error as HttpError, HttpClientExt, LazyBody, MultipartForm, Request, Response,
    StreamingResponse,
};
use serde_json::Value;
use sqlx::SqlitePool;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;

#[derive(Clone)]
pub(crate) struct PluginProvider {
    llm: Arc<tokio::sync::OnceCell<ene_plugin::LlmCapabilities>>,
    db: SqlitePool,
    package: Package,
    plugin: Plugin,
    connection: Connection,
    grant: Arc<Grant>,
    routing: BrokerRouting,
    pub(crate) extension: ene_plugin::Extension,
    pub options: Value,
}

impl PluginProvider {
    pub(super) async fn check_current(&self) -> Result<(), Failure> {
        let mut db = self.db.acquire().await.map_err(state_unavailable)?;
        let connection: Option<Connection> = store::get(&mut db, "connection", &self.connection.id)
            .await
            .map_err(state_unavailable)?;
        let plugin: Option<Plugin> = store::get(&mut db, "plugin", &self.plugin.id)
            .await
            .map_err(state_unavailable)?;
        if !connection.is_some_and(|selected| {
            selected.enabled && selected.revision == self.connection.revision
        }) || !plugin
            .is_some_and(|plugin| plugin.enabled && plugin.revision == self.plugin.revision)
        {
            return Err(Failure::new("provider_changed"));
        }
        Ok(())
    }

    pub(crate) fn endpoint(&self) -> &str {
        self.grant.endpoint.as_str().trim_end_matches('/')
    }

    pub(crate) fn package_revision(&self) -> &str {
        &self.package.revision
    }

    pub(crate) async fn bind(
        db: SqlitePool,
        models: &Models,
        connection: Connection,
        resolved: crate::plugins::catalog::ResolvedProvider,
        endpoint: Url,
    ) -> Result<Self> {
        let crate::plugins::catalog::ResolvedProvider {
            plugin,
            package,
            provider,
            extension,
            ..
        } = resolved;
        crate::plugins::catalog::validate_auth(&provider)?;
        let has_secret = connection.credential_configured || connection.credential_env.is_some();
        if has_secret
            && connection.provider_auth_identity
                != crate::plugins::catalog::auth_identity(&provider)?
        {
            return Err(denied("provider credential permissions changed"));
        }
        if let Err(reason) = routing::validate(&provider.routing, &endpoint) {
            return Err(denied(reason));
        }
        let credential = models.credential(&connection).await?;
        let mut headers = HeaderMap::new();
        for (name, value) in &provider.headers {
            let name = HeaderName::from_bytes(name.as_bytes())?;
            if is_host_owned(name.as_str()) {
                return Err(invalid("plugin contains a protected HTTP header"));
            }
            headers.insert(name, HeaderValue::from_str(value)?);
        }
        let mut exchange = None;
        match (&provider.auth, credential) {
            (AuthProfile::Bearer, Some(secret)) => {
                let mut value = HeaderValue::from_str(&format!("Bearer {secret}"))?;
                value.set_sensitive(true);
                headers.insert(http::header::AUTHORIZATION, value);
            }
            (AuthProfile::Header { name }, Some(secret)) => {
                let mut value = HeaderValue::from_str(&secret)?;
                value.set_sensitive(true);
                headers.insert(HeaderName::from_bytes(name.as_bytes())?, value);
            }
            (
                AuthProfile::TokenExchange {
                    token_endpoint,
                    credential_field,
                    parameters,
                    access_token_pointer,
                },
                Some(secret),
            ) => {
                exchange = Some(token::Exchange::new(
                    models.http.clone(),
                    token_endpoint,
                    credential_field,
                    parameters,
                    access_token_pointer.as_deref(),
                    &secret,
                )?);
            }
            (AuthProfile::TokenExchange { .. }, None) => {
                return Err(invalid("token exchange requires a credential"));
            }
            (AuthProfile::Query { .. }, _) => {
                return Err(invalid("query credentials are unsupported"));
            }
            _ => {}
        }
        let mut options = provider.options.as_object().cloned().unwrap_or_default();
        if !connection.options_json.is_empty() {
            options.extend(serde_json::from_str::<serde_json::Map<String, Value>>(
                &connection.options_json,
            )?);
        }
        let routing = provider.routing.clone();
        let grant = Arc::new(Grant {
            endpoint,
            headers,
            provider: provider.id.clone(),
            exchange,
        });
        Ok(Self {
            llm: Arc::default(),
            db,
            package,
            plugin,
            connection,
            grant,
            routing,
            extension,
            options: options.into(),
        })
    }

    pub(crate) async fn invoke(
        &self,
        operation: Operation,
        cancel: &CancellationToken,
    ) -> Result<(Value, Vec<Event>, Arc<ProviderServices>)> {
        let (sender, mut receiver) = mpsc::channel(32);
        let result = self.invoke_events(operation, cancel, sender);
        let collect = async {
            let mut events = Vec::new();
            while let Some(event) = receiver.recv().await {
                events.push(event);
            }
            events
        };
        let (result, events) = tokio::join!(result, collect);
        let (reply, services) = result?;
        Ok((reply, events, services))
    }

    pub(crate) async fn invoke_events(
        &self,
        operation: Operation,
        cancel: &CancellationToken,
        sender: mpsc::Sender<Event>,
    ) -> Result<(Value, Arc<ProviderServices>)> {
        let mut instance = Instance::load(
            self.package.clone(),
            self.connection.entrypoint.clone(),
            cancel,
        )
        .await?;
        let services = Arc::new(ProviderServices {
            provider: self.clone(),
            broker: HttpBroker::with_lifetime(Arc::new(self.clone()), None, cancel.child_token())?,
        });
        let reply = instance
            .invoke(operation, services.clone(), sender, cancel)
            .await?;
        Ok((reply, services))
    }

    pub(crate) async fn voices(&self) -> Result<Vec<String>> {
        let cancel = CancellationToken::new();
        let _cancel = cancel.clone().drop_guard();
        let (reply, _, _) = self
            .invoke(
                Operation::ListVoices {
                    endpoint: self.endpoint().to_owned(),
                    options: self.options.clone(),
                },
                &cancel,
            )
            .await?;
        let voices: Vec<ene_plugin::Model> = serde_json::from_value(reply)?;
        ensure!(voices.len() <= 32_768, "plugin returned too many voices");
        Ok(voices.into_iter().map(|voice| voice.id).collect())
    }

    pub(crate) async fn models(&self) -> Result<Vec<String>> {
        let cancel = CancellationToken::new();
        let _cancel = cancel.clone().drop_guard();
        if matches!(
            self.extension,
            ene_plugin::Extension::Embedding | ene_plugin::Extension::Stt
        ) {
            let (reply, _, _) = self
                .invoke(
                    Operation::ListProviderModels {
                        extension: self.extension,
                        endpoint: self.endpoint().into(),
                        options: self.options.clone(),
                    },
                    &cancel,
                )
                .await?;
            let models: Vec<ene_plugin::Model> = serde_json::from_value(reply)?;
            ensure!(models.len() <= 32_768, "plugin returned too many models");
            return Ok(models.into_iter().map(|model| model.id).collect());
        }
        let (_, events, _) = self
            .invoke(
                Operation::ListModels {
                    endpoint: self.endpoint().to_owned(),
                    options: self.options.clone(),
                },
                &cancel,
            )
            .await?;
        Ok(events
            .into_iter()
            .flat_map(|event| match event {
                Event::Models { models } => models,
                _ => Vec::new(),
            })
            .map(|model| model.id)
            .collect())
    }

    fn build_http_request(&self, request: Request<Bytes>, stream: bool) -> Result<HttpRequest> {
        let (parts, bytes) = request.into_parts();
        let url = if parts.uri.scheme().is_some() {
            parts.uri.to_string()
        } else {
            self.grant
                .endpoint
                .join(parts.uri.path_and_query().map_or("/", |path| path.as_str()))?
                .to_string()
        };
        let headers = parts
            .headers
            .iter()
            .filter(|(key, _)| {
                !is_host_owned(key.as_str()) && !self.grant.headers.contains_key(*key)
            })
            .filter_map(|(key, value)| Some((key.as_str().into(), value.to_str().ok()?.into())))
            .collect::<BTreeMap<_, _>>();
        // The upstream restriction is written after the plugin built the body,
        // so a plugin cannot widen its own routing.
        let bytes = routing::apply(&self.routing, bytes);
        Ok(HttpRequest {
            method: parts.method.as_str().into(),
            url,
            headers,
            body_base64: Some(STANDARD.encode(bytes)),
            stream,
        })
    }

    /// Applies the host's routing to a request the plugin opened itself.
    ///
    /// A provider entrypoint can send its own `HttpOpen`, so that path is held
    /// to the same upstream list as the buffered one: whatever the plugin wrote
    /// into the body is replaced, never merged. A body that is not valid base64
    /// is left for the broker to refuse.
    fn route(&self, mut request: HttpRequest) -> HttpRequest {
        let Some(body) = request
            .body_base64
            .as_deref()
            .and_then(|encoded| STANDARD.decode(encoded).ok())
        else {
            return request;
        };
        request.body_base64 = Some(STANDARD.encode(routing::apply(&self.routing, body.into())));
        request
    }

    async fn exchange(&self, request: Request<Bytes>) -> Result<(StatusCode, HeaderMap, Bytes)> {
        let http_request = self.build_http_request(request, false)?;
        let cancel = CancellationToken::new();
        let _cancel = cancel.clone().drop_guard();
        let (_, events, _) = self
            .invoke(
                Operation::GenerateHttp {
                    request: http_request,
                },
                &cancel,
            )
            .await?;
        let mut status = None;
        let mut headers = HeaderMap::new();
        let mut body = Vec::new();
        let mut finished = false;
        for event in events {
            let Event::Http { chunk } = event else {
                anyhow::bail!("invalid plugin response");
            };
            ensure!(!finished, "unexpected response after terminal chunk");
            if status.is_none() {
                status = Some(StatusCode::from_u16(chunk.status)?);
                headers = response_headers(chunk.headers)?;
            }
            body.extend(STANDARD.decode(chunk.data_base64)?);
            ensure!(body.len() <= 16 * 1024 * 1024, "plugin response too large");
            finished = chunk.done;
        }
        ensure!(finished, "plugin response did not finish");
        Ok((
            status.context("missing plugin status")?,
            headers,
            Bytes::from(body),
        ))
    }
}

struct Grant {
    endpoint: Url,
    headers: HeaderMap,
    exchange: Option<token::Exchange>,
    provider: String,
}

impl Grant {
    async fn apply(&self, headers: &mut HeaderMap) -> Result<(), Failure> {
        headers.extend(self.headers.clone());
        if let Some(exchange) = &self.exchange {
            let value = exchange
                .header()
                .await
                .map_err(|_| Failure::new("token_exchange_failed"))?;
            headers.insert(http::header::AUTHORIZATION, value);
        }
        Ok(())
    }
}

impl HttpGrants for Grant {
    fn allows(&self, provider: &str, url: &Url) -> bool {
        provider == self.provider
            && ene_core::net::safe_http_url(url)
            && url.origin() == self.endpoint.origin()
            && url
                .path()
                .strip_prefix(self.endpoint.path().trim_end_matches('/'))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    fn authorize_async<'a>(
        &'a self,
        provider: &'a str,
        headers: &'a mut HeaderMap,
    ) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(async move {
            if provider != self.provider {
                return Err(Failure::new("wrong_provider"));
            }
            self.apply(headers).await
        })
    }
}

impl HttpGrants for PluginProvider {
    fn allows(&self, provider: &str, url: &Url) -> bool {
        self.grant.allows(provider, url)
    }

    fn authorize_async<'a>(
        &'a self,
        provider: &'a str,
        headers: &'a mut HeaderMap,
    ) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(async move {
            self.check_current().await?;
            self.grant.authorize_async(provider, headers).await
        })
    }
}

pub(crate) struct ProviderServices {
    provider: PluginProvider,
    broker: HttpBroker,
}

impl ProviderServices {
    pub(crate) async fn read_audio(&self, handle: &str) -> Result<ene_plugin::HttpChunk, Failure> {
        self.check().await?;
        self.broker.read(handle).await
    }
}

impl Services for ProviderServices {
    fn check(&self) -> BoxFuture<'_, Result<(), Failure>> {
        Box::pin(async move { self.broker.check() })
    }

    fn handle(&self, request: ServiceRequest) -> BoxFuture<'_, Result<Value, Failure>> {
        Box::pin(async move {
            self.check().await?;
            let chunk = match request {
                ServiceRequest::Configuration => return Ok(self.provider.options.clone()),
                ServiceRequest::HttpWait { millis } => {
                    tokio::time::sleep(std::time::Duration::from_millis(u64::from(millis))).await;
                    return Ok(Value::Null);
                }
                ServiceRequest::HttpOpen { request } => {
                    // A request opened after the connection or package changed
                    // would carry a stale grant; reads of an open one need no check.
                    self.provider.check_current().await?;
                    self.broker
                        .open(&self.provider.grant.provider, self.provider.route(request))
                        .await?
                }
                ServiceRequest::HttpRead { handle } | ServiceRequest::AudioRead { handle } => {
                    self.broker.read(&handle).await?
                }
                ServiceRequest::HttpClose { handle } => {
                    self.broker.close(&handle)?;
                    return Ok(Value::Null);
                }
                _ => return Err(Failure::new("service_denied")),
            };
            serde_json::to_value(chunk).map_err(|_| Failure::new("invalid_response"))
        })
    }
}

impl HttpClientExt for PluginProvider {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl std::future::Future<Output = Result<Response<LazyBody>, HttpError>> + Send + 'static
    {
        let provider = self.clone();
        async move {
            let (status, headers, body) = provider
                .exchange(request)
                .await
                .map_err(|_| plugin_error())?;
            let mut response = Response::new(Box::pin(async move { Ok(body) }) as LazyBody);
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            Ok(response)
        }
    }

    fn send_multipart(
        &self,
        _: Request<MultipartForm>,
    ) -> impl std::future::Future<Output = Result<Response<LazyBody>, HttpError>> + Send + 'static
    {
        std::future::ready(Err(plugin_error()))
    }

    async fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> Result<StreamingResponse, HttpError> {
        let (status, headers, stream) = self
            .exchange_streaming(request)
            .await
            .map_err(|_| plugin_error())?;
        let mut response = Response::new(stream);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        Ok(response)
    }
}

/// Whether the host owns `name`, whatever case the plugin wrote it in.
///
/// A plugin names headers in its own casing, so the comparison is
/// case-insensitive rather than relying on the name having been normalized.
pub(in crate::plugins) fn is_host_owned(name: &str) -> bool {
    [
        "host",
        "authorization",
        "proxy-authorization",
        "cookie",
        "content-length",
    ]
    .iter()
    .any(|owned| name.eq_ignore_ascii_case(owned))
}

/// Whether a reply header must not reach the caller.
fn is_protected_reply(name: &HeaderName) -> bool {
    is_host_owned(name.as_str())
        || ["set-cookie", "transfer-encoding"]
            .iter()
            .any(|protected| name.as_str().eq_ignore_ascii_case(protected))
}

fn response_headers(raw: BTreeMap<String, String>) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (name, value) in raw {
        let name = HeaderName::from_bytes(name.as_bytes())?;
        if is_protected_reply(&name) {
            continue;
        }
        headers.insert(name, HeaderValue::from_str(&value)?);
    }
    Ok(headers)
}

fn plugin_error() -> HttpError {
    HttpError::permanent(std::io::Error::other("plugin exchange failed"))
}

#[test]
fn provider_grant_keeps_requests_under_the_configured_path() -> Result<()> {
    let grant = Grant {
        endpoint: Url::parse("https://example.org/v1/")?,
        headers: HeaderMap::new(),
        provider: "fixture".into(),
        exchange: None,
    };
    for (path, allowed) in [
        ("/v1", true),
        ("/v1/audio", true),
        ("/v10", false),
        ("/v1-copy", false),
    ] {
        assert_eq!(
            grant.allows("fixture", &grant.endpoint.join(path)?),
            allowed
        );
    }
    Ok(())
}
