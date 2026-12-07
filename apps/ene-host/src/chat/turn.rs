//! The spawned half of a dialogue turn: generation, delta streaming and the
//! embedding recall that narrows the prompt.
//!
//! Nothing here touches the actor directly. The runner owns clones of what it
//! needs and reaches the single actor through `Host::call`, which is what keeps
//! a long generation off the actor thread.

use super::dialogue::{SpeculativePlan, dynamic, speculative_plan};
use super::*;
use crate::voice::PreparedSpeech;
use crate::voice::latency::TurnTrace;
use anyhow::Context as _;
use ene_core::speech_chunker::SpeechChunker;
use rig_core::{completion::CompletionResponse, message::StopReason};
use std::sync::Arc;
use std::time::Duration;

/// How long a turn waits for the embedding recall before it answers from the
/// lexical memories it already has.
const RECALL_TIMEOUT: Duration = Duration::from_millis(250);

/// The recall answer a speculative turn hands the committed one.
type RecallRx = tokio::sync::oneshot::Receiver<Option<Vec<w::Memory>>>;

/// The character sequence a grouped companion opens with to stay silent.
const SILENT_PREFIX: &str = "<silent/>";

/// How much of a reply a grouped companion must write before the host knows it
/// is not opening with [`SILENT_PREFIX`].
const SILENT_PREFIX_LEN: usize = 9;

/// What a spawned dialogue turn needs from the actor it was started on. It owns
/// clones, and the model roles resolved before it was spawned, so the turn can
/// retrieve, generate and report without holding the actor, whose single
/// thread must stay free.
pub(super) struct TurnRunner {
    pub(super) host: Host,
    pub(super) models: crate::model::Models,
    pub(super) db: sqlx::SqlitePool,
    pub(super) dialogue: (w::ModelSelection, w::Connection),
    pub(super) embedding: Option<(w::ModelSelection, w::Connection)>,
}

