#![allow(dead_code)]

//! A mock `HostContext`: in-memory KV storage, recorded stimuli, one fixed IANA
//! timezone and a hook the test decides the fate of each emitted stimulus with,
//! so a test reads exactly what the plugin wrote and can act as the person at
//! the instant a firing happens.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ene_domain::id::CompanionId;
use ene_domain::safety::Stimulus;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::host::{
    BoxFuture, HistorySearchHit, HostContext, HostPlugin, LanguageDeltaSink,
};
use ene_plugin_abi::model::{
    EmbeddingRequest, EmbeddingResponse, LanguageRequest, LanguageResponse,
};
use ene_plugin_host_tools::HostToolsPlugin;
use parking_lot::Mutex;
use serde_json::{Map, Value};

/// What the host does with one emitted stimulus before it records it: `Err`
/// makes the host refuse the stimulus as a missing companion would, and the hook
/// may edit the store first, as the person would at that instant.
pub(crate) type EmitOutcome = dyn Fn(&Stimulus) -> anyhow::Result<()> + Send + Sync;

/// An in-memory host: KV storage, emitted stimuli and one IANA timezone.
#[derive(Default)]
pub(crate) struct MockHost {
    kv: Mutex<BTreeMap<String, (Value, DataClass)>>,
    stimuli: Mutex<Vec<Stimulus>>,
    timezone: Mutex<String>,
    emit_outcome: Mutex<Option<Arc<EmitOutcome>>>,
}

impl std::fmt::Debug for MockHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MockHost")
            .field("keys", &self.kv.lock().len())
            .field("stimuli", &self.stimuli.lock().len())
            .finish()
    }
}

impl MockHost {
    /// A mock host whose `host_timezone` answers `timezone`.
    pub(crate) fn with_timezone(timezone: &str) -> Arc<Self> {
        Arc::new(Self {
            timezone: Mutex::new(timezone.to_owned()),
            ..Self::default()
        })
    }

    /// This host as the plugin's callback surface.
    pub(crate) fn context(self: &Arc<Self>) -> Arc<dyn HostContext> {
        self.clone()
    }

    /// The value stored under `key`, when present.
    pub(crate) fn stored(&self, key: &str) -> Option<Value> {
        self.kv.lock().get(key).map(|(value, _)| value.clone())
    }

    /// The data class a key was stored with.
    pub(crate) fn data_class(&self, key: &str) -> Option<DataClass> {
        self.kv.lock().get(key).map(|(_, class)| *class)
    }

    /// Writes `value` under `key` as settings-class data, as a person's own
    /// settings screen would.
    pub(crate) fn put(&self, key: &str, value: Value) {
        self.kv
            .lock()
            .insert(key.to_owned(), (value, DataClass::Settings));
    }

    /// Forgets `key`, as a person deleting the record would.
    pub(crate) fn remove(&self, key: &str) {
        self.kv.lock().remove(key);
    }

    /// Every key stored, sorted.
    pub(crate) fn keys(&self) -> Vec<String> {
        self.kv.lock().keys().cloned().collect()
    }

    /// Every stimulus emitted so far.
    pub(crate) fn emitted(&self) -> Vec<Stimulus> {
        self.stimuli.lock().clone()
    }

    /// Decides each emitted stimulus' fate until it is replaced.
    pub(crate) fn on_emit(
        &self,
        outcome: impl Fn(&Stimulus) -> anyhow::Result<()> + Send + Sync + 'static,
    ) {
        *self.emit_outcome.lock() = Some(Arc::new(outcome));
    }

    /// Refuses every emitted stimulus with `message`, as a missing companion
    /// does.
    pub(crate) fn refuse_emit(&self, message: &str) {
        let message = message.to_owned();
        self.on_emit(move |_| Err(anyhow::anyhow!("{message}")));
    }

    /// Records every emitted stimulus again.
    pub(crate) fn accept_emit(&self) {
        *self.emit_outcome.lock() = None;
    }
}

