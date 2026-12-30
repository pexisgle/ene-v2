#![forbid(unsafe_code)]

//! Standard built-in cloud and compatible model provider Host plugin.
//!
//! One table of adapter descriptors ([`adapters`]) drives the whole plugin.
//! The plugin stores no conversation data and never writes an API key into
//! an error.

mod adapters;
mod client;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use ene_domain::id::PluginId;
use ene_domain::types::LocalizedText;
use ene_plugin_abi::descriptor::PluginDescriptor;
use ene_plugin_abi::host::{
    BoxFuture, HostPlugin, LanguageDeltaSink, ModelProvider, ProviderProbeResult,
};
use ene_plugin_abi::model::{
    EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse,
    ProviderConnectionConfig, ProviderError, ProviderModelInfo, SttRequest, SttResponse,
    TtsRequest, TtsResponse,
};

/// Maximum number of pooled provider connections kept alive at once.
const MAX_CACHED_CONNECTIONS: usize = 32;

/// Key identifying one reusable HTTP client and Rig provider configuration.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ConnectionKey {
    connection_id: String,
    adapter: String,
    endpoint: Option<String>,
    api_key: Option<String>,
    api_mode: Option<String>,
    path: Option<String>,
}

impl std::fmt::Debug for ConnectionKey {
    /// The key itself never appears, only whether one is set.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionKey")
            .field("connection_id", &self.connection_id)
            .field("adapter", &self.adapter)
            .field("endpoint", &self.endpoint)
            .field("api_key", &self.api_key.is_some())
            .field("api_mode", &self.api_mode)
            .field("path", &self.path)
            .finish()
    }
}

impl ConnectionKey {
    fn of(config: &ProviderConnectionConfig) -> Self {
        let setting = |name: &str| {
            config
                .settings
                .get(name)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        };
        Self {
            connection_id: config.connection_id.as_str().to_owned(),
            adapter: config.adapter.clone(),
            endpoint: config.endpoint.clone().or_else(|| setting("endpoint")),
            api_key: config.api_key.clone().or_else(|| setting("api_key")),
            api_mode: setting("api_mode"),
            path: setting("path"),
        }
    }
}

/// The standard built-in cloud & compatible API model provider plugin.
///
/// Pools `reqwest::Client` instances keyed by connection identity so TLS
/// sessions are reused across turns. Credentials stay in memory only for the
/// lifetime of the cached client and are dropped on shutdown.
#[derive(Debug, Default)]
pub struct CloudProvidersPlugin {
    cache: Mutex<BTreeMap<ConnectionKey, Arc<client::Connection>>>,
}

impl CloudProvidersPlugin {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_cache(&self) -> MutexGuard<'_, BTreeMap<ConnectionKey, Arc<client::Connection>>> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn connection(
        &self,
        config: &ProviderConnectionConfig,
    ) -> anyhow::Result<Arc<client::Connection>> {
        let key = ConnectionKey::of(config);
        if let Some(existing) = self.lock_cache().get(&key).cloned() {
            return Ok(existing);
        }
        let created = Arc::new(client::Connection::new(config)?);
        let mut cache = self.lock_cache();
        if cache.len() >= MAX_CACHED_CONNECTIONS {
            cache.pop_first();
        }
        cache.insert(key, created.clone());
        Ok(created)
    }

    /// Runs one provider call on the connection `config` resolves to.
    fn with_conn<T: Send + 'static>(
        &self,
        config: &ProviderConnectionConfig,
        call: impl FnOnce(Arc<client::Connection>) -> BoxFuture<'static, Result<T, ProviderError>>
        + Send
        + 'static,
    ) -> BoxFuture<'_, Result<T, ProviderError>> {
        let conn = self.connection(config);
        Box::pin(async move { call(conn?).await })
    }
}

impl HostPlugin for CloudProvidersPlugin {
    fn descriptor(&self) -> PluginDescriptor {
        let mut descriptor = PluginDescriptor::new(
            PluginId::from("ene.providers"),
            LocalizedText::Plain("プロバイダー".to_owned()),
            env!("CARGO_PKG_VERSION"),
            LocalizedText::Plain("標準のクラウド／互換 API モデルプロバイダー".to_owned()),
        );
        descriptor.providers = adapters::all_providers();
        descriptor.stores_conversation_data = false;
        descriptor
    }

    fn model_provider(&self) -> Option<&dyn ModelProvider> {
        Some(self)
    }

    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        self.lock_cache().clear();
        Box::pin(async { Ok(()) })
    }
}

impl ModelProvider for CloudProvidersPlugin {
    fn list_models(
        &self,
        connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, Result<Vec<ProviderModelInfo>, ProviderError>> {
        self.with_conn(connection, |c| {
            Box::pin(async move { client::list_models(&c).await })
        })
    }

    fn language(
        &self,
        connection: &ProviderConnectionConfig,
        request: LanguageRequest,
        sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, Result<LanguageResponse, ProviderError>> {
        self.with_conn(connection, move |conn| {
            Box::pin(async move { client::language(&conn, request, sink).await })
        })
    }

    fn embedding(
        &self,
        connection: &ProviderConnectionConfig,
        request: EmbeddingRequest,
    ) -> BoxFuture<'_, Result<EmbeddingResponse, ProviderError>> {
        self.with_conn(connection, move |conn| {
            Box::pin(async move { client::embedding(&conn, request).await })
        })
    }

    fn stt(
        &self,
        connection: &ProviderConnectionConfig,
        request: SttRequest,
    ) -> BoxFuture<'_, Result<SttResponse, ProviderError>> {
        self.with_conn(connection, move |c| {
            Box::pin(async move { client::stt(&c, request).await })
        })
    }

    fn tts(
        &self,
        connection: &ProviderConnectionConfig,
        request: TtsRequest,
    ) -> BoxFuture<'_, Result<TtsResponse, ProviderError>> {
        self.with_conn(connection, move |c| {
            Box::pin(async move { client::tts(&c, request).await })
        })
    }

    fn probe(
        &self,
        connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, Result<ProviderProbeResult, ProviderError>> {
        self.with_conn(connection, |c| {
            Box::pin(async move { Ok(client::probe(&c).await) })
        })
    }
}
