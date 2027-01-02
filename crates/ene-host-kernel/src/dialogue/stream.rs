//! The streamed reply: the sink the provider's deltas are published through,
//! the round loop that calls the model and runs the internal tools until the
//! model answers in words, and the messages the loop hands back and forth.

use super::{StreamState, ToolRun, TurnContext, record_step, step_json};
use crate::{
    KernelInner,
    error::{KernelError, KernelResult},
    models::{LanguageCall, SLOT_LANGUAGE},
};
use ene_domain::{
    expression::ParsedChunk,
    id::{BlobId, TurnId},
    types::{ErrorReason, ModelPriority},
};
use ene_plugin_abi::{
    hooks::ToolCallOutput,
    model::{
        FinishReason, Message, ToolCall, ToolChoice, ToolResult, ToolResultContent, UserContent,
        blob_reference,
    },
    rpc::delta_channel,
};
use ene_protocol::control::TurnPhase;
use ene_store::turns::TurnStepKind;
use parking_lot::Mutex;
use std::sync::Arc;

use super::tools::run_tool;

/// How many tool round trips a turn may take before it must answer.
const MAX_TOOL_ROUNDS: u32 = 8;

/// One reply's stream, split as it arrives and passed on as it is heard.
pub(super) struct TurnSink {
    pub(super) inner: Arc<KernelInner>,
    pub(super) state: Mutex<StreamState>,
    pub(super) turn_id: TurnId,
    /// Only a gesture is shown: the text the model writes goes nowhere, while
    /// the expressions it asks for still reach the presence.
    pub(super) gesture_only: bool,
}

impl TurnSink {
    /// One piece of the answer, as the provider streamed it.
    fn on_text(&self, text: &str) {
        let chunk = {
            let mut state = self.state.lock();
            state.seen_text |= !text.is_empty();
            state.parser.push(text)
        };
        self.publish(chunk);
    }

    fn publish(&self, chunk: ParsedChunk) {
        // Something is about to be shown, so the turn is talking rather than
        // thinking: the phase frame goes first.
        let shows =
            (!chunk.display.is_empty() && !self.gesture_only) || !chunk.expressions.is_empty();
        if shows && !std::mem::replace(&mut self.state.lock().speaking, true) {
            let turn_id = self.turn_id.clone();
            self.inner
                .with_state(|state| state.set_turn_phase(&turn_id, TurnPhase::Speaking));
        }
        if !chunk.display.is_empty() && !self.gesture_only {
            self.state.lock().display.push_str(&chunk.display);
            let turn_id = self.turn_id.clone();
            let text = chunk.display.clone();
            self.inner
                .with_state(|state| state.turn_text(&turn_id, &text));
        }
        if !chunk.expressions.is_empty() {
            let turn_id = self.turn_id.clone();
            let expressions = chunk.expressions;
            self.inner
                .with_state(|state| state.turn_expressions(&turn_id, expressions));
        }
    }

    /// Takes whatever the parser still holds at the end of the reply.
    pub(super) fn flush(&self) {
        let tail = self.state.lock().parser.finish();
        self.publish(tail);
    }

    /// Whether the provider streamed anything in the round that just ended.
    fn take_streamed(&self) -> bool {
        std::mem::replace(&mut self.state.lock().seen_text, false)
    }
}

/// The task that publishes one round's streamed deltas as they arrive, aborted
/// if it is dropped before it finishes.
///
/// A turn can be stopped or time out while the provider is still streaming, so
/// the drain must not outlive the round it belongs to: dropping the guard
/// aborts it, and [`DrainGuard::finish`] waits for the last delta instead.
#[derive(Debug)]
struct DrainGuard(Option<tokio::task::JoinHandle<()>>);

impl DrainGuard {
    /// Starts publishing what `drain` reads into the turn's sink.
    fn spawn(drain: impl std::future::Future<Output = ()> + Send + 'static) -> Self {
        Self(Some(tokio::spawn(drain)))
    }