impl HostContext for MockHost {
    fn storage_get(&self, key: &str) -> BoxFuture<'_, anyhow::Result<Option<Value>>> {
        let value = self.stored(key);
        Box::pin(async move { Ok(value) })
    }

    fn storage_set(
        &self,
        key: &str,
        value: Value,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        let key = key.to_owned();
        let kv = &self.kv;
        Box::pin(async move {
            kv.lock().insert(key, (value, data_class));
            Ok(())
        })
    }

    fn storage_delete(&self, key: &str) -> BoxFuture<'_, anyhow::Result<()>> {
        let key = key.to_owned();
        let kv = &self.kv;
        Box::pin(async move {
            kv.lock().remove(&key);
            Ok(())
        })
    }

    /// Writes only when the stored value is still `expected`, under one lock,
    /// so a test sees the same atomic compare and set the host offers.
    fn storage_compare_and_set(
        &self,
        key: &str,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<bool>> {
        let key = key.to_owned();
        let kv = &self.kv;
        Box::pin(async move {
            let mut kv = kv.lock();
            let held = kv.get(&key).map(|(value, _)| value.clone());
            if held != expected {
                return Ok(false);
            }
            match new {
                Some(value) => {
                    kv.insert(key, (value, data_class));
                }
                None => {
                    kv.remove(&key);
                }
            }
            Ok(true)
        })
    }

    fn storage_list(&self, prefix: Option<&str>) -> BoxFuture<'_, anyhow::Result<Vec<String>>> {
        let prefix = prefix.map(str::to_owned);
        let kv = &self.kv;
        Box::pin(async move {
            let keys = kv
                .lock()
                .keys()
                .filter(|key| {
                    prefix
                        .as_deref()
                        .is_none_or(|prefix| key.starts_with(prefix))
                })
                .cloned()
                .collect();
            Ok(keys)
        })
    }

    fn model_language(
        &self,
        _request: LanguageRequest,
        _sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>> {
        Box::pin(async { Err(anyhow::anyhow!("the mock host serves no models")) })
    }

    fn model_embedding(
        &self,
        _request: EmbeddingRequest,
    ) -> BoxFuture<'_, anyhow::Result<EmbeddingResponse>> {
        Box::pin(async { Err(anyhow::anyhow!("the mock host serves no models")) })
    }

    fn history_search(
        &self,
        _companion_id: &CompanionId,
        _query: &str,
        _limit: Option<u32>,
    ) -> BoxFuture<'_, anyhow::Result<Vec<HistorySearchHit>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn emit_stimulus(&self, stimulus: Stimulus) -> BoxFuture<'_, anyhow::Result<()>> {
        let outcome = self.emit_outcome.lock().clone();
        let accepted = match &outcome {
            Some(outcome) => outcome(&stimulus),
            None => Ok(()),
        };
        let stimuli = &self.stimuli;
        Box::pin(async move {
            accepted?;
            stimuli.lock().push(stimulus);
            Ok(())
        })
    }

    fn host_timezone(&self) -> BoxFuture<'_, anyhow::Result<String>> {
        let timezone = self.timezone.lock().clone();
        Box::pin(async move { Ok(timezone) })
    }

    fn data_dir(&self) -> Option<&Path> {
        None
    }
}

/// A plugin initialized on `host` with its ticker off: only the deterministic
/// `check_due_at` moves its schedules, so a test reads exactly what it asked
/// for.
pub(crate) async fn initialized_plugin(host: &Arc<MockHost>) -> anyhow::Result<HostToolsPlugin> {
    let plugin = HostToolsPlugin::detached();
    plugin.initialize(host.context(), Map::new()).await?;
    Ok(plugin)
}

/// A plugin initialized on `host` with its ticker running.
pub(crate) async fn ticking_plugin(host: &Arc<MockHost>) -> anyhow::Result<HostToolsPlugin> {
    let plugin = HostToolsPlugin::new();
    plugin.initialize(host.context(), Map::new()).await?;
    Ok(plugin)
}

/// Waits until `condition` holds or `deadline` passes, so a test never sleeps a
/// fixed time.
pub(crate) async fn wait_for(condition: impl Fn() -> bool, deadline: Duration) -> bool {
    let start = std::time::Instant::now();
    while !condition() {
        if start.elapsed() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    true
}
