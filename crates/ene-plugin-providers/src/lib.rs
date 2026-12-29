#![forbid(unsafe_code)]

//! Standard built-in cloud and compatible model provider Host plugin.
//!
//! One table of adapter descriptors ([`adapters`]) drives the whole plugin:
//! the `providers` the descriptor declares, and the connection each call
//! resolves through ([`client`]). The plugin stores no conversation data and
//! never writes an API key into an error.

mod adapters;
mod client;

use std::sync::Arc;

use ene_domain::id::PluginId;
use ene_domain::types::LocalizedText;
use ene_plugin_abi::descriptor::PluginDescriptor;
use ene_plugin_abi::host::{
    BlobReader, BoxFuture, HostPlugin, LanguageDeltaSink, ModelProvider, ProviderProbeResult,
};
use ene_plugin_abi::model::{
    EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse,
    ProviderConnectionConfig, ProviderError, ProviderModelInfo, SttRequest, SttResponse,
    TtsRequest, TtsResponse,
};

/// The standard built-in cloud & compatible API model provider plugin.
///
/// Stateless: every call resolves its connection from the config the host
/// hands over, so the plugin holds no credentials of its own.
#[derive(Clone, Copy, Debug, Default)]
pub struct CloudProvidersPlugin;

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
}

impl ModelProvider for CloudProvidersPlugin {
    fn list_models(
        &self,
        connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, Result<Vec<ProviderModelInfo>, ProviderError>> {
        let conn = client::Connection::new(connection);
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
        blobs: Option<Arc<dyn BlobReader>>,
    ) -> BoxFuture<'_, Result<LanguageResponse, ProviderError>> {
        let conn = client::Connection::new(connection);
        Box::pin(async move {
            let conn = conn?;
            client::language(&conn, request, sink, blobs).await
        })
    }

    fn embedding(
        &self,
        connection: &ProviderConnectionConfig,
        request: EmbeddingRequest,
    ) -> BoxFuture<'_, Result<EmbeddingResponse, ProviderError>> {
        let conn = client::Connection::new(connection);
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
        let conn = client::Connection::new(connection);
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
        let conn = client::Connection::new(connection);
        Box::pin(async move {
            let conn = conn?;
            client::tts(&conn, request).await
        })
    }

    fn probe(
        &self,
        connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, Result<ProviderProbeResult, ProviderError>> {
        let conn = client::Connection::new(connection);
        Box::pin(async move {
            let conn = conn?;
            Ok(client::probe(&conn).await)
        })
    }
}
