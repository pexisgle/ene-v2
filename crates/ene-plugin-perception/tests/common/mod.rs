#![allow(dead_code)]

//! Shared stubs for the integration tests: a scriptable `HostContext` and
//! helpers that drive `PerceptionPlugin` through its public contract.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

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
    LanguageResponse,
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
}

/// A `HostContext` that records every language request and answers from a
/// script, with a configurable host timezone.
#[derive(Debug)]
pub(crate) struct StubContext {
    pub(crate) timezone: String,
    pub(crate) behavior: Mutex<ModelBehavior>,
    pub(crate) requests: Mutex<Vec<LanguageRequest>>,
}

impl StubContext {
    pub(crate) fn new(timezone: &str, behavior: ModelBehavior) -> Arc<Self> {
        Arc::new(Self {
            timezone: timezone.to_owned(),
            behavior: Mutex::new(behavior),
            requests: Mutex::new(Vec::new()),
        })
    }

    /// Every language request the plugin has made so far.
    pub(crate) fn requests(&self) -> Vec<LanguageRequest> {
        self.requests.lock().clone()
    }

    pub(crate) fn set_behavior(&self, behavior: ModelBehavior) {
        *self.behavior.lock() = behavior;
    }
}

impl HostContext for StubContext {
    fn storage_compare_and_set(
        &self,
        _key: &str,
        _expected: Option<Value>,
        _new: Option<Value>,
        _data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<bool>> {
        Box::pin(async { Err(anyhow::anyhow!("this plugin compares and sets nothing yet")) })
    }

    fn storage_get(&self, _key: &str) -> BoxFuture<'_, anyhow::Result<Option<Value>>> {
        Box::pin(async { Err(anyhow::anyhow!("stub")) })
    }

    fn storage_set(
        &self,
        _key: &str,
        _value: Value,
        _data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(anyhow::anyhow!("stub")) })
    }

    fn storage_delete(&self, _key: &str) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(anyhow::anyhow!("stub")) })
    }

    fn storage_list(&self, _prefix: Option<&str>) -> BoxFuture<'_, anyhow::Result<Vec<String>>> {
        Box::pin(async { Err(anyhow::anyhow!("stub")) })
    }

    fn model_language(
        &self,
        request: LanguageRequest,
        _sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>> {
        self.requests.lock().push(request);
        let behavior = self.behavior.lock().clone();
        Box::pin(async move {
            match behavior {
                ModelBehavior::Answer(text) => Ok(language_response(&text)),
                ModelBehavior::Fail(message) => Err(anyhow::anyhow!(message)),
                ModelBehavior::Pending => std::future::pending().await,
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

/// One stimulus of `kind` carrying `text`, with one blob attached.
pub(crate) fn stimulus(kind: StimulusKind, text: &str) -> Stimulus {
    Stimulus {
        expires_at: None,
        id: "stim-1".to_owned(),
        kind,
        urgency: Urgency::Queue,
        source_client_id: None,
        target_companion_id: Some(CompanionId::from("ene")),
        text: Some(text.to_owned()),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: vec![BlobId::new_uuid()],
        local_only: false,
        metadata: BTreeMap::new(),
    }
}

/// A plugin initialized against `context` with `settings`, its clock fixed at
/// `now`.
pub(crate) async fn initialized_plugin(
    context: Arc<StubContext>,
    settings: Value,
    now: Timestamp,
) -> PerceptionPlugin {
    let plugin = PerceptionPlugin::new();
    plugin.set_clock(move || now);
    let settings = settings.as_object().cloned().unwrap_or_default();
    if let Err(error) = plugin.initialize(context, settings).await {
        panic!("initialize failed: {error}");
    }
    plugin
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
