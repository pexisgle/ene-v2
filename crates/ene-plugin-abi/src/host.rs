//! The host side of the contract: [`HostPlugin`] is what every built-in
//! Rust plugin and every resident RPC plugin adapter implements, and
//! [`HostContext`] is the callback surface the host hands a plugin. Both are
//! object-safe and async through [`BoxFuture`], so one kernel drives built-in
//! and sidecar plugins identically.

use crate::descriptor::{DataClass, PluginDescriptor};
use crate::hooks::{
    HookInput, HookOutput, ResumeInteractionInput, ResumeInteractionOutput, ToolCallOutput,
};
use crate::model::{
    EmbeddingRequest, EmbeddingResponse, LanguageDelta, LanguageRequest, LanguageResponse,
    ProviderConnectionConfig, ProviderEndpoint, ProviderModelInfo, SttRequest, SttResponse,
    TtsRequest, TtsResponse,
};
use ene_domain::id::{CompanionId, MessageId, WorkRunId, WorkSessionId};
use ene_domain::safety::{CallScope, Stimulus};
use ene_domain::types::{LocalizedText, ToolDef, WorkOrigin};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::Arc;

/// The boxed future every async method of this crate returns.
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// One hit of a `host/history.search` call: read-only search over the
/// companion's own timeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HistorySearchHit {
    pub message_id: MessageId,
    pub speaker_name: String,
    pub text: String,
    pub created_at: String,
}

/// What a timeline forget / restore changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TimelineEditOutcome {
    /// The timeline generation after the edit.
    pub timeline_epoch: u64,
    pub affected_messages: u64,
}

/// One tool call a plugin asks the host to run (`host/tool.call`). The call
/// goes through the same hook and approval pipeline as any other tool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HostToolCallRequest {
    /// The work run the call belongs to, when a work harness asks.
    #[serde(default)]
    pub run_id: Option<WorkRunId>,
    pub tool_name: String,
    pub arguments: Value,
}

/// One tool found by `host/tool.search` (progressive disclosure).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolSearchHit {
    pub name: String,
    pub title: LocalizedText,
    pub description: String,
}

/// A progress report of a running work run (`host/work.report`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkReportInput {
    pub run_id: WorkRunId,
    pub text: String,
    #[serde(default)]
    pub details: Option<Value>,
}

/// A question a work run asks the person (`host/work.ask`). The head puts it
/// in the companion's own words.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkAskInput {
    pub run_id: WorkRunId,
    pub question: String,
    #[serde(default)]
    pub choices: Vec<String>,
}

/// The person's answer to a [`WorkAskInput`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkAskOutput {
    pub answer: String,
    /// The chosen choice, when the answer picked one.
    #[serde(default)]
    pub choice_id: Option<String>,
}

/// The checkpoint state a work run saves for the next run or a restart
/// (`host/work.save_state`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkSaveStateInput {
    pub run_id: WorkRunId,
    pub state: Value,
}

/// How a work run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkFinishStatus {
    Completed,
    Failed,
    Cancelled,
}

/// The result a work run returns to end itself (`host/work.finish`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkFinishInput {
    pub run_id: WorkRunId,
    pub status: WorkFinishStatus,
    pub summary: String,
    #[serde(default)]
    pub result: Option<Value>,
}

/// One run of a work harness (`work/start`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkStartInput {
    pub session_id: WorkSessionId,
    pub run_id: WorkRunId,
    pub companion_id: CompanionId,
    pub instruction: String,
    pub origin: WorkOrigin,
    /// The model slot to work with, when the harness declared one.
    #[serde(default)]
    pub model_slot: Option<String>,
    pub available_tools: Vec<ToolDef>,
    /// The procedure notes `before_turn` attached for the hands.
    #[serde(default)]
    pub prompt_tail: Option<String>,
    /// The state a previous run or restart saved.
    #[serde(default)]
    pub saved_state: Option<Value>,
}

/// An additional instruction for a running work run (`work/input`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkInputRequest {
    pub run_id: WorkRunId,
    pub instruction: String,
}

