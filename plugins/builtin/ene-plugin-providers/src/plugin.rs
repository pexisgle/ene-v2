//! The plugin itself: `CloudProvidersPlugin`, the factory that starts one
//! `CloudProvidersSession` per enable, and the session's connection pool and
//! [`ModelProvider`] impl that delegate each call to [`client`].

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use ene_domain::id::PluginId;
use ene_domain::types::LocalizedText;
use ene_plugin_abi::descriptor::PluginDescriptor;
use ene_plugin_abi::host::{
    BinaryReceiver, DeltaSender, HostContext, HostPlugin, MAX_AUDIO_BYTES, ModelProvider,
    ProviderProbeResult, ProviderRpcError, RpcError, SessionExports, recv_bytes, send_bytes,
};
use ene_plugin_abi::model::{
    EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse,
    ProviderConnectionConfig, ProviderError, ProviderModelInfo, SttMeta, SttResponse, TtsAudio,
    TtsRequest,
};
use serde_json::{Map, Value};

use crate::{adapters, client};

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
/// The factory declares the provider types and starts one session per enable;
/// the pooled HTTP clients and their credentials live in the session, so
/// dropping the session drops them cleanly.
#[derive(Debug, Default)]
pub struct CloudProvidersPlugin;

impl CloudProvidersPlugin {
    pub fn new() -> Self {
        Self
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

    fn start(
        &self,
        _context: HostContext,
        _settings: Map<String, Value>,
    ) -> impl std::future::Future<Output = Result<SessionExports, RpcError>> + Send {
        std::future::ready(Ok(
            SessionExports::new().model_provider(Arc::new(CloudProvidersSession::new()))
        ))
    }
}

/// One started session: the pool of provider connections this enable keeps
/// alive. Every call carries its own connection, so the session holds no host
/// context, and dropping it drops the pooled clients and their credentials.
#[derive(Debug, Default)]
pub struct CloudProvidersSession {
    cache: Mutex<BTreeMap<ConnectionKey, Arc<client::Connection>>>,
}

impl CloudProvidersSession {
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
    ) -> Result<Arc<client::Connection>, ProviderError> {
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
}

impl ModelProvider for CloudProvidersSession {
    async fn list_models(
        &self,
        connection: ProviderConnectionConfig,
    ) -> Result<Vec<ProviderModelInfo>, ProviderRpcError> {
        let conn = self.connection(&connection)?;
        client::list_models(&conn)
            .await
            .map_err(ProviderRpcError::from)
    }

    async fn language(
        &self,
        connection: ProviderConnectionConfig,
        request: LanguageRequest,
        delta_tx: Option<DeltaSender>,
    ) -> Result<LanguageResponse, ProviderRpcError> {
        let conn = self.connection(&connection)?;
        client::language(&conn, request, delta_tx)
            .await
            .map_err(ProviderRpcError::from)
    }

    async fn embedding(
        &self,
        connection: ProviderConnectionConfig,
        request: EmbeddingRequest,
    ) -> Result<EmbeddingResponse, ProviderRpcError> {
        let conn = self.connection(&connection)?;
        client::embedding(&conn, request)
            .await
            .map_err(ProviderRpcError::from)
    }

    async fn stt(
        &self,
        connection: ProviderConnectionConfig,
        meta: SttMeta,
        pcm_s16le: BinaryReceiver,
    ) -> Result<SttResponse, ProviderRpcError> {
        let conn = self.connection(&connection)?;
        // The recording streams in on its own channel, under the audio ceiling.
        let pcm = recv_bytes(pcm_s16le, MAX_AUDIO_BYTES).await?;
        client::stt(&conn, &meta, &pcm)
            .await
            .map_err(ProviderRpcError::from)
    }

    async fn tts(
        &self,
        connection: ProviderConnectionConfig,
        request: TtsRequest,
    ) -> Result<TtsAudio, ProviderRpcError> {
        let conn = self.connection(&connection)?;
        let response = client::tts(&conn, request)
            .await
            .map_err(ProviderRpcError::from)?;
        // The answer streams back out on its own channel, so a long utterance
        // never crosses as one wire item.
        Ok(TtsAudio {
            pcm_s16le: send_bytes(response.pcm_s16le),
            sample_rate: response.sample_rate,
            characters: response.characters,
        })
    }

    async fn probe(
        &self,
        connection: ProviderConnectionConfig,
    ) -> Result<ProviderProbeResult, ProviderRpcError> {
        let conn = self.connection(&connection)?;
        Ok(client::probe(&conn).await)
    }
}
