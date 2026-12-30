#![allow(dead_code)]

//! A mock `HostContext`: in-memory KV storage, recorded stimuli and one fixed
//! IANA timezone, so a test reads exactly what the plugin wrote.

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

/// An in-memory host: KV storage, emitted stimuli and one IANA timezone.
#[derive(Debug, Default)]
pub(crate) struct MockHost {
    kv: Mutex<BTreeMap<String, (Value, DataClass)>>,
    stimuli: Mutex<Vec<Stimulus>>,
    timezone: Mutex<String>,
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

    /// Every stimulus emitted so far.
    pub(crate) fn emitted(&self) -> Vec<Stimulus> {
        self.stimuli.lock().clone()
    }
}

impl HostContext for MockHost {
    fn storage_compare_and_set(
        &self,
        _key: &str,
        _expected: Option<Value>,
        _new: Option<Value>,
        _data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<bool>> {
        Box::pin(async { Err(anyhow::anyhow!("this plugin compares and sets nothing yet")) })
    }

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
        let stimuli = &self.stimuli;
        Box::pin(async move {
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

/// A plugin initialized on `host`, with a tick far too slow to fire during a
/// test: only the deterministic `check_due_at` moves its schedules.
pub(crate) async fn initialized_plugin(host: &Arc<MockHost>) -> anyhow::Result<HostToolsPlugin> {
    let plugin = HostToolsPlugin::with_tick_interval(Duration::from_secs(3600));
    plugin.initialize(host.context(), Map::new()).await?;
    Ok(plugin)
}