/// One tool call the host asks a plugin to execute (`tool/call`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginToolCall {
    pub name: String,
    pub arguments: Value,
    /// The run or turn the call belongs to.
    #[serde(default)]
    pub scope: Option<CallScope>,
}

/// What a `provider/probe` call found out about a connection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderProbeResult {
    pub reachable: bool,
    #[serde(default)]
    pub detail: Option<String>,
    /// The models the probe listed, when it got that far.
    #[serde(default)]
    pub models: Vec<ProviderModelInfo>,
}

/// The sink a streaming language call pushes deltas into. Deliberately a
/// cheap synchronous callback: a streaming provider must not allocate a
/// future per token.
pub trait LanguageDeltaSink: Send + Sync {
    /// Called for every streamed delta, in order.
    fn on_delta(&self, delta: LanguageDelta);
}

/// The callback surface the host hands every plugin. All methods are
/// cancellable jobs on the host side; a plugin must not assume a call
/// completes after its plugin is shut down.
pub trait HostContext: Send + Sync {
    /// Reads one key from the plugin's own KV area.
    fn storage_get(&self, key: &str) -> BoxFuture<'_, anyhow::Result<Option<Value>>>;

    /// Writes one key of the plugin's own KV area. `data_class` decides
    /// whether a history erase removes the value.
    fn storage_set(
        &self,
        key: &str,
        value: Value,
        data_class: DataClass,
    ) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Deletes one key of the plugin's own KV area.
    fn storage_delete(&self, key: &str) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Lists the plugin's own keys, optionally only under `prefix`.
    fn storage_list(&self, prefix: Option<&str>) -> BoxFuture<'_, anyhow::Result<Vec<String>>>;

    /// Calls a language model through a declared `model_slots` slot (or the
    /// host's shared `decision` slot). Streamed deltas go to `sink` when one
    /// is given.
    fn model_language(
        &self,
        request: LanguageRequest,
        sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>>;

    /// Calls an embedding model through a declared slot.
    fn model_embedding(
        &self,
        request: EmbeddingRequest,
    ) -> BoxFuture<'_, anyhow::Result<EmbeddingResponse>>;

    /// Read-only full-text search over one companion's own timeline.
    fn history_search(
        &self,
        companion_id: &CompanionId,
        query: &str,
        limit: Option<u32>,
    ) -> BoxFuture<'_, anyhow::Result<Vec<HistorySearchHit>>>;

    /// Deletes a message range from a companion's timeline, stashing the
    /// pair for restore and advancing `timeline_epoch`.
    fn timeline_forget(
        &self,
        companion_id: &CompanionId,
        start_message_id: &MessageId,
        end_message_id: &MessageId,
    ) -> BoxFuture<'_, anyhow::Result<TimelineEditOutcome>>;

    /// Restores a previously forgotten message range and advances
    /// `timeline_epoch`.
    fn timeline_restore(
        &self,
        companion_id: &CompanionId,
        start_message_id: &MessageId,
        end_message_id: &MessageId,
    ) -> BoxFuture<'_, anyhow::Result<TimelineEditOutcome>>;

    /// Emits a stimulus into the attention layer. Only for plugins that
    /// declared `stimulus_sources: true`.
    fn emit_stimulus(&self, stimulus: Stimulus) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Runs one tool through the unified pipeline: hooks and approval
    /// included, whatever provides the tool.
    fn tool_call(
        &self,
        request: HostToolCallRequest,
    ) -> BoxFuture<'_, anyhow::Result<ToolCallOutput>>;

    /// Searches the available tools by name and description (progressive
    /// disclosure).
    fn tool_search(
        &self,
        query: &str,
        limit: Option<u32>,
    ) -> BoxFuture<'_, anyhow::Result<Vec<ToolSearchHit>>>;

    /// Loads the full definitions of the named tools.
    fn tool_load(&self, names: &[String]) -> BoxFuture<'_, anyhow::Result<Vec<ToolDef>>>;

    /// Reports a work run's progress; the head relay it in the companion's
    /// words.
    fn work_report(&self, report: WorkReportInput) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Asks the person a question on behalf of a work run and waits for the
    /// answer.
    fn work_ask(&self, ask: WorkAskInput) -> BoxFuture<'_, anyhow::Result<WorkAskOutput>>;

    /// Saves the checkpoint state a work run hands to the next run or a
    /// restart.
    fn work_save_state(&self, save: WorkSaveStateInput) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Ends a work run with its result.
    fn work_finish(&self, finish: WorkFinishInput) -> BoxFuture<'_, anyhow::Result<()>>;

    /// The plugin's own data directory (`<state>/plugins-data/<id>/`), when
    /// the host gave the plugin one.
    fn data_dir(&self) -> Option<&Path>;
}

/// The single Host plugin contract. Built-in Rust plugins implement this
/// directly; the resident RPC adapter implements it by speaking JSON-RPC
/// over stdio, so the kernel cannot tell them apart.
///
/// Only [`HostPlugin::descriptor`] is required. Every capability method
/// defaults to an "unsupported" error, and the host only calls the methods
/// matching what the descriptor declares.
pub trait HostPlugin: Send + Sync {
    /// The single declaration the host registers at startup.
    fn descriptor(&self) -> PluginDescriptor;

