#![allow(
    clippy::allow_attributes,
    dead_code,
    reason = "shared integration test helpers are used unevenly across test binaries"
)]

//! Helpers that drive `PerceptionPlugin` through its public contract: a fake host
//! whose model answers only what a test queues, the stimuli a test sends and the
//! clock it moves on.

use std::sync::{Arc, Mutex, MutexGuard};

use ene_domain::id::{BlobId, CompanionId};
use ene_domain::safety::{Stimulus, StimulusKind, StimulusPatch};
use ene_domain::types::Urgency;
use ene_plugin_abi::hooks::{OnStimulusInput, OnStimulusOutput};
use ene_plugin_abi::host::{Extension, HostPlugin};
use ene_plugin_abi::model::{LanguageRequest, Message, UserContent, blob_reference_id};
pub(crate) use ene_plugin_abi::testing::FakeHost;
use ene_plugin_perception::PerceptionPlugin;
use jiff::Timestamp;
use serde_json::Value;

/// The answers a test queues: pass the stimulus through, drop it, summarize it.
pub(crate) const ANSWER_CONTINUE: &str = r#"{"action":"continue"}"#;
pub(crate) const ANSWER_DROP: &str = r#"{"action":"drop"}"#;
pub(crate) const ANSWER_SUMMARY: &str = r#"{"action":"summarize","summary":"brief gist"}"#;

/// Noon UTC on 2026-01-15, outside the default 23..7 quiet hours in UTC.
pub(crate) const NOON: &str = "2026-01-15T12:00:00Z";

/// An instant, for a test that reads one in prose.
pub(crate) fn instant(text: &str) -> Timestamp {
    match text.parse() {
        Ok(timestamp) => timestamp,
        Err(error) => panic!("bad timestamp {text}: {error}"),
    }
}

/// A host in `timezone` whose model answers only what the test queues: a call
/// with nothing queued fails, as an unassigned slot does.
pub(crate) fn host(timezone: &str) -> Arc<FakeHost> {
    let host = FakeHost::new();
    host.set_timezone(timezone);
    Arc::new(host)
}

/// The shared clock taken for a read or a write.
fn lock(now: &Arc<Mutex<Timestamp>>) -> MutexGuard<'_, Timestamp> {
    now.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A clock at `start`, and the reader a plugin does not own yet.
pub(crate) fn clock(start: Timestamp) -> Arc<Mutex<Timestamp>> {
    Arc::new(Mutex::new(start))
}

/// A reader of a shared clock, for a plugin to read.
pub(crate) fn reading(now: Arc<Mutex<Timestamp>>) -> impl Fn() -> Timestamp + Send + Sync {
    move || *lock(&now)
}

/// Moves a shared clock on by whole seconds.
pub(crate) fn advance(now: &Arc<Mutex<Timestamp>>, seconds: i64) {
    let mut guard = lock(now);
    match (*guard).checked_add(jiff::Span::new().seconds(seconds)) {
        Ok(later) => *guard = later,
        Err(error) => panic!("span add failed: {error}"),
    }
}

/// A plugin initialized against `host` with `settings`, reading `clock`.
pub(crate) async fn initialized(
    host: &Arc<FakeHost>,
    settings: Value,
    clock: impl Fn() -> Timestamp + Send + Sync + 'static,
) -> PerceptionPlugin {
    let plugin = PerceptionPlugin::with_clock(clock);
    let settings = settings.as_object().cloned().unwrap_or_default();
    if let Err(error) = plugin.initialize(host.clone(), settings).await {
        panic!("initialize failed: {error}");
    }
    plugin
}

/// A plugin under test, with the host it answers through and the clock it reads.
pub(crate) struct Screen {
    pub(crate) host: Arc<FakeHost>,
    pub(crate) plugin: PerceptionPlugin,
    now: Arc<Mutex<Timestamp>>,
}

impl Screen {
    /// A plugin in UTC whose clock starts at noon on 2026-01-15.
    pub(crate) async fn noon(settings: Value) -> Self {
        Self::at(settings, "UTC", instant(NOON)).await
    }

    /// A plugin in `timezone` whose clock starts at `start`.
    pub(crate) async fn at(settings: Value, timezone: &str, start: Timestamp) -> Self {
        let host = host(timezone);
        let now = clock(start);
        let plugin = initialized(&host, settings, reading(now.clone())).await;
        Self { host, plugin, now }
    }

    /// A second plugin over the same host and saved state, as a restart is.
    pub(crate) async fn restarted(&self, settings: Value) -> Self {
        let plugin = initialized(&self.host, settings, reading(self.now.clone())).await;
        Self {
            host: self.host.clone(),
            plugin,
            now: self.now.clone(),
        }
    }

    /// One `on_stimulus` call to its output.
    pub(crate) async fn run(&self, stimulus: Stimulus) -> OnStimulusOutput {
        match self.plugin.on_stimulus(OnStimulusInput { stimulus }).await {
            Ok(output) => output,
            Err(error) => panic!("on_stimulus failed: {error}"),
        }
    }

    /// One node event for `ene` carrying `text`.
    pub(crate) async fn event(&self, text: &str) -> OnStimulusOutput {
        self.run(node_event("ene", text)).await
    }

    /// Queues the answer the next model call gives.
    pub(crate) fn answer(&self, reply: &str) {
        self.host.queue_reply(reply);
    }

    /// Moves the clock on.
    pub(crate) fn advance(&self, seconds: i64) {
        advance(&self.now, seconds);
    }
}

/// One node event for `companion` carrying `text`.
pub(crate) fn node_event(companion: &str, text: &str) -> Stimulus {
    for_companion(StimulusKind::NodeEvent, text, companion)
}

/// One stimulus of `kind` carrying `text` for `ene`, with one image attached.
pub(crate) fn stimulus(kind: StimulusKind, text: &str) -> Stimulus {
    let mut stimulus = for_companion(kind, text, "ene");
    stimulus.blob_ids = vec![BlobId::new_uuid()];
    stimulus
}

/// One stimulus of `kind` carrying `text` for `companion`, with no image.
pub(crate) fn for_companion(kind: StimulusKind, text: &str, companion: &str) -> Stimulus {
    Stimulus {
        expires_at: None,
        id: "stim-1".to_owned(),
        kind,
        urgency: Urgency::Queue,
        source_client_id: None,
        target_companion_id: Some(CompanionId::from(companion)),
        text: Some(text.to_owned()),
        attachments: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        metadata: Default::default(),
    }
}

/// The person speaking to `ene`.
pub(crate) fn words() -> Stimulus {
    for_companion(StimulusKind::UserText, "ただいま", "ene")
}

/// The patch one output carries, for a stimulus that travelled on.
pub(crate) fn patched(output: OnStimulusOutput) -> StimulusPatch {
    match output {
        OnStimulusOutput::Mutate { patch } => patch,
        other => panic!("expected a masked patch, got {other:?}"),
    }
}

/// The text one request asked the model about.
pub(crate) fn request_text(request: &LanguageRequest) -> String {
    request
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::User { content } => Some(
                content
                    .iter()
                    .filter_map(UserContent::as_text)
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect()
}

/// How many images one request shows the model.
pub(crate) fn images(request: &LanguageRequest) -> usize {
    request
        .messages
        .iter()
        .map(|message| match message {
            Message::User { content } => content.iter().filter_map(blob_reference_id).count(),
            _ => 0,
        })
        .sum()
}
