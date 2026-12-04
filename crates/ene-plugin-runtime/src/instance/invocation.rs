//! Host services, per-invocation budgets and the JSON document limits.
//!
//! A guest reaches the host only through the two imports in the Core ABI, and
//! both of them land here: every call is charged to the invocation budget,
//! checked against what the entrypoint declared, and answered by the services
//! the caller supplied.
use crate::{
    Result,
    contract::{ContractError, Events},
    limits::*,
};
use ene_plugin::*;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::mpsc;

pub trait Services: Send + Sync {
    fn handle(
        &self,
        request: ServiceRequest,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Value, Failure>> + Send + '_>>;
    fn check(&self) -> Pin<Box<dyn Future<Output = std::result::Result<(), Failure>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}
#[derive(Debug)]
pub struct DenyServices;
impl Services for DenyServices {
    fn handle(
        &self,
        _: ServiceRequest,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Value, Failure>> + Send + '_>> {
        Box::pin(async { Err(Failure::new("permission_required")) })
    }
}

/// Encodes one ABI document, refusing a document that grew past its bound.
pub(super) fn encode<T: Serialize + ?Sized, const LIMIT: usize>(value: &T) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value)?;
    anyhow::ensure!(bytes.len() <= LIMIT, ContractError);
    Ok(bytes)
}

/// What one invocation is allowed to spend and where its events go.
pub(super) struct Invocation {
    pub(super) services: Arc<dyn Services>,
    pub(super) declared: Vec<Service>,
    pub(super) calls: AtomicUsize,
    pub(super) bytes: AtomicUsize,
    pub(super) stream_bytes: AtomicUsize,
    pub(super) events: mpsc::Sender<Event>,
    pub(super) validator: Mutex<Events>,
}

type ServiceResult = Result<std::result::Result<Value, Failure>>;

impl Invocation {
    #[tracing::instrument(name = "wasm.host_service", skip_all, fields(service = ?request.service()))]
    pub(super) async fn service(&self, request: ServiceRequest) -> ServiceResult {
        if self.calls.fetch_add(1, Ordering::Relaxed) >= MAX_SERVICE_CALLS {
            return Err(ContractError.into());
        }
        self.services.check().await?;
        if !self.declared.contains(&request.service()) {
            return Ok(Err(Failure::new("undeclared_service")));
        }
        let result = self.services.handle(request).await;
        self.services.check().await?;
        Ok(result)
    }

    #[tracing::instrument(name = "wasm.host_emit", skip_all)]
    pub(super) async fn emit(&self, event: Event) -> Result<()> {
        self.validator.lock().accept(&event)?;
        self.services.check().await?;
        self.events
            .send(event)
            .await
            .map_err(|_| anyhow::anyhow!("cancelled"))
    }

    /// Charges `bytes` to `total`, refusing the call that would pass `limit`.
    pub(super) fn charge(&self, total: &AtomicUsize, bytes: usize, limit: usize) -> Result<()> {
        let total = total
            .fetch_add(bytes, Ordering::Relaxed)
            .checked_add(bytes)
            .ok_or(ContractError)?;
        if total > limit {
            return Err(ContractError.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::MAX_CHUNK;
    use serde_json::json;

    #[test]
    fn encoded_limits_count_escaping_and_utf8() {
        for value in [
            json!("\"\\\n"),
            json!("雪🦀"),
            json!({"key": [null, 12, true]}),
        ] {
            let bytes = encode::<_, MAX_CHUNK>(&value).unwrap();
            assert_eq!(bytes, serde_json::to_vec(&value).unwrap());
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), value);
        }
        let exact = "x".repeat(MAX_CHUNK - 2);
        assert_eq!(encode::<_, MAX_CHUNK>(&exact).unwrap().len(), MAX_CHUNK);
        assert!(
            encode::<_, MAX_CHUNK>(&format!("{exact}x"))
                .is_err_and(|error| error.is::<ContractError>())
        );
    }

    #[test]
    fn typed_documents_and_service_failures_keep_their_contract() {
        // A retired capability is refused rather than silently ignored.
        assert!(serde_json::from_slice::<LlmCapabilities>(br#"{"openai_http":true}"#).is_err());
        assert!(serde_json::from_slice::<LlmCapabilities>(br#"{"generate":true}"#).is_ok());
        assert!(serde_json::from_slice::<EmbeddingResult>(br#"{"vectors":[[1.0]]}"#).is_ok());
        let reply: std::result::Result<Value, Failure> = Err(Failure::new("denied"));
        let bytes = encode::<_, MAX_CHUNK>(&reply).unwrap();
        let reply = serde_json::from_slice::<std::result::Result<Value, Failure>>(&bytes).unwrap();
        assert_eq!(reply.unwrap_err().code, "denied");
    }
}