    /// Called once when the plugin is enabled, with the host callback
    /// surface and the plugin's settings.
    fn initialize(
        &self,
        _context: Arc<dyn HostContext>,
        _settings: Map<String, Value>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Called when the plugin is disabled, updated or removed. The host
    /// waits for it before reclaiming the process.
    fn shutdown(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Runs one subscribed hook.
    fn invoke_hook(&self, _input: HookInput) -> BoxFuture<'_, anyhow::Result<HookOutput>> {
        Box::pin(async { Err(unsupported("hook/invoke")) })
    }

    /// Continues a call that a `before_tool` hook suspended, once the
    /// interaction was answered.
    fn resume_interaction(
        &self,
        _input: ResumeInteractionInput,
    ) -> BoxFuture<'_, anyhow::Result<ResumeInteractionOutput>> {
        Box::pin(async { Err(unsupported("hook/resume_interaction")) })
    }

    /// Executes one of the plugin's own tools.
    fn call_tool(&self, _call: PluginToolCall) -> BoxFuture<'_, anyhow::Result<ToolCallOutput>> {
        Box::pin(async { Err(unsupported("tool/call")) })
    }

    /// Runs one `POST /v1/plugins/{id}/action` action.
    fn invoke_action(&self, _action: &str, _params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
        Box::pin(async { Err(unsupported("action/invoke")) })
    }

    /// Lists the models one connection of this provider offers.
    fn provider_list_models(
        &self,
        _connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, anyhow::Result<Vec<ProviderModelInfo>>> {
        Box::pin(async { Err(unsupported("provider/list_models")) })
    }

    /// Runs one language call on one connection, streaming deltas to `sink`.
    fn provider_language(
        &self,
        _connection: &ProviderConnectionConfig,
        _request: LanguageRequest,
        _sink: Option<Arc<dyn LanguageDeltaSink>>,
    ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>> {
        Box::pin(async { Err(unsupported("provider/language")) })
    }

    /// Runs one embedding call on one connection.
    fn provider_embedding(
        &self,
        _connection: &ProviderConnectionConfig,
        _request: EmbeddingRequest,
    ) -> BoxFuture<'_, anyhow::Result<EmbeddingResponse>> {
        Box::pin(async { Err(unsupported("provider/embedding")) })
    }

    /// Runs one speech-to-text call on one connection.
    fn provider_stt(
        &self,
        _connection: &ProviderConnectionConfig,
        _request: SttRequest,
    ) -> BoxFuture<'_, anyhow::Result<SttResponse>> {
        Box::pin(async { Err(unsupported("provider/stt")) })
    }