impl TurnRunner {
    /// Retrieves the memories this turn may recall, then generates the reply.
    ///
    /// The model, the device capabilities, the recall and the speech engine are
    /// all resolved at once: each of them is a round-trip the first clause would
    /// otherwise wait for one after another.
    pub(super) async fn reply(
        &self,
        dialogue: &Arc<Dialogue>,
        context: &mut Conversation,
        trace: Option<Arc<parking_lot::Mutex<TurnTrace>>>,
        speculative: Option<SpeculativeTurn>,
    ) -> Result<(String, bool, crate::model::TurnUsage)> {
        let mut speculative = speculative
            .filter(|turn| turn.companion_id == dialogue.companion && turn.text == context.input);
        let ConsumedSpeculation {
            recall: recalled,
            draft,
        } = match speculative.as_mut() {
            Some(turn) => turn.consume(),
            None => ConsumedSpeculation {
                recall: None,
                draft: None,
            },
        };
        let drafted = draft.is_some();
        let Resolved {
            model,
            tools,
            speech,
        } = Box::pin(self.prepare(dialogue, context, recalled, &trace)).await?;
        let dynamic = dynamic(
            &context.state,
            &context.memories,
            context.observation.as_ref(),
            &context.notices,
        )?;
        let (output, receive) = tokio::sync::mpsc::channel::<Option<String>>(32);
        let progress = (dialogue.trigger != Trigger::Schedule).then_some(output);
        let speaker = Speaker::new(speech, trace.clone());
        let (generation, observed) = tokio::join!(
            generate(
                dialogue,
                Generation {
                    host: &self.host,
                    model: &model,
                    tools,
                    prompt: context.prompt(&dynamic),
                    progress,
                    draft,
                },
            ),
            observe_reply(&self.host, dialogue, receive, speaker, drafted),
        );
        let (reply, usage) = generation?;
        if dialogue.deferred.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(invalid("scheduled work needs a configured work model"));
        }
        if let Some(trace) = &trace {
            trace.lock().emit();
        }
        Ok((reply, observed.streamed, usage))
    }

    /// Resolves everything the first clause waits for, concurrently.
    async fn prepare(
        &self,
        dialogue: &Arc<Dialogue>,
        context: &mut Conversation,
        recalled: Option<RecallRx>,
        trace: &Option<Arc<parking_lot::Mutex<TurnTrace>>>,
    ) -> Result<Resolved> {
        let (selection, connection) = self.dialogue.clone();
        let cancel = &dialogue.cancel;
        let (model, tools, retrieved, speech) = tokio::join!(
            self.models.model(selection, connection),
            super::capabilities::definitions(&self.host, &dialogue.companion),
            self.retrieve(dialogue, context, recalled, trace),
            self.speech(dialogue, cancel),
        );
        retrieved?;
        Ok(Resolved {
            model: model?,
            tools: tools?,
            speech,
        })
    }

    /// Resolves and warms the engine this turn speaks through.
    ///
    /// A turn that will not speak resolves nothing, and one that cannot prepare
    /// its engine speaks through the ordinary path instead.
    async fn speech(
        &self,
        dialogue: &Arc<Dialogue>,
        cancel: &CancellationToken,
    ) -> Option<PreparedSpeech> {
        if dialogue.trigger == Trigger::Schedule {
            return None;
        }
        let companion = dialogue.companion.clone();
        let setup = self
            .host
            .call(move |actor| {
                let companion = companion.clone();
                Box::pin(async move { crate::voice::speech_setup(actor, &companion).await })
            })
            .await
            .ok()??;
        let prepared = crate::voice::prepare_speech(&self.models, &self.db, setup, cancel).await;
        if let Err(error) = &prepared {
            tracing::debug!(%error, "the speech engine was not prepared");
        }
        prepared.ok()
    }

    /// Replaces the turn's memories with the ones the embedding role recalled.
    /// A missing role, a provider error or a slow answer leaves the lexical
    /// memories standing, so recall degrades instead of failing the turn.
    async fn retrieve(
        &self,
        dialogue: &Arc<Dialogue>,
        context: &mut Conversation,
        recalled: Option<RecallRx>,
        trace: &Option<Arc<parking_lot::Mutex<TurnTrace>>>,
    ) -> Result<()> {
        let speculation = match recalled {
            Some(receiver) => tokio::time::timeout(RECALL_TIMEOUT, receiver)
                .await
                .ok()
                .and_then(Result::ok)
                .flatten(),
            None => None,
        };
        let (memories, speculative_hit) = match speculation {
            Some(memories) => (memories, true),
            None => (self.recall(dialogue, context).await, false),
        };
        if let Some(trace) = trace {
            trace.lock().retrieve_done(speculative_hit);
        }
        let companion = dialogue.companion.clone();
        context.memories = self
            .host
            .call(move |actor| {
                Box::pin(async move {
                    crate::memory::visible_memories(actor, &companion, memories, false).await
                })
            })
            .await?;
        Ok(())
    }

    /// The embedding role's answer, or the lexical memories when the role is
    /// missing, the provider fails or the answer comes too late.
    async fn recall(&self, dialogue: &Arc<Dialogue>, context: &mut Conversation) -> Vec<w::Memory> {
        let retrieval = async {
            let (selection, connection) = self
                .embedding
                .clone()
                .context("embedding role unavailable")?;
            let model = self.models.model(selection, connection).await?;
            crate::memory::vectors::recall(
                &self.db,
                &model,
                &dialogue.companion,
                &context.input,
                &context.memories,
                &dialogue.cancel,
            )
            .await
        };
        match tokio::time::timeout(RECALL_TIMEOUT, retrieval).await {
            Ok(Ok(memories)) => memories,
            _ => std::mem::take(&mut context.memories),
        }
    }
}

