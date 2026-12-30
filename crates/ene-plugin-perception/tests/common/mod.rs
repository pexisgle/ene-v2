#![allow(dead_code)]

//! Shared stubs for the integration tests: a scriptable `HostContext` with a
//! real in-memory key-value store, and helpers that drive `PerceptionPlugin`
//! through its public contract.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ene_domain::id::{BlobId, CompanionId};
use ene_domain::safety::{Stimulus, StimulusKind};
use ene_domain::types::Urgency;
use ene_plugin_abi::descriptor::DataClass;
use ene_plugin_abi::hooks::{OnStimulusInput, OnStimulusOutput};
use ene_plugin_abi::host::{
    BoxFuture, Extension, HistorySearchHit, HostContext, HostPlugin, LanguageDeltaSink,
};
use ene_plugin_abi::model::{
    AssistantContent, AssistantMessage, EmbeddingRequest, EmbeddingResponse, LanguageRequest,
    LanguageResponse, Message, blob_reference_id,
};
use ene_plugin_perception::PerceptionPlugin;
use jiff::Timestamp;
use parking_lot::Mutex;
use serde_json::Value;

/// What the stub model does when the plugin calls it.
#[derive(Clone, Debug)]
pub(crate) enum ModelBehavior {
    /// Answer with this text.
    Answer(String),
    /// Fail with this message.
    Fail(String),
    /// Never answer, so the caller's timeout fires.
    Pending,
    /// Answer with each step in turn; the last step answers every later call.
    Script(Vec<ModelBehavior>),
}

/// A `HostContext` that records every language request and answers from a
/// script, with a configurable host timezone and its own key-value store.
#[derive(Debug)]
pub(crate) struct StubContext {
    pub(crate) timezone: String,
    pub(crate) behavior: Mutex<ModelBehavior>,
    pub(crate) requests: Mutex<Vec<LanguageRequest>>,
    storage: Mutex<BTreeMap<String, Value>>,
    /// Set to make every store call fail, as a host with a broken store does.
    storage_down: AtomicBool,
}

impl StubContext {
    pub(crate) fn new(timezone: &str, behavior: ModelBehavior) -> Arc<Self> {
        Arc::new(Self {
            timezone: timezone.to_owned(),
            behavior: Mutex::new(behavior),
            requests: Mutex::new(Vec::new()),
            storage: Mutex::new(BTreeMap::new()),
            storage_down: AtomicBool::new(false),
        })
    }

    /// Every language request the plugin has made so far.
    pub(crate) fn requests(&self) -> Vec<LanguageRequest> {
        self.requests.lock().clone()
    }

    pub(crate) fn set_behavior(&self, behavior: ModelBehavior) {
        *self.behavior.lock() = behavior;
    }

    /// Makes every later store call answer an error.
    pub(crate) fn break_storage(&self) {
        self.storage_down.store(true, Ordering::Relaxed);
    }

    /// What the store holds now, so a test can look at a saved record.
    pub(crate) fn stored(&self) -> BTreeMap<String, Value> {
        self.storage.lock().clone()
    }

    /// Writes one value into the store before the plugin starts, as a record a
    /// previous run left behind does.
    pub(crate) fn seed(&self, key: &str, value: Value) {
        self.storage.lock().insert(key.to_owned(), value);
    }

    /// The behavior this call answers with, walking a script in order.
    fn next_behavior(&self) -> ModelBehavior {
        let behavior = self.behavior.lock().clone();
        let ModelBehavior::Script(steps) = behavior else {
            return behavior;
        };
        let index = self.requests.lock().len().saturating_sub(1);
        match steps.get(index).or_else(|| steps.last()) {
            Some(step) => step.clone(),
            // An empty script is a model that answers nothing useful.
            None => ModelBehavior::Fail("empty script".to_owned()),
        }
    }
}

