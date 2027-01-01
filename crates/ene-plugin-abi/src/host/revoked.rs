//! The revocable gate around the [`HostService`] a plugin reaches.
//!
//! A host that drops its [`HostContextServerHandle`] — because the plugin was
//! turned off, or replaced by an instance with other settings — must neither
//! leave the old serving task answering calls on a host surface it no longer
//! grants, nor cut a `#[no_cancel]` call that is already writing. The gate does
//! both: a call started after the revocation fails at once, a call already
//! inside a method finishes, and the serving task ends by itself once the plugin
//! lets go of its `HostContext`.

use super::{
    DataClass, DeltaSender, EmbeddingRequest, EmbeddingResponse, HostService, IndexDocument,
    IndexHit, IndexQuery, LanguageRequest, LanguageResponse, RpcError,
};
use ene_domain::safety::Stimulus;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The failure a call started after the revocation answers with.
const CLOSED: &str = "host context closed";

/// The host service behind the gate, closed for new calls once revoked.
pub(super) struct Revocable<S> {
    service: Arc<S>,
    revoked: Arc<AtomicBool>,
}

impl<S> Revocable<S> {
    pub(super) fn new(service: Arc<S>, revoked: Arc<AtomicBool>) -> Self {
        Self { service, revoked }
    }

    /// Refuses a call once the host let go of this surface.
    fn open(&self) -> Result<(), RpcError> {
        if self.revoked.load(Ordering::SeqCst) {
            return Err(RpcError::Remote(CLOSED.to_owned()));
        }
        Ok(())
    }
}

impl<S: HostService> HostService for Revocable<S> {
    async fn storage_get(&self, key: String) -> Result<Option<Value>, RpcError> {
        self.open()?;
        self.service.storage_get(key).await
    }

    async fn storage_set(
        &self,
        key: String,
        value: Value,
        data_class: DataClass,
    ) -> Result<(), RpcError> {
        self.open()?;
        self.service.storage_set(key, value, data_class).await
    }

    async fn storage_delete(&self, key: String) -> Result<(), RpcError> {
        self.open()?;
        self.service.storage_delete(key).await
    }

    async fn storage_compare_and_set(
        &self,
        key: String,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> Result<bool, RpcError> {
        self.open()?;
        self.service
            .storage_compare_and_set(key, expected, new, data_class)
            .await
    }

    async fn storage_list(&self, prefix: Option<String>) -> Result<Vec<String>, RpcError> {
        self.open()?;
        self.service.storage_list(prefix).await
    }

    async fn model_language(
        &self,
        request: LanguageRequest,
        delta_tx: Option<DeltaSender>,
    ) -> Result<LanguageResponse, RpcError> {
        self.open()?;
        self.service.model_language(request, delta_tx).await
    }

    async fn model_embedding(
        &self,
        request: EmbeddingRequest,
    ) -> Result<EmbeddingResponse, RpcError> {
        self.open()?;
        self.service.model_embedding(request).await
    }

    async fn emit_stimulus(&self, stimulus: Stimulus) -> Result<(), RpcError> {
        self.open()?;
        self.service.emit_stimulus(stimulus).await
    }

    async fn index_put(&self, document: IndexDocument) -> Result<(), RpcError> {
        self.open()?;
        self.service.index_put(document).await
    }

    async fn index_get(&self, id: String) -> Result<Option<IndexDocument>, RpcError> {
        self.open()?;
        self.service.index_get(id).await
    }

    async fn index_delete(&self, id: String) -> Result<(), RpcError> {
        self.open()?;
        self.service.index_delete(id).await
    }

    async fn index_search(&self, query: IndexQuery) -> Result<Vec<IndexHit>, RpcError> {
        self.open()?;
        self.service.index_search(query).await
    }

    async fn host_timezone(&self) -> Result<String, RpcError> {
        self.open()?;
        self.service.host_timezone().await
    }
}