/// The three answers the first clause waits for.
struct Resolved {
    model: crate::model::Model,
    tools: Vec<ToolDefinition>,
    speech: Option<PreparedSpeech>,
}

/// What one ordinary generation runs with.
struct Generation<'a> {
    host: &'a Host,
    model: &'a crate::model::Model,
    tools: Vec<ToolDefinition>,
    prompt: Prompt<'a>,
    progress: Option<tokio::sync::mpsc::Sender<Option<String>>>,
    draft: Option<Draft>,
}

/// Streams one reply, forwarding its clauses to the listener as they arrive.
///
/// A speculative draft already streamed the answer the committed turn would
/// have asked for, so a draft that needed no tool call is handed over as it is;
/// one that wanted a tool is dropped, and the turn answers through the ordinary
/// path without ever publishing the draft's call.
async fn generate(
    dialogue: &Arc<Dialogue>,
    mut generation: Generation<'_>,
) -> Result<(String, crate::model::TurnUsage)> {
    if let Some(draft) = generation.draft.take() {
        match take_draft(draft, &generation.progress, &dialogue.cancel).await {
            Some(drafted) => {
                return Ok((
                    drafted.text,
                    crate::model::TurnUsage {
                        budget: generation.model.budget(),
                        tokens: drafted.tokens,
                    },
                ));
            }
            None => {
                // The listener drops what the draft said: the turn answers
                // afresh, and only it may publish a tool call.
                if let Some(progress) = &generation.progress {
                    let _closed = progress.send(None).await;
                }
            }
        }
    }
    let reply = generation
        .model
        .respond(
            generation.prompt,
            generation.tools,
            &dialogue.cancel,
            generation.progress,
            |call| execute_tool(generation.host.clone(), dialogue.clone(), call),
        )
        .await?;
    Ok((reply.text, reply.usage))
}

/// Forwards a draft's buffered deltas. `false` when the turn was cancelled, or
/// the listener left and the draft has nobody left to write to.
async fn forward_draft(
    draft: &mut Draft,
    progress: &tokio::sync::mpsc::Sender<Option<String>>,
    cancel: &CancellationToken,
) -> bool {
    loop {
        let delta = tokio::select! {
            () = cancel.cancelled() => return false,
            delta = draft.deltas.recv() => delta,
        };
        let Some(delta) = delta else { return true };
        if progress.send(delta).await.is_err() {
            return false;
        }
    }
}

/// Forwards a draft's buffered deltas, then its answer.
///
/// `None` means the draft wants a tool call or failed, which the committed turn
/// answers for itself.
async fn take_draft(
    mut draft: Draft,
    progress: &Option<tokio::sync::mpsc::Sender<Option<String>>>,
    cancel: &CancellationToken,
) -> Option<DraftReply> {
    let Some(progress) = progress else {
        return None;
    };
    if !forward_draft(&mut draft, progress, cancel).await {
        return None;
    }
    match draft.done.await {
        Ok(Ok(reply)) => reply,
        Ok(Err(error)) => {
            tracing::debug!(%error, "the speculative draft failed");
            None
        }
        Err(error) => {
            tracing::debug!(%error, "the speculative draft stopped");
            None
        }
    }
}

/// What one reply's observation produced.
struct Observed {
    /// Whether any clause reached the speech engine.
    streamed: bool,
}