    /// Waits for the last buffered delta, so the round is flushed whole.
    async fn finish(mut self) {
        if let Some(task) = self.0.take() {
            drop(task.await);
        }
    }
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// Streams the reply, running internal tools until the model answers in words.
pub(super) async fn stream_reply(
    inner: &Arc<KernelInner>,
    context: &TurnContext<'_>,
    messages: &mut Vec<Message>,
) -> KernelResult<Vec<ToolRun>> {
    let plan = context.plan;
    let prepared = context.prepared;
    let cancel = context.cancel;
    // The router resolves the slot again on every call, so a history that was
    // built for a local model stays on a local connection even when the
    // assignment moves to a cloud one in the middle of the turn.
    let local_only = plan.local_only || prepared.history.local_only;
    let mut runs = Vec::new();
    let mut retried = false;
    let mut round = 0;
    // The reason the final answer ended with, carried out of the loop so a
    // reply that never became visible can be told from a deliberate silence.
    let final_reason = 'rounds: loop {
        // The tool list stays in place and only the choice changes, so the
        // prefix cache survives the last round.
        let final_round = round == MAX_TOOL_ROUNDS;
        round += 1;
        let cache_prefix_end = (messages.len() >= 2).then(|| messages.len() - 2);
        // One channel per round: the deltas of the round reach the sink as the
        // provider writes them, and the drain ends with them.
        let (delta_tx, mut delta_rx) = delta_channel();
        let drain_sink = Arc::clone(context.sink);
        let drain = DrainGuard::spawn(async move {
            while let Ok(Some(text)) = delta_rx.recv().await {
                drain_sink.on_text(&text);
            }
        });
        let recalled = inner
            .router
            .language_with(
                LanguageCall {
                    slot: SLOT_LANGUAGE,
                    companion_id: Some(&plan.companion_id),
                    messages: messages.clone(),
                    tools: prepared.tools.clone(),
                    tool_choice: if final_round {
                        ToolChoice::None
                    } else {
                        ToolChoice::Auto
                    },
                    output_schema: None,
                    reasoning: None,
                    max_tokens: None,
                    temperature: None,
                    priority: ModelPriority::Interactive,
                    local_only,
                    cache_prefix_end,
                    delta_tx: Some(delta_tx),
                },
                cancel,
            )
            .await;
        // Every delta the round produced is published before the answer is read
        // or the turn ends, so nothing is left half-shown and no task is left
        // behind.
        drain.finish().await;
        let (model, response) = match recalled {
            Ok(answer) => answer,
            // An expired reasoning signature looks like this: the signatures go
            // and the same call is sent once more
            // ([models](docs/design/models.md) 7-2).
            Err(error) if !retried && error.reason == ErrorReason::UnsupportedInput => {
                if !strip_native_history(messages) {
                    return Err(error);
                }
                retried = true;
                tracing::info!(
                    companion = %plan.companion_id,
                    "the provider refused a replayed signature, so the history is sent without one"
                );
                continue;
            }
            Err(error) => return Err(error),
        };
        // From here the round is the turn's own, so a reply cut off inside it
        // says which connection and model it was answering on.
        context.sink.state.lock().round_model =
            Some((model.connection.id.clone(), model.model_id.clone()));
        if !context.sink.take_streamed() && !response.text().is_empty() {
            context.sink.on_text(&response.text());
        }
        record_step(
            inner,
            context.sink,
            context.turn_id,
            TurnStepKind::Response,
            step_json(&response.message),
            Some(&model),
        )
        .await;
        let calls = response.tool_calls();
        if calls.is_empty() {
            break 'rounds response.finish_reason.clone();
        }
        if final_round {
            // The tools are already forbidden, so a call now is the model
            // choosing silence: answering nothing would look like a reply.
            if !context.emitted() {
                return Err(KernelError::unavailable(
                    "the model kept calling tools instead of answering",
                ));
            }
            break 'rounds response.finish_reason.clone();
        }
        messages.push(Message::Assistant(response.message.clone()));
        for call in &calls {
            let output = run_tool(inner, context, call, cancel).await;
            runs.push(ToolRun {
                name: call.function.name.as_str().to_owned(),
                arguments: call.function.arguments_value(),
                output: output.text.clone(),
            });
            let tool_message = tool_result_message(call, output);
            record_step(
                inner,
                context.sink,
                context.turn_id,
                TurnStepKind::ToolResult,
                step_json(&tool_message),
                Some(&model),
            )
            .await;
            messages.push(tool_message);
        }
    };
    // A model that spent its whole output limit before one visible word answered
    // nothing: fail, so the person's text comes back. A deliberate `[[silent]]`
    // answer still completes.
    if final_reason == Some(FinishReason::Length) && !context.emitted() {
        return Err(KernelError::unavailable(
            "the model used its whole output limit before answering",
        ));
    }
    Ok(runs)
}

/// The person's own input message, exactly as the model reads it: the text and
/// the images of the stimulus, each image named by its blob. The turn records
/// this one, so a later turn replays the question the way it was asked.
pub(super) fn input_message(text: &str, blob_ids: &[BlobId]) -> Message {
    Message::User {
        content: std::iter::once(UserContent::text(text))
            .chain(blob_ids.iter().map(blob_reference))
            .collect(),
    }
}

/// Attaches the images of this stimulus to the latest input, which is the one
/// message they belong to.
pub(super) fn append_images(messages: &mut [Message], blob_ids: &[BlobId]) {
    if blob_ids.is_empty() {
        return;
    }
    let Some(Message::User { content }) = messages.last_mut() else {
        return;
    };
    content.extend(blob_ids.iter().map(blob_reference));
}

/// Removes the provider items from every replayed answer, and answers whether
/// there was any to remove.
fn strip_native_history(messages: &mut [Message]) -> bool {
    let mut stripped = false;
    for message in messages.iter_mut() {
        let Message::Assistant(assistant) = message else {
            continue;
        };
        stripped |= assistant
            .content
            .iter()
            .any(|content| content.native_item().is_some());
        *assistant = super::history::without_native(assistant);
    }
    stripped
}

/// The user message that hands one tool result back to the model.
fn tool_result_message(call: &ToolCall, output: ToolCallOutput) -> Message {
    Message::User {
        content: vec![UserContent::ToolResult(ToolResult {
            call: call.id.clone(),
            name: call.function.name.clone(),
            content: vec![ToolResultContent::text(output.text)],
            is_error: output.is_error,
        })],
    }
}