impl HostContext for StubContext {
    fn storage_get(&self, key: &str) -> BoxFuture<'_, anyhow::Result<Option<Value>>> {
        let down = self.storage_down.load(Ordering::Relaxed);
        let key = key.to_owned();
        Box::pin(async move {
            if down {
                return Err(anyhow::anyhow!("storage is down"));
            }
            Ok(self.storage.lock().get(&key).cloned())
        })
    }

    fn storage_set(
        &self,
        key: &str,
        value: Value,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        assert_eq!(
            data_class,
            DataClass::Settings,
            "a budget holds no conversation text, so it is saved as settings"
        );
        let down = self.storage_down.load(Ordering::Relaxed);
        let key = key.to_owned();
        Box::pin(async move {
            if down {
                return Err(anyhow::anyhow!("storage is down"));
            }
            self.storage.lock().insert(key, value);
            Ok(())
        })
    }

    fn storage_delete(&self, key: &str) -> BoxFuture<'_, anyhow::Result<()>> {
        let down = self.storage_down.load(Ordering::Relaxed);
        let key = key.to_owned();
        Box::pin(async move {
            if down {
                return Err(anyhow::anyhow!("storage is down"));
            }
            self.storage.lock().remove(&key);
            Ok(())
        })
    }

    fn storage_compare_and_set(
        &self,
        key: &str,
        expected: Option<Value>,
        new: Option<Value>,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<bool>> {
        assert_eq!(
            data_class,
            DataClass::Settings,
            "a budget holds no conversation text, so it is saved as settings"
        );
        let down = self.storage_down.load(Ordering::Relaxed);
        let key = key.to_owned();
        Box::pin(async move {
            if down {
                return Err(anyhow::anyhow!("storage is down"));
            }
            let mut storage = self.storage.lock();
            let current = storage.get(&key).cloned();
            if current != expected {
                return Ok(false);
            }
            match new {
                Some(value) => {
                    storage.insert(key, value);
                }
                None => {
                    storage.remove(&key);
                }
            }
            Ok(true)
        })
    }

    fn storage_list(&self, prefix: Option<&str>) -> BoxFuture<'_, anyhow::Result<Vec<String>>> {
        let down = self.storage_down.load(Ordering::Relaxed);
        let prefix = prefix.unwrap_or("").to_owned();
        Box::pin(async move {
            if down {
                return Err(anyhow::anyhow!("storage is down"));
            }
            Ok(self
                .storage
                .lock()
                .keys()
                .filter(|key| key.starts_with(&prefix))
                .cloned()
                .collect())
        })
    }

    fn model_language(
        &self,
        request: LanguageRequest,
        _sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>> {
        self.requests.lock().push(request);
        let behavior = self.next_behavior();
        Box::pin(async move {
            // A model call is awaited work: give the other hook a turn, so a
            // test sees what a second stimulus does while this one waits.
            tokio::task::yield_now().await;
            match behavior {
                ModelBehavior::Answer(text) => Ok(language_response(&text)),
                ModelBehavior::Fail(message) => Err(anyhow::anyhow!(message)),
                ModelBehavior::Pending => std::future::pending().await,
                // A script inside a script is a test mistake, not a model.
                ModelBehavior::Script(_) => Err(anyhow::anyhow!("nested script")),
            }
        })
    }

    fn model_embedding(
        &self,
        _request: EmbeddingRequest,
    ) -> BoxFuture<'_, anyhow::Result<EmbeddingResponse>> {
        Box::pin(async { Err(anyhow::anyhow!("stub")) })
    }

    fn history_search(
        &self,
        _companion_id: &CompanionId,
        _query: &str,
        _limit: Option<u32>,
    ) -> BoxFuture<'_, anyhow::Result<Vec<HistorySearchHit>>> {
        Box::pin(async { Err(anyhow::anyhow!("stub")) })
    }

    fn emit_stimulus(&self, _stimulus: Stimulus) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(anyhow::anyhow!("stub")) })
    }

    fn host_timezone(&self) -> BoxFuture<'_, anyhow::Result<String>> {
        let timezone = self.timezone.clone();
        Box::pin(async move { Ok(timezone) })
    }

    fn data_dir(&self) -> Option<&Path> {
        None
    }
}