async fn observe_reply(
    host: &Host,
    dialogue: &Arc<Dialogue>,
    mut receive: tokio::sync::mpsc::Receiver<Option<String>>,
    mut speaker: Speaker,
    speculative: bool,
) -> Observed {
    let mut chunker = SpeechChunker::new();
    let mut silent = String::new();
    let mut first = true;
    while let Some(delta) = receive.recv().await {
        let cleared = delta.is_none();
        if cleared {
            speaker.reset();
            chunker.reset();
        }
        let text = visible_delta(
            dialogue.trigger,
            cleared,
            &mut silent,
            delta.unwrap_or_default(),
        );
        let Some(text) = text else { continue };
        if first && !text.is_empty() {
            first = false;
            speaker.first_token(speculative);
        }
        if !follows(host, dialogue, text.clone(), cleared).await {
            break;
        }
        if cleared {
            continue;
        }
        for chunk in chunker.push(&text) {
            if !speaker.send(host, dialogue, chunk).await {
                return Observed {
                    streamed: speaker.streamed,
                };
            }
        }
    }
    // A reply that ended without punctuation still speaks: the listener hears
    // the last clause instead of waiting for a boundary that never came.
    if let Some(rest) = chunker.finish()
        && !speaker.send(host, dialogue, rest).await
    {
        tracing::debug!("the speech queue closed before the last clause");
    }
    Observed {
        streamed: speaker.streamed,
    }
}

/// The text a client sees for one delta, after a grouped companion's silent
/// prefix has been held back until it is known not to be one.
fn visible_delta(
    trigger: Trigger,
    cleared: bool,
    silent: &mut String,
    text: String,
) -> Option<String> {
    if trigger != Trigger::Group || silent.len() >= SILENT_PREFIX_LEN {
        return Some(text);
    }
    silent.push_str(&text);
    if !cleared && SILENT_PREFIX.starts_with(silent.trim()) {
        return None;
    }
    Some(silent.clone())
}

/// Publishes one delta, and reports whether the turn still owns its companion.
async fn follows(host: &Host, dialogue: &Arc<Dialogue>, text: String, cleared: bool) -> bool {
    let dialogue = dialogue.clone();
    let result = host
        .call(move |actor| {
            Box::pin(async move {
                if !actor.is_current_turn(&dialogue) || (!cleared && !actor.claim(&dialogue).await)
                {
                    return Ok(false);
                }
                actor.emit_delta(w::TextDelta {
                    companion_id: dialogue.companion.clone(),
                    turn_id: dialogue.turn.clone(),
                    text,
                    reset: cleared,
                    ..Default::default()
                });
                Ok(true)
            })
        })
        .await;
    matches!(result, Ok(true))
}

/// The speech side of one reply: the utterance it streams clauses to, opened
/// with the engine the turn already prepared.
struct Speaker {
    queue: Option<tokio::sync::mpsc::Sender<String>>,
    prepared: Option<PreparedSpeech>,
    trace: Option<Arc<parking_lot::Mutex<TurnTrace>>>,
    attempted: bool,
    streamed: bool,
}

impl Speaker {
    fn new(
        prepared: Option<PreparedSpeech>,
        trace: Option<Arc<parking_lot::Mutex<TurnTrace>>>,
    ) -> Self {
        Self {
            queue: None,
            prepared,
            trace,
            attempted: false,
            streamed: false,
        }
    }

    /// Records the model's first token, with whether a draft wrote it.
    fn first_token(&self, speculative: bool) {
        if let Some(trace) = &self.trace {
            trace.lock().llm_first_token(speculative);
        }
    }

    /// Hands `chunk` to the utterance, opening it on the first clause.
    ///
    /// `false` means the utterance closed, so the reply has nobody to speak to.
    async fn send(&mut self, host: &Host, dialogue: &Arc<Dialogue>, chunk: String) -> bool {
        if !self.attempted {
            self.attempted = true;
            let prepared = self.prepared.take();
            let trace = self.trace.clone();
            let companion = dialogue.companion.clone();
            self.queue = host
                .call(move |actor| {
                    let companion = companion.clone();
                    Box::pin(async move {
                        crate::voice::speech_queue_with(actor, &companion, prepared, trace).await
                    })
                })
                .await
                .ok()
                .flatten();
        }
        let Some(queue) = &self.queue else {
            return true;
        };
        if !self.streamed {
            self.streamed = true;
            if let Some(trace) = &self.trace {
                trace.lock().first_clause_queued(chunk.chars().count());
            }
        }
        queue.send(chunk).await.is_ok()
    }

