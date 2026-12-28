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
use ene_plugin_abi::host::{BoxFuture, HostPlugin, LanguageDeltaSink, ProviderProbeResult};
use ene_plugin_abi::model::{
    EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse,
    ProviderConnectionConfig, ProviderModelInfo, SttRequest, SttResponse, TtsRequest, TtsResponse,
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

    fn provider_list_models(
        &self,
        connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, anyhow::Result<Vec<ProviderModelInfo>>> {
        let conn = client::Connection::new(connection);
        Box::pin(async move {
            let conn = conn?;
            client::list_models(&conn).await
        })
    }

    fn provider_language(
        &self,
        connection: &ProviderConnectionConfig,
        request: LanguageRequest,
        sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>> {
        let conn = client::Connection::new(connection);
        Box::pin(async move {
            let conn = conn?;
            client::language(&conn, request, sink).await
        })
    }

    fn provider_embedding(
        &self,
        connection: &ProviderConnectionConfig,
        request: EmbeddingRequest,
    ) -> BoxFuture<'_, anyhow::Result<EmbeddingResponse>> {
        let conn = client::Connection::new(connection);
        Box::pin(async move {
            let conn = conn?;
            client::embedding(&conn, request).await
        })
    }

    fn provider_stt(
        &self,
        connection: &ProviderConnectionConfig,
        request: SttRequest,
    ) -> BoxFuture<'_, anyhow::Result<SttResponse>> {
        let conn = client::Connection::new(connection);
        Box::pin(async move {
            let conn = conn?;
            client::stt(&conn, request).await
        })
    }

    fn provider_tts(
        &self,
        connection: &ProviderConnectionConfig,
        request: TtsRequest,
    ) -> BoxFuture<'_, anyhow::Result<TtsResponse>> {
        let conn = client::Connection::new(connection);
        Box::pin(async move {
            let conn = conn?;
            client::tts(&conn, request).await
        })
    }

    fn provider_probe(
        &self,
        connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, anyhow::Result<ProviderProbeResult>> {
        let conn = client::Connection::new(connection);
        Box::pin(async move {
            let conn = conn?;
            Ok(client::probe(&conn).await)
        })
    }
}