    /// Runs one text-to-speech call on one connection.
    fn provider_tts(
        &self,
        _connection: &ProviderConnectionConfig,
        _request: TtsRequest,
    ) -> BoxFuture<'_, anyhow::Result<TtsResponse>> {
        Box::pin(async { Err(unsupported("provider/tts")) })
    }

    /// Checks that one connection is reachable and what it offers.
    fn provider_probe(
        &self,
        _connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, anyhow::Result<ProviderProbeResult>> {
        Box::pin(async { Err(unsupported("provider/probe")) })
    }

    /// Hands the host a local HTTP endpoint for the data plane of one
    /// connection, so streams bypass the control pipe.
    fn provider_open(
        &self,
        _connection: &ProviderConnectionConfig,
    ) -> BoxFuture<'_, anyhow::Result<ProviderEndpoint>> {
        Box::pin(async { Err(unsupported("provider/open")) })
    }

    /// Starts one run of a declared work harness.
    fn work_start(&self, _input: WorkStartInput) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(unsupported("work/start")) })
    }

    /// Feeds an additional instruction into a running work run.
    fn work_input(&self, _input: WorkInputRequest) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(unsupported("work/input")) })
    }

    /// Cancels a running work run.
    fn work_cancel(&self, _run_id: &WorkRunId) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async { Err(unsupported("work/cancel")) })
    }
}