    /// Drops the utterance whose reply a tool call replaced, so the next answer
    /// opens one of its own.
    fn reset(&mut self) {
        self.queue = None;
        self.attempted = false;
    }
}

/// The streaming half of a speculative answer.
struct Draft {
    deltas: tokio::sync::mpsc::Receiver<Option<String>>,
    done: tokio::task::JoinHandle<Result<Option<DraftReply>>>,
}

/// The answer a speculative draft streamed, and the tokens it spent.
struct DraftReply {
    text: String,
    tokens: usize,
}

/// The recall and the draft a committed turn takes over from its speculation.
struct ConsumedSpeculation {
    recall: Option<RecallRx>,
    draft: Option<Draft>,
}

/// A draft of the answer one spoken turn will give, started before the client
/// commits so the committed turn starts from a warm cache.
///
/// It never publishes a tool call: a draft that wants one stops where it is, and
/// the committed turn takes the ordinary path, so an approval is still bound to
/// the turn that asked for it.
pub(crate) struct SpeculativeTurn {
    pub(crate) companion_id: String,
    pub(crate) text: String,
    recall: Option<RecallRx>,
    draft: Option<Draft>,
    cancel: CancellationToken,
    taken: bool,
}

impl SpeculativeTurn {
    /// Takes the recall and the draft the committed turn reuses.
    fn consume(&mut self) -> ConsumedSpeculation {
        self.taken = true;
        ConsumedSpeculation {
            recall: self.recall.take(),
            draft: self.draft.take(),
        }
    }
}

impl Drop for SpeculativeTurn {
    fn drop(&mut self) {
        // A draft nobody committed stops here: its tokens are worth nothing to
        // the listener, and the engine behind it should be free again.
        if !self.taken {
            self.cancel.cancel();
        }
    }
}

/// Starts the work one committed turn would do first, before it is committed.
///
/// The recall runs first because the draft's prompt is built from its answer;
/// both run against the same provider the committed turn would have used.
pub(crate) async fn start_speculative_turn(
    host: &Host,
    companion: w::Companion,
    text: String,
) -> Result<SpeculativeTurn> {
    let companion_id = companion.id.clone();
    let planned = text.clone();
    let plan = host
        .call(move |actor| {
            let companion = companion.clone();
            Box::pin(async move { speculative_plan(actor, &companion, planned).await })
        })
        .await?;
    let mut tools = dialogue_tools(Trigger::Group)?;
    tools.extend(super::capabilities::definitions(host, &companion_id).await?);
    let cancel = host.shutdown.child_token();
    let (recall, recalled) = tokio::sync::oneshot::channel();
    let (deltas, streamed) = tokio::sync::mpsc::channel(32);
    let draft = tokio::spawn(draft(DraftRequest {
        plan,
        tools,
        text: text.clone(),
        host: host.clone(),
        cancel: cancel.clone(),
        recall,
        deltas,
    }));
    Ok(SpeculativeTurn {
        companion_id,
        text,
        recall: Some(recalled),
        draft: Some(Draft {
            deltas: streamed,
            done: draft,
        }),
        cancel,
        taken: false,
    })
}

/// What the draft of one speculative answer runs with.
struct DraftRequest {
    plan: SpeculativePlan,
    tools: Vec<ToolDefinition>,
    text: String,
    host: Host,
    cancel: CancellationToken,
    recall: tokio::sync::oneshot::Sender<Option<Vec<w::Memory>>>,
    deltas: tokio::sync::mpsc::Sender<Option<String>>,
}