/// One language answer carrying `text`.
pub(crate) fn language_response(text: &str) -> LanguageResponse {
    LanguageResponse {
        message: AssistantMessage::new(vec![AssistantContent::text(text)]),
        usage: None,
        finish_reason: None,
        raw_finish_reason: None,
    }
}

/// How many image parts one request's user messages carry.
pub(crate) fn request_images(request: &LanguageRequest) -> usize {
    request
        .messages
        .iter()
        .map(|message| match message {
            Message::User { content } => content.iter().filter_map(blob_reference_id).count(),
            _ => 0,
        })
        .sum()
}

/// The blob ids one request shows the model as images.
pub(crate) fn request_blob_ids(request: &LanguageRequest) -> Vec<BlobId> {
    request
        .messages
        .iter()
        .flat_map(|message| match message {
            Message::User { content } => content.iter().filter_map(blob_reference_id).collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// One stimulus of `kind` carrying `text` for `ene`, with one blob attached.
pub(crate) fn stimulus(kind: StimulusKind, text: &str) -> Stimulus {
    let mut stimulus = stimulus_for(kind, text, "ene");
    stimulus.blob_ids = vec![BlobId::new_uuid()];
    stimulus
}

/// One stimulus of `kind` carrying `text` for `companion`, with no image.
pub(crate) fn stimulus_for(kind: StimulusKind, text: &str, companion: &str) -> Stimulus {
    Stimulus {
        expires_at: None,
        id: "stim-1".to_owned(),
        kind,
        urgency: Urgency::Queue,
        source_client_id: None,
        target_companion_id: Some(CompanionId::from(companion)),
        text: Some(text.to_owned()),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        metadata: BTreeMap::new(),
    }
}

/// A plugin initialized against `context` with `settings`, reading `clock`.
pub(crate) async fn plugin_reading(
    context: Arc<StubContext>,
    settings: Value,
    clock: impl Fn() -> Timestamp + Send + Sync + 'static,
) -> PerceptionPlugin {
    let plugin = PerceptionPlugin::new();
    plugin.set_clock(clock);
    let settings = settings.as_object().cloned().unwrap_or_default();
    if let Err(error) = plugin.initialize(context, settings).await {
        panic!("initialize failed: {error}");
    }
    plugin
}

/// A plugin initialized against `context` with `settings`, its clock fixed at
/// `now`.
pub(crate) async fn initialized_plugin(
    context: Arc<StubContext>,
    settings: Value,
    now: Timestamp,
) -> PerceptionPlugin {
    plugin_reading(context, settings, move || now).await
}

/// Drives one `on_stimulus` call to its output.
pub(crate) async fn run_hook(plugin: &PerceptionPlugin, stimulus: Stimulus) -> OnStimulusOutput {
    match plugin.on_stimulus(OnStimulusInput { stimulus }).await {
        Ok(output) => output,
        Err(error) => panic!("on_stimulus failed: {error}"),
    }
}

/// A clock the test can move forward between hook calls.
pub(crate) fn shared_clock(start: Timestamp) -> (Arc<Mutex<Timestamp>>, impl Fn() -> Timestamp) {
    let now = Arc::new(Mutex::new(start));
    let read = {
        let now = now.clone();
        move || *now.lock()
    };
    (now, read)
}

/// Advances a shared clock by whole seconds.
pub(crate) fn advance(now: &Arc<Mutex<Timestamp>>, seconds: i64) {
    let mut guard = now.lock();
    let next = (*guard).checked_add(jiff::Span::new().seconds(seconds));
    *guard = match next {
        Ok(later) => later,
        Err(error) => panic!("span add failed: {error}"),
    };
}
