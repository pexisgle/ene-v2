mod generation;
mod native;
mod routing;
mod token;
pub(crate) use native::PackageHttp;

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
use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ene_plugin::{
    Event, Failure, HttpRequest, Operation, ServiceRequest,
    provider::{AuthProfile, BrokerRouting},
};
use ene_rpc::{Connection, Plugin};
use futures_util::future::BoxFuture;
use http::{HeaderMap, HeaderName, HeaderValue};
use rig_core::http_client::Error as HttpError;
use serde_json::Value;
use sqlx::SqlitePool;
use std::sync::Arc;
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
        // Registration validated this package digest's auth profile and
        // headers, so only the connection's own endpoint is checked here.
        if let Err(reason) = routing::validate(&provider.routing, &endpoint) {
            return Err(denied(reason));
        }
        let credential = models.credential(&connection).await?;
        let mut headers = HeaderMap::new();
        for (name, value) in &provider.headers {
            headers.insert(
                HeaderName::from_bytes(name.as_bytes())?,
                HeaderValue::from_str(value)?,
            );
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
            exchange,
        });
        Ok(Self {
            llm: Arc::default(),
            db: models.db.clone(),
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
        let (mut instance, services) = self.load(cancel).await?;
        let (reply, events) = instance
            .invoke_collect(operation, services.clone(), cancel)
            .await?;
        Ok((reply, events, services))
    }

    pub(crate) async fn invoke_events(
        &self,
        operation: Operation,
        cancel: &CancellationToken,
        sender: mpsc::Sender<Event>,
    ) -> Result<(Value, Arc<ProviderServices>)> {
        let (mut instance, services) = self.load(cancel).await?;
        let reply = instance
            .invoke(operation, services.clone(), sender, cancel)
            .await?;
        Ok((reply, services))
    }

    /// Loads the entrypoint with services whose exchanges end with `cancel`.
    async fn load(&self, cancel: &CancellationToken) -> Result<(Instance, Arc<ProviderServices>)> {
        let instance = Instance::load(
            self.package.clone(),
            self.connection.entrypoint.clone(),
            cancel,
        )
        .await?;
        let services = Arc::new(ProviderServices {
            provider: self.clone(),
            broker: HttpBroker::new(Arc::new(self.clone()), cancel.child_token())?,
        });
        Ok((instance, services))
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

    /// Applies the host's routing to a request the plugin opened itself.
    ///
    /// A provider entrypoint sends its own `HttpOpen`, so that path is held to
    /// the same upstream list as a Rig request: whatever the plugin wrote into
    /// the body is replaced, never merged. A body that is not valid base64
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
}

struct Grant {
    endpoint: Url,
    headers: HeaderMap,
    exchange: Option<token::Exchange>,
}

impl Grant {
    fn allows(&self, url: &Url) -> bool {
        ene_core::net::safe_http_url(url)
            && url.origin() == self.endpoint.origin()
            && url
                .path()
                .strip_prefix(self.endpoint.path().trim_end_matches('/'))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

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

impl HttpGrants for PluginProvider {
    fn allows(&self, url: &Url) -> bool {
        self.grant.allows(url)
    }

    /// Runs the once-per-request current-state check before attaching the
    /// credential, so a request opened after the connection or package
    /// changed never carries a stale grant.
    fn authorize<'a>(&'a self, headers: &'a mut HeaderMap) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(async move {
            self.check_current().await?;
            self.grant.apply(headers).await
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
            let chunk = match request {
                ServiceRequest::Configuration => return Ok(self.provider.options.clone()),
                ServiceRequest::HttpWait { millis } => {
                    tokio::time::sleep(std::time::Duration::from_millis(u64::from(millis))).await;
                    return Ok(Value::Null);
                }
                // Authorizing the open runs the current-state check; reads of an
                // open reply need none.
                ServiceRequest::HttpOpen { request } => {
                    self.broker.open(self.provider.route(request)).await?
                }
                ServiceRequest::HttpRead { handle } => self.broker.read(&handle).await?,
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

fn plugin_error() -> HttpError {
    HttpError::permanent(std::io::Error::other("plugin exchange failed"))
}

#[test]
fn provider_grant_keeps_requests_under_the_configured_path() -> Result<()> {
    let grant = Grant {
        endpoint: Url::parse("https://example.org/v1/")?,
        headers: HeaderMap::new(),
        exchange: None,
    };
    for (path, allowed) in [
        ("/v1", true),
        ("/v1/audio", true),
        ("/v10", false),
        ("/v1-copy", false),
    ] {
        assert_eq!(grant.allows(&grant.endpoint.join(path)?), allowed);
    }
    Ok(())
}