/// The error every defaulted capability method answers with.
fn unsupported(method: &str) -> anyhow::Error {
    anyhow::anyhow!("plugin does not support {method}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::id::PluginId;
    use ene_domain::types::LocalizedText;
    use std::future::Future;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};

    /// Drives a future that is ready immediately (the default trait methods
    /// are) to completion without an async runtime.
    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = Box::pin(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    struct StubContext;

    impl HostContext for StubContext {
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

        fn storage_list(
            &self,
            _prefix: Option<&str>,
        ) -> BoxFuture<'_, anyhow::Result<Vec<String>>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn model_language(
            &self,
            _request: LanguageRequest,
            _sink: Option<Arc<dyn LanguageDeltaSink>>,
        ) -> BoxFuture<'_, anyhow::Result<LanguageResponse>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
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

        fn timeline_forget(
            &self,
            _companion_id: &CompanionId,
            _start_message_id: &MessageId,
            _end_message_id: &MessageId,
        ) -> BoxFuture<'_, anyhow::Result<TimelineEditOutcome>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn timeline_restore(
            &self,
            _companion_id: &CompanionId,
            _start_message_id: &MessageId,
            _end_message_id: &MessageId,
        ) -> BoxFuture<'_, anyhow::Result<TimelineEditOutcome>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn emit_stimulus(&self, _stimulus: Stimulus) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn tool_call(
            &self,
            _request: HostToolCallRequest,
        ) -> BoxFuture<'_, anyhow::Result<ToolCallOutput>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn tool_search(
            &self,
            _query: &str,
            _limit: Option<u32>,
        ) -> BoxFuture<'_, anyhow::Result<Vec<ToolSearchHit>>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn tool_load(&self, _names: &[String]) -> BoxFuture<'_, anyhow::Result<Vec<ToolDef>>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn work_report(&self, _report: WorkReportInput) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn work_ask(&self, _ask: WorkAskInput) -> BoxFuture<'_, anyhow::Result<WorkAskOutput>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn work_save_state(&self, _save: WorkSaveStateInput) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn work_finish(&self, _finish: WorkFinishInput) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin(async { Err(anyhow::anyhow!("stub")) })
        }

        fn data_dir(&self) -> Option<&Path> {
            None
        }
    }

    struct MinimalPlugin;

    impl HostPlugin for MinimalPlugin {
        fn descriptor(&self) -> PluginDescriptor {
            PluginDescriptor::new(
                PluginId::from("ene.minimal"),
                LocalizedText::Plain("minimal".to_owned()),
                "1.0.0",
                LocalizedText::Plain("test plugin".to_owned()),
            )
        }
    }

    #[test]
    fn host_context_is_object_safe() {
        let context: Arc<dyn HostContext> = Arc::new(StubContext);
        assert!(context.data_dir().is_none());
        let result = block_on(context.storage_get("k"));
        assert!(result.is_err());
    }

    #[test]
    fn minimal_plugin_defaults_to_unsupported() {
        let plugin: &dyn HostPlugin = &MinimalPlugin;
        assert_eq!(plugin.descriptor().id.as_str(), "ene.minimal");

        let context: Arc<dyn HostContext> = Arc::new(StubContext);
        assert!(block_on(plugin.initialize(context, Map::new())).is_ok());
        assert!(block_on(plugin.shutdown()).is_ok());
        assert!(
            block_on(plugin.invoke_hook(HookInput::OnCompanionDeleted(
                crate::hooks::OnCompanionDeletedInput {
                    companion_id: CompanionId::from("ene"),
                }
            )))
            .is_err()
        );
        assert!(
            block_on(plugin.call_tool(PluginToolCall {
                name: "t".to_owned(),
                arguments: Value::Null,
                scope: None,
            }))
            .is_err()
        );
        assert!(block_on(plugin.invoke_action("a", Value::Null)).is_err());
        assert!(block_on(plugin.work_cancel(&WorkRunId::new_uuid())).is_err());
    }

    #[test]
    fn work_start_input_roundtrips() -> anyhow::Result<()> {
        let input = WorkStartInput {
            session_id: WorkSessionId::new_uuid(),
            run_id: WorkRunId::new_uuid(),
            companion_id: CompanionId::from("ene"),
            instruction: "fix the build".to_owned(),
            origin: WorkOrigin::User,
            model_slot: Some("work.standard".to_owned()),
            available_tools: Vec::new(),
            prompt_tail: None,
            saved_state: Some(serde_json::json!({"step": 2})),
        };
        let value = serde_json::to_value(&input)?;
        assert_eq!(value["origin"], serde_json::json!("user"));
        assert_eq!(value["model_slot"], serde_json::json!("work.standard"));
        assert_eq!(serde_json::from_value::<WorkStartInput>(value)?, input);
        Ok(())
    }

    #[test]
    fn work_dtos_roundtrip() -> anyhow::Result<()> {
        let report = WorkReportInput {
            run_id: WorkRunId::new_uuid(),
            text: "half way".to_owned(),
            details: None,
        };
        assert_eq!(
            serde_json::from_value::<WorkReportInput>(serde_json::to_value(&report)?)?,
            report
        );
        let ask = WorkAskInput {
            run_id: WorkRunId::new_uuid(),
            question: "which file?".to_owned(),
            choices: vec!["a".to_owned(), "b".to_owned()],
        };
        assert_eq!(
            serde_json::from_value::<WorkAskInput>(serde_json::to_value(&ask)?)?,
            ask
        );
        let answer = WorkAskOutput {
            answer: "a".to_owned(),
            choice_id: Some("0".to_owned()),
        };
        assert_eq!(
            serde_json::from_value::<WorkAskOutput>(serde_json::to_value(&answer)?)?,
            answer
        );
        let finish = WorkFinishInput {
            run_id: WorkRunId::new_uuid(),
            status: WorkFinishStatus::Completed,
            summary: "done".to_owned(),
            result: None,
        };
        let value = serde_json::to_value(&finish)?;
        assert_eq!(value["status"], serde_json::json!("completed"));
        assert_eq!(serde_json::from_value::<WorkFinishInput>(value)?, finish);
        Ok(())
    }

    #[test]
    fn delta_sink_receives_deltas() {
        struct Collector(std::sync::Mutex<Vec<LanguageDelta>>);
        impl LanguageDeltaSink for Collector {
            fn on_delta(&self, delta: LanguageDelta) {
                if let Ok(mut deltas) = self.0.lock() {
                    deltas.push(delta);
                }
            }
        }
        let collector = Collector(std::sync::Mutex::new(Vec::new()));
        collector.on_delta(LanguageDelta::Text {
            text: "hi".to_owned(),
        });
        let deltas = collector.0.lock().expect("lock holds");
        assert_eq!(deltas.len(), 1);
    }
}
