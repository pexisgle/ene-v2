#![forbid(unsafe_code)]

//! Standard built-in cloud and compatible model provider Host plugin.
//!
//! One table of adapter descriptors ([`adapters`]) drives the whole plugin:
//! the `providers` the descriptor declares, and the connection each call
//! resolves through ([`client`]). The plugin stores no conversation data and
//! never writes an API key into an error.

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
/// sessions and HTTP/2 streams are reused across turns and TTS segments.
/// Credentials stay in memory only for the lifetime of the cached client and
/// are dropped on shutdown.
#[derive(Debug, Default)]
pub struct CloudProvidersPlugin {
    cache: Mutex<BTreeMap<ConnectionKey, Arc<client::Connection>>>,
}

impl CloudProvidersPlugin {
    /// Creates a provider plugin with an empty connection pool.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_cache(&self) -> MutexGuard<'_, BTreeMap<ConnectionKey, Arc<client::Connection>>> {
        match self.cache.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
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
        if cache.len() >= MAX_CACHED_CONNECTIONS
            && let Some(oldest) = cache.keys().next().cloned()
        {
            cache.remove(&oldest);
        }
        cache.insert(key, created.clone());
        Ok(created)
    }

    /// Number of pooled connections currently cached (for diagnostics and tests).
    pub fn cached_connection_count(&self) -> usize {
        self.lock_cache().len()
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
        let conn = self.connection(connection);
        Box::pin(async move {
            let conn = conn?;
            client::list_models(&conn).await
        })
    }

    fn language(
        &self,
        connection: &ProviderConnectionConfig,
        request: LanguageRequest,
        sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, Result<LanguageResponse, ProviderError>> {
        let conn = self.connection(connection);
        Box::pin(async move {
            let conn = conn?;
            client::language(&conn, request, sink).await
        })
    }

    fn embedding(
        &self,
        connection: &ProviderConnectionConfig,
        request: EmbeddingRequest,
    ) -> BoxFuture<'_, Result<EmbeddingResponse, ProviderError>> {
        let conn = self.connection(connection);
        Box::pin(async move {
            let conn = conn?;
            client::embedding(&conn, request).await
        })
    }

    fn stt(
        &self,
        connection: &ProviderConnectionConfig,
        request: SttRequest,
    ) -> BoxFuture<'_, Result<SttResponse, ProviderError>> {
        let conn = self.connection(connection);
        Box::pin(async move {
            let conn = conn?;
            client::stt(&conn, request).await
        })
    }

    fn tts(
        &self,
        connection: &ProviderConnectionConfig,
        request: TtsRequest,
    ) -> BoxFuture<'_, Result<TtsResponse, ProviderError>> {
        let conn = self.connection(connection);
        Box::pin(async move {
            let conn = conn?;
            client::tts(&conn, request).await
        })
    }

    fn probe(
        &self,
        connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, Result<ProviderProbeResult, ProviderError>> {
        let conn = self.connection(connection);
        Box::pin(async move {
            let conn = conn?;
            Ok(client::probe(&conn).await)
        })
    }
}