/// Recalls, then drafts the answer a committed turn would give.
async fn draft(request: DraftRequest) -> Result<Option<DraftReply>> {
    let DraftRequest {
        mut plan,
        tools,
        text,
        host,
        cancel,
        recall,
        deltas,
    } = request;
    let memories = speculate_recall(&plan, &text, &cancel).await;
    let recalled = memories.is_some();
    let _closed = recall.send(memories);
    if !recalled {
        return Ok(None);
    }
    let companion = plan.companion_id.clone();
    let candidates = plan.context.memories.clone();
    if let Ok(memories) = host
        .call(move |actor| {
            Box::pin(async move {
                crate::memory::visible_memories(actor, &companion, candidates, false).await
            })
        })
        .await
    {
        plan.context.memories = memories;
    }
    let context = &plan.context;
    let dynamic = dynamic(
        &context.state,
        &context.memories,
        context.observation.as_ref(),
        &context.notices,
    )?;
    let (selection, connection) = plan.dialogue.clone();
    let model = plan.models.model(selection, connection).await?;
    let (asked, estimated) = model.draft_request(context.prompt(&dynamic), tools)?;
    let response = tokio::select! {
        () = cancel.cancelled() => return Ok(None),
        response = model.reply(&asked, Some(&deltas)) => response?,
    };
    match response.stop() {
        StopReason::Stop | StopReason::Length => Ok(Some(DraftReply {
            text: response.text(),
            tokens: tokens_of(&response, estimated),
        })),
        // A draft that wants a tool hands nothing over: the committed turn asks
        // again, and only it may publish a call.
        _ => Ok(None),
    }
}

/// The tokens a streamed answer reports, or the estimate the request carried.
fn tokens_of(response: &CompletionResponse, estimated: usize) -> usize {
    response
        .usage
        .total_tokens
        .or(response.usage.input_tokens)
        .and_then(|tokens| usize::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0)
        .unwrap_or(estimated)
}

/// The memories the draft's prompt will carry, or `None` when the recall is not
/// worth waiting for and the committed turn should make its own.
async fn speculate_recall(
    plan: &SpeculativePlan,
    text: &str,
    cancel: &CancellationToken,
) -> Option<Vec<w::Memory>> {
    let (selection, connection) = plan.embedding.clone()?;
    let recall = async {
        let model = plan.models.model(selection, connection).await?;
        crate::memory::vectors::recall(
            &plan.db,
            &model,
            &plan.companion_id,
            text,
            &plan.context.memories,
            cancel,
        )
        .await
    };
    match tokio::time::timeout(RECALL_TIMEOUT, recall).await {
        Ok(Ok(memories)) => Some(memories),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A voice turn that opens with [`SILENT_PREFIX`] shows the client none of
    /// it, however the model streams the sequence.
    #[test]
    fn a_silent_prefix_on_a_voice_turn_is_never_shown() {
        let mut silent = String::new();
        for piece in ["<sile", "nt", "/>"] {
            assert_eq!(
                visible_delta(Trigger::Group, false, &mut silent, (*piece).into()),
                None,
                "the silent prefix must stay invisible"
            );
        }
        assert_eq!(silent.trim(), SILENT_PREFIX);
        // The next reply through the same listener is not held back: the
        // buffer only hides what could still become a silent prefix.
        let after = visible_delta(Trigger::Group, false, &mut silent, "はい".into());
        assert_eq!(after.as_deref(), Some("はい"));
    }

    /// A reply that opens differently is shown from its first delta on, and a
    /// turn that is not spoken never holds anything back.
    #[test]
    fn an_ordinary_reply_is_shown_as_it_streams() {
        let mut spoken = String::new();
        let first = visible_delta(Trigger::Group, false, &mut spoken, "こんにちは".into());
        assert_eq!(first.as_deref(), Some("こんにちは"));
        let second = visible_delta(Trigger::Group, false, &mut spoken, "、えーと".into());
        assert_eq!(second.as_deref(), Some("、えーと"));
        let mut typed = String::new();
        assert_eq!(
            visible_delta(Trigger::User, false, &mut typed, "<silent".into()),
            Some("<silent".into())
        );
    }
}
