//! The spawned half of a dialogue turn: generation, delta streaming and the
//! embedding recall that narrows the prompt.
//!
//! Nothing here touches the actor directly. The runner owns clones of what it
//! needs and reaches the single actor through `Host::call`, which is what keeps
//! a long generation off the actor thread.

use super::dialogue::{
    HEAD_AFTER_QUICK_REPLY_INSTRUCTION, QUICK_REPLY_ECHO, QUICK_REPLY_INSTRUCTION, SpeculativePlan,
    dynamic, speculative_plan,
};
use super::*;
use crate::voice::PreparedSpeech;
use crate::voice::latency::TurnTrace;
use anyhow::Context as _;
use ene_core::speech_chunker::SpeechChunker;
use futures_util::FutureExt as _;
use rig_core::{completion::CompletionResponse, message::StopReason};
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long a turn waits for the embedding recall before it answers from the
/// lexical memories it already has.
const RECALL_TIMEOUT: Duration = Duration::from_millis(250);

/// The recall answer a speculative turn hands the committed one.
type RecallRx = tokio::sync::oneshot::Receiver<Option<Vec<w::Memory>>>;

/// The speech engine a turn is warming, which the first clause awaits.
///
/// The warm-up is one future both stages of a turn await: the quick reply opens
/// its utterance with it, and the head still has the same answer when the quick
/// reply never spoke, so neither pays for an engine of its own.
type PrepareRx =
    futures_util::future::Shared<futures_util::future::BoxFuture<'static, Option<PreparedSpeech>>>;

/// How many deltas a reply may queue for its publisher, so a model that streams
/// faster than the actor answers never stalls the turn.
const DELTA_QUEUE: usize = 32;

/// The character sequence a grouped companion opens with to stay silent.
const SILENT_PREFIX: &str = "<silent/>";

/// How much of a reply a grouped companion must write before the host knows it
/// is not opening with [`SILENT_PREFIX`].
const SILENT_PREFIX_LEN: usize = 9;

/// How long the quick reply may take before the head answers without it. A
/// quick reply that misses this budget is no longer a quick reply, so it is
/// discarded.
const QUICK_REPLY_TIMEOUT: Duration = Duration::from_millis(1500);

/// The most tokens one quick reply utterance may spend: a clause or two,
/// answered at once rather than composed.
const QUICK_REPLY_MAX_TOKENS: u64 = 80;

/// Which of a turn's two stages a streamed reply belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The head, which always answers and may use every tool.
    Head,
    /// The quick reply, which answers first and is never waited for.
    QuickReply,
}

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
    /// The fast model this turn opens with, when the companion has one.
    pub(super) quick_reply: Option<(w::ModelSelection, w::Connection)>,
    /// The engine this turn speaks through, resolved on the actor before the
    /// turn was spawned, so no stage of the turn resolves it again.
    pub(super) speech: Option<crate::voice::SpeechSetup>,
}

impl TurnRunner {
    /// Answers one spoken turn: the quick reply when this turn has one, then
    /// the head, which always answers.
    ///
    /// Both stages run in this one job, so the order the listener reads and
    /// hears them in is the order they ran in, and the turn's cancel token ends
    /// them both. The head's own preparation - its model, its tools and the
    /// embedding recall - runs while the quick reply answers, so the two stages
    /// share the wait instead of adding it; only its request waits for the
    /// quick reply's text.
    pub(super) async fn answer(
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
        // The quick reply reads a snapshot of the conversation as it stands,
        // while the head's recall rewrites the live memories beside it. A turn
        // the head answers alone takes no snapshot at all.
        let answering = self.quick_reply.as_ref().map(|_| context.clone());
        // The engine both stages speak through is warmed here, once, before
        // either starts working: the quick reply's first clause and the head's
        // await the same warm-up instead of paying for one each. The head keeps
        // its own handle on it, so a quick reply that never speaks leaves the
        // engine it was warmed for in the head's hands.
        let warm = self.start_speech(dialogue);
        let (quick_reply, resolved) = tokio::join!(
            self.quick_reply_stage(dialogue, answering.as_ref(), &trace, warm.clone()),
            self.prepare(dialogue, context, recalled, &trace),
        );
        let resolved = resolved?;
        let mut draft = draft;
        let mut speech = None;
        if let Some(spoken) = quick_reply {
            // The quick reply is carried beside the history, not in it: the
            // head answers the input the quick reply answered, and the quick
            // reply it already spoke follows that input inside the same
            // message.
            context.quick_reply = Some(spoken.text);
            speech = spoken.speech;
            // A draft wrote its answer before the quick reply said anything, so
            // it cannot answer for it.
            if let Some(turn) = speculative.as_mut() {
                turn.abandon();
            }
            draft = None;
        }
        let head = HeadAsk {
            resolved,
            draft,
            speech,
            warm,
        };
        self.head(dialogue, context, trace, head).await
    }

    /// Runs the quick reply stage and answers what it left for the head.
    ///
    /// The quick reply's text is persisted with the turn's own id and left in
    /// the head's history, so the head answers what the companion just said
    /// instead of repeating it.
    ///
    /// `warm` is the turn's one speech warm-up: the quick reply opens its
    /// utterance with it, and one the quick reply never opened stays with the
    /// head, which holds a handle of its own on the same warm-up.
    async fn quick_reply_stage(
        &self,
        dialogue: &Arc<Dialogue>,
        snapshot: Option<&Conversation>,
        trace: &Option<Arc<parking_lot::Mutex<TurnTrace>>>,
        warm: Option<PrepareRx>,
    ) -> Option<QuickReplySpoken> {
        // A turn the head answers alone has no quick reply to run.
        let context = snapshot?;
        let Some((text, speech)) = self.quick_reply(dialogue, context, trace, warm).await else {
            // Nothing of a quick reply the turn gave up on stays: the text it
            // already streamed is cleared, and the audio it queued stops where
            // it is.
            self.discard_quick_reply(dialogue).await;
            return None;
        };
        // The quick reply has been read and heard: the head opens a bubble of
        // its own rather than growing the one the quick reply streamed into.
        let _reset = follows(&self.host, dialogue, String::new(), true).await;
        Some(QuickReplySpoken { text, speech })
    }

    /// Drops what a quick reply that will not answer streamed before it was
    /// given up on: the bubble it grew and the utterance it opened.
    async fn discard_quick_reply(&self, dialogue: &Arc<Dialogue>) {
        let _reset = follows(&self.host, dialogue, String::new(), true).await;
        let companion = dialogue.companion.clone();
        let _stopped = self
            .host
            .call(move |actor| {
                Box::pin(async move {
                    crate::voice::stop_speech(actor, &companion);
                    Ok::<(), anyhow::Error>(())
                })
            })
            .await;
    }

    /// Answers at once with the quick reply model, streaming its text and
    /// speech.
    ///
    /// Answers the text it persisted and the utterance the head continues, or
    /// `None` when the quick reply had nothing to say, failed, or missed
    /// [`QUICK_REPLY_TIMEOUT`]: the head then answers on its own.
    async fn quick_reply(
        &self,
        dialogue: &Arc<Dialogue>,
        context: &Conversation,
        trace: &Option<Arc<parking_lot::Mutex<TurnTrace>>>,
        warm: Option<PrepareRx>,
    ) -> Option<(String, Option<tokio::sync::mpsc::Sender<String>>)> {
        let (selection, connection) = self.quick_reply.clone()?;
        let dynamic = quick_reply_prompt(context)?;
        let tools = self.quick_reply_tools(dialogue).await;
        let model = self
            .quick_reply_model(dialogue, (selection, connection))
            .await?;
        let streamed = self
            .quick_reply_output(
                dialogue,
                context,
                trace,
                QuickReplyAsk {
                    model: &model,
                    tools,
                    dynamic: &dynamic,
                },
                warm,
            )
            .await?;
        let text = quick_reply_text(&streamed.text)?;
        // The quick reply becomes the companion's own message only while this
        // turn is still the companion's current one.
        if !self.keep_quick_reply(dialogue, &text).await {
            return None;
        }
        Some((text, streamed.speech))
    }

    /// The tools a quick reply answer may use.
    ///
    /// Only the device's `body.*` gestures reach the quick reply: work,
    /// schedules, memories and skills are the head's. An execution still runs
    /// through the head's own path, so the approval a gesture needs is bound to
    /// this turn exactly as it always was.
    async fn quick_reply_tools(&self, dialogue: &Arc<Dialogue>) -> Vec<ToolDefinition> {
        super::capabilities::definitions_matching(&self.host, &dialogue.companion, |capability| {
            capability.name.starts_with("body.")
        })
        .await
        .unwrap_or_else(|error| {
            tracing::debug!(%error, "the quick reply answered without device capabilities");
            Vec::new()
        })
    }

    /// The quick reply's own model, resolved before its budget runs out.
    async fn quick_reply_model(
        &self,
        dialogue: &Arc<Dialogue>,
        selection: (w::ModelSelection, w::Connection),
    ) -> Option<crate::model::Model> {
        let (selection, connection) = selection;
        let model = tokio::select! {
            () = dialogue.cancel.cancelled() => return None,
            model = self.models.model(selection, connection) => model,
        };
        match model {
            Ok(model) => Some(model.cached_for(&dialogue.companion)),
            Err(error) => {
                tracing::debug!(%error, "the quick reply model was not resolved");
                None
            }
        }
    }

    /// Streams the quick reply's single answer to the listener, text and
    /// speech.
    ///
    /// The answer is dropped where it stands when it misses
    /// [`QUICK_REPLY_TIMEOUT`]: nothing of it is kept, and the head answers at
    /// once.
    async fn quick_reply_output(
        &self,
        dialogue: &Arc<Dialogue>,
        context: &Conversation,
        trace: &Option<Arc<parking_lot::Mutex<TurnTrace>>>,
        ask: QuickReplyAsk<'_>,
        warm: Option<PrepareRx>,
    ) -> Option<Streamed> {
        let (output, receive) = tokio::sync::mpsc::channel::<Option<String>>(32);
        let speaker = Speaker::new(warm, trace.clone(), Stage::QuickReply);
        let stage = async {
            tokio::join!(
                generate_quick_reply(
                    dialogue,
                    QuickReplyGeneration {
                        host: &self.host,
                        model: ask.model,
                        tools: ask.tools,
                        prompt: context.prompt(ask.dynamic, &context.input),
                        progress: output,
                    },
                ),
                observe_reply(&self.host, dialogue, receive, speaker, false),
            )
        };
        let (generation, observed) = tokio::select! {
            () = dialogue.cancel.cancelled() => return None,
            () = tokio::time::sleep(QUICK_REPLY_TIMEOUT) => {
                // Too slow to be a quick reply: what it streamed is left for
                // the turn to clear, and nothing of it is kept.
                tracing::debug!("the quick reply missed its budget and was discarded");
                return None;
            }
            answered = stage => answered,
        };
        match generation {
            Ok(text) => Some(Streamed {
                text,
                speech: observed.speech,
            }),
            Err(error) => {
                tracing::debug!(%error, "the quick reply failed to answer");
                None
            }
        }
    }

    /// Journals the quick reply on the actor, identity-checked like any other
    /// completion of this turn.
    async fn keep_quick_reply(&self, dialogue: &Arc<Dialogue>, text: &str) -> bool {
        let dialogue = dialogue.clone();
        let message = Message {
            id: id(),
            turn_id: dialogue.turn.clone(),
            role: Role::Assistant,
            text: text.to_owned(),
            time: now(),
        };
        self.host
            .call(move |actor| {
                Box::pin(async move {
                    if dialogue.cancel.is_cancelled() || !actor.is_current_turn(&dialogue) {
                        return Ok(false);
                    }
                    actor
                        .append_message(&dialogue.companion, message, None)
                        .await?;
                    Ok(true)
                })
            })
            .await
            .unwrap_or_else(|error| {
                tracing::debug!(%error, "the quick reply was not appended");
                false
            })
    }

    /// Runs the head: every tool, the configured effort, and the whole answer.
    async fn head(
        &self,
        dialogue: &Arc<Dialogue>,
        context: &mut Conversation,
        trace: Option<Arc<parking_lot::Mutex<TurnTrace>>>,
        ask: HeadAsk,
    ) -> Result<(String, bool, crate::model::TurnUsage)> {
        let HeadAsk {
            resolved,
            draft,
            speech,
            warm,
        } = ask;
        let Resolved { model, tools } = resolved;
        let drafted = draft.is_some();
        let input = head_input(context);
        let dynamic = dynamic(
            &context.state,
            &context.memories,
            context.observation.as_ref(),
            &context.notices,
        )?;
        let (output, receive) = tokio::sync::mpsc::channel::<Option<String>>(32);
        let progress = (dialogue.trigger != Trigger::Schedule).then_some(output);
        // An utterance the quick reply already opened needs no warm-up: the
        // head speaks through the engine it is holding, and the handle it owns
        // is never awaited, so the warm-up costs nothing twice.
        let speaker = Speaker::new(warm, trace.clone(), Stage::Head).continuing(speech);
        let (generation, observed) = tokio::join!(
            generate(
                dialogue,
                Generation {
                    host: &self.host,
                    model: &model,
                    tools,
                    prompt: context.prompt(&dynamic, &input),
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

    /// Resolves everything the head's first clause waits for, concurrently.
    ///
    /// It runs beside the quick reply, so the head's request leaves as soon as
    /// the quick reply's text is complete rather than after a resolution of its
    /// own.
    async fn prepare(
        &self,
        dialogue: &Arc<Dialogue>,
        context: &mut Conversation,
        recalled: Option<RecallRx>,
        trace: &Option<Arc<parking_lot::Mutex<TurnTrace>>>,
    ) -> Result<Resolved> {
        let (selection, connection) = self.dialogue.clone();
        let (model, tools, retrieved) = tokio::join!(
            self.models.model(selection, connection),
            self.tools(dialogue),
            self.retrieve(dialogue, context, recalled, trace),
        );
        retrieved?;
        Ok(Resolved {
            model: model?.cached_for(&dialogue.companion),
            tools: tools?,
        })
    }

    /// Starts warming the engine this turn speaks through, once, without
    /// waiting for it.
    ///
    /// The setup was resolved on the actor before the turn was spawned, so all
    /// that is left is the engine itself. A turn that will not speak starts
    /// nothing, a companion without a synthesis model has no setup to warm, and
    /// one whose engine cannot be prepared speaks through the ordinary path
    /// instead. The warm-up stops with the turn, and its answer is shared by
    /// every stage that speaks, so the reply never pays for a second engine.
    fn start_speech(&self, dialogue: &Arc<Dialogue>) -> Option<PrepareRx> {
        if dialogue.trigger == Trigger::Schedule {
            return None;
        }
        let warmup = SpeechWarmup {
            models: self.models.clone(),
            db: self.db.clone(),
            setup: self.speech.clone()?,
            cancel: dialogue.cancel.clone(),
        };
        let (prepared, speech) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _closed = prepared.send(warmup.prepare().await);
        });
        let warm: futures_util::future::BoxFuture<'static, Option<PreparedSpeech>> =
            Box::pin(speech.map(|prepared| prepared.ok().flatten()));
        Some(warm.shared())
    }

    /// The dialogue's own tools, then the device capabilities it may call.
    async fn tools(&self, dialogue: &Arc<Dialogue>) -> Result<Vec<ToolDefinition>> {
        let mut tools = dialogue_tools(dialogue.trigger)?;
        tools.extend(super::capabilities::definitions(&self.host, &dialogue.companion).await?);
        Ok(tools)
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

/// The answers the head's first clause waits for.
struct Resolved {
    model: crate::model::Model,
    tools: Vec<ToolDefinition>,
}

/// What the head opens with: its resolved model and tools, the draft it may
/// still answer from, the utterance a quick reply already opened for it, and
/// the turn's one speech warm-up.
struct HeadAsk {
    resolved: Resolved,
    draft: Option<Draft>,
    speech: Option<tokio::sync::mpsc::Sender<String>>,
    warm: Option<PrepareRx>,
}

/// What a completed quick reply left for the head.
struct QuickReplySpoken {
    text: String,
    /// The utterance the quick reply spoke into, which the head continues.
    speech: Option<tokio::sync::mpsc::Sender<String>>,
}

/// The engine one turn speaks through, warmed in the background.
///
/// The companion's setup was resolved on the actor before the turn was spawned,
/// so nothing here reaches the actor: it resolves the engine and its style off
/// the turn's own path.
struct SpeechWarmup {
    models: crate::model::Models,
    db: sqlx::SqlitePool,
    setup: crate::voice::SpeechSetup,
    cancel: CancellationToken,
}

impl SpeechWarmup {
    async fn prepare(self) -> Option<PreparedSpeech> {
        let Self {
            models,
            db,
            setup,
            cancel,
        } = self;
        let prepared = crate::voice::prepare_speech(&models, &db, setup, &cancel).await;
        if let Err(error) = &prepared {
            tracing::debug!(%error, "the speech engine was not prepared");
        }
        prepared.ok()
    }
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

/// What one quick reply answer streamed.
struct Streamed {
    text: String,
    /// The utterance the quick reply spoke into, which the head continues.
    speech: Option<tokio::sync::mpsc::Sender<String>>,
}

/// The quick reply's dynamic tail: the head's own dynamic context, and what the
/// quick reply is told to do with it.
///
/// The instruction lives in the tail rather than in the system prompt, so the
/// static prefix this prompt shares with the head's is unchanged and the
/// provider's prompt cache keeps it.
fn quick_reply_prompt(context: &Conversation) -> Option<String> {
    let dynamic = match dynamic(
        &context.state,
        &context.memories,
        context.observation.as_ref(),
        &context.notices,
    ) {
        Ok(dynamic) => dynamic,
        Err(error) => {
            tracing::debug!(%error, "the quick reply prompt could not be built");
            return None;
        }
    };
    Some(format!("{dynamic}{QUICK_REPLY_INSTRUCTION}"))
}

/// The head's latest input, with what the companion already said after it.
///
/// The quick reply and the instruction that follows it ride in the same user
/// message as the input, behind it: a trailing assistant turn reads as a
/// prefill of the answer to some providers, and the companion already spoke
/// what it says.
fn head_input(context: &Conversation) -> Cow<'_, str> {
    let Some(quick_reply) = &context.quick_reply else {
        return Cow::Borrowed(&context.input);
    };
    Cow::Owned(format!(
        "{}
{QUICK_REPLY_ECHO}
{quick_reply}{HEAD_AFTER_QUICK_REPLY_INSTRUCTION}",
        context.input
    ))
}

/// The quick reply's text when it said something the listener may keep: a reply
/// that is empty or only opens with [`SILENT_PREFIX`] is nothing to answer.
fn quick_reply_text(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text != SILENT_PREFIX).then(|| text.to_owned())
}

/// Everything one quick reply answer asks with: its own model, the gestures it
/// may call, and the prompt tail that tells it to answer at once.
struct QuickReplyAsk<'a> {
    model: &'a crate::model::Model,
    tools: Vec<ToolDefinition>,
    dynamic: &'a str,
}

/// What one quick reply answer runs with.
struct QuickReplyGeneration<'a> {
    host: &'a Host,
    model: &'a crate::model::Model,
    tools: Vec<ToolDefinition>,
    prompt: Prompt<'a>,
    progress: tokio::sync::mpsc::Sender<Option<String>>,
}

/// Streams the quick reply's single answer and takes at most one tool round.
///
/// The calls one quick reply answer asks for run through the head's own
/// invocation path, so a gesture needs the approval it always needs, bound to
/// this turn; the quick reply never asks the model again, because the head
/// answers for the result.
async fn generate_quick_reply(
    dialogue: &Arc<Dialogue>,
    generation: QuickReplyGeneration<'_>,
) -> Result<String> {
    let (request, _estimated) = generation.model.capped_request(
        generation.prompt,
        generation.tools,
        Some(QUICK_REPLY_MAX_TOKENS),
    )?;
    let response = tokio::select! {
        () = dialogue.cancel.cancelled() => return Err(invalid("turn cancelled")),
        response = generation.model.reply(&request, Some(&generation.progress)) => response?,
    };
    let calls: Vec<ToolCall> = response.tool_calls().cloned().collect();
    if !calls.is_empty() {
        // The listener drops what the quick reply streamed before it decided to
        // act: the head is the one that reports what came of the act.
        let _cleared = generation.progress.send(None).await;
        for call in calls {
            if let Err(error) = execute_tool(generation.host.clone(), dialogue.clone(), call).await
            {
                tracing::debug!(%error, "the quick reply tool call was refused");
            }
        }
    }
    Ok(response.text())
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
    /// The utterance the reply spoke into, which the head of a two-stage turn
    /// continues when the quick reply opened one.
    speech: Option<tokio::sync::mpsc::Sender<String>>,
}

async fn observe_reply(
    host: &Host,
    dialogue: &Arc<Dialogue>,
    mut receive: tokio::sync::mpsc::Receiver<Option<String>>,
    speaker: Speaker,
    speculative: bool,
) -> Observed {
    let (queue, published) = tokio::sync::mpsc::channel::<Option<String>>(DELTA_QUEUE);
    let mut publisher = Publisher {
        queue,
        lost: Arc::new(AtomicBool::new(false)),
        claimed: false,
    };
    let publishing = tokio::spawn(publish_deltas(
        host.clone(),
        dialogue.clone(),
        published,
        publisher.lost.clone(),
    ));
    let observed = observe_stream(
        host,
        dialogue,
        &mut receive,
        speaker,
        speculative,
        &mut publisher,
    )
    .await;
    // Closing the queue lets the publisher emit what is still in it, and the
    // reply reports itself only once every delta has reached the client: the
    // turn that follows the reply is written after all of them.
    drop(publisher);
    let _published = publishing.await;
    observed
}

/// Streams one reply into the client and the speech engine.
///
/// The listener reads the reply as it streams while the audio follows clause by
/// clause, so what is shown and what is spoken stay in the order the model
/// wrote them.
async fn observe_stream(
    host: &Host,
    dialogue: &Arc<Dialogue>,
    receive: &mut tokio::sync::mpsc::Receiver<Option<String>>,
    mut speaker: Speaker,
    speculative: bool,
    publisher: &mut Publisher,
) -> Observed {
    let mut chunker = SpeechChunker::new();
    let mut silent = String::new();
    let mut first = true;
    while let Some(delta) = receive.recv().await {
        // The reply that lost its companion while a batch was being published
        // has nothing left to say or to speak.
        if publisher.lost() {
            break;
        }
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
        if !publisher.publish(host, dialogue, &text, cleared).await {
            break;
        }
        if cleared {
            continue;
        }
        if !speak(host, dialogue, &mut speaker, &mut chunker, &text, publisher).await {
            return speaker.observed();
        }
    }
    // A reply that ended without punctuation still speaks: the listener hears
    // the last clause instead of waiting for a boundary that never came. One
    // whose turn was superseded speaks none of it, and none of the text it had
    // not finished writing either.
    let superseded = publisher.lost() || dialogue.cancel.is_cancelled();
    if let Some(rest) = chunker.finish()
        && !superseded
        && !speaker.send(host, dialogue, rest).await
    {
        tracing::debug!("the speech queue closed before the last clause");
    }
    speaker.observed()
}

/// Speaks the clauses one delta completed, and answers whether the reply still
/// has somebody to speak to.
///
/// The clause that follows a batch published for a reply that has since lost
/// its companion is never spoken: the check runs before every clause, not once
/// per delta.
async fn speak(
    host: &Host,
    dialogue: &Arc<Dialogue>,
    speaker: &mut Speaker,
    chunker: &mut SpeechChunker,
    text: &str,
    publisher: &Publisher,
) -> bool {
    for chunk in chunker.push(text) {
        if publisher.lost() || !speaker.send(host, dialogue, chunk).await {
            return false;
        }
    }
    true
}

/// How one reply publishes its deltas.
///
/// The first delta claims the companion on the turn's own path, before any
/// speech opens; everything after it is handed to [`publish_deltas`], which
/// shares one actor round trip between the deltas that arrived together.
struct Publisher {
    queue: tokio::sync::mpsc::Sender<Option<String>>,
    /// Set by the publisher once the reply no longer owns its companion.
    lost: Arc<AtomicBool>,
    /// Whether the first delta has claimed the companion yet.
    claimed: bool,
}

impl Publisher {
    /// Whether the reply no longer owns its companion.
    fn lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    /// Publishes one delta, awaiting the claim of the first one.
    ///
    /// `false` means the reply no longer owns its companion: the first delta
    /// was refused, or the publisher stopped. Both the reply's text and its
    /// audio stop there.
    async fn publish(
        &mut self,
        host: &Host,
        dialogue: &Arc<Dialogue>,
        text: &str,
        cleared: bool,
    ) -> bool {
        if !self.claimed {
            if !follows(host, dialogue, text.to_owned(), cleared).await {
                return false;
            }
            // A cleared delta resets what the client shows without claiming
            // anything, so the claim stays for the first text that follows it.
            self.claimed = !cleared && !text.is_empty();
            return true;
        }
        self.queue
            .send((!cleared).then(|| text.to_owned()))
            .await
            .is_ok()
    }
}

/// Publishes one reply's deltas to the client, off the reply's own path.
///
/// Every delta still goes through the actor, but the ones that arrived together
/// share a round trip: consecutive texts are concatenated, and a cleared delta
/// is published on its own, because it resets what the client shows and nothing
/// may be merged across it. A reply that lost its companion stops publishing,
/// which is what tells the observation feeding the speech engine to stop too.
async fn publish_deltas(
    host: Host,
    dialogue: Arc<Dialogue>,
    mut queue: tokio::sync::mpsc::Receiver<Option<String>>,
    lost: Arc<AtomicBool>,
) {
    loop {
        let first = tokio::select! {
            () = dialogue.cancel.cancelled() => return,
            delta = queue.recv() => delta,
        };
        let Some(first) = first else { return };
        // Everything already queued is published in this one round trip: the
        // model streams faster than the actor answers, so a batch usually
        // carries more than one delta.
        let mut deltas = vec![first];
        while let Ok(delta) = queue.try_recv() {
            deltas.push(delta);
        }
        for batch in coalesce(deltas) {
            let cleared = batch.is_none();
            if !follows(&host, &dialogue, batch.unwrap_or_default(), cleared).await {
                lost.store(true, Ordering::Relaxed);
                return;
            }
        }
    }
}

/// The batches one drain of a reply publishes.
///
/// Consecutive texts are concatenated into one delta, while a cleared delta is
/// published on its own: it resets what the client shows, so nothing may be
/// merged across it.
fn coalesce(deltas: Vec<Option<String>>) -> Vec<Option<String>> {
    let mut batches: Vec<Option<String>> = Vec::with_capacity(deltas.len());
    for delta in deltas {
        match delta {
            None => batches.push(None),
            Some(text) => match batches.last_mut() {
                Some(Some(batch)) => batch.push_str(&text),
                _ => batches.push(Some(text)),
            },
        }
    }
    batches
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
/// with the engine the turn warmed while the model was answering.
struct Speaker {
    queue: Option<tokio::sync::mpsc::Sender<String>>,
    /// The engine warm-up, awaited when the first clause needs it.
    speech: Option<PrepareRx>,
    trace: Option<Arc<parking_lot::Mutex<TurnTrace>>>,
    /// Which stage of the turn this reply is, which its first text reports.
    stage: Stage,
    attempted: bool,
    streamed: bool,
}

impl Speaker {
    fn new(
        speech: Option<PrepareRx>,
        trace: Option<Arc<parking_lot::Mutex<TurnTrace>>>,
        stage: Stage,
    ) -> Self {
        Self {
            queue: None,
            speech,
            trace,
            stage,
            attempted: false,
            streamed: false,
        }
    }

    /// Speaks through the utterance `queue` already opened.
    ///
    /// The head of a two-stage turn appends to the quick reply's utterance
    /// instead of opening one of its own, which is what keeps the quick reply's
    /// audio from being cut short when the head starts to speak.
    fn continuing(mut self, queue: Option<tokio::sync::mpsc::Sender<String>>) -> Self {
        if let Some(queue) = queue {
            self.queue = Some(queue);
            self.attempted = true;
        }
        self
    }

    /// Records the model's first token, with whether a draft wrote it.
    fn first_token(&self, speculative: bool) {
        let Some(trace) = &self.trace else { return };
        let mut trace = trace.lock();
        match self.stage {
            // The quick reply's first text is its own milestone: the head's
            // answer follows it, so a turn's model latency stays the head's.
            Stage::QuickReply => trace.quick_reply_first_text(),
            Stage::Head => {
                trace.llm_first_token(speculative);
                trace.head_first_text();
            }
        }
    }

    /// Hands `chunk` to the utterance, opening it on the first clause.
    ///
    /// `false` means the utterance closed, so the reply has nobody to speak to.
    async fn send(&mut self, host: &Host, dialogue: &Arc<Dialogue>, chunk: String) -> bool {
        if !self.attempted {
            self.attempted = true;
            let prepared = match self.speech.take() {
                Some(warming) => warming.await,
                None => None,
            };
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

    /// Takes what the listener answered from, leaving the utterance for a head
    /// that continues it.
    fn observed(mut self) -> Observed {
        Observed {
            streamed: self.streamed,
            speech: self.queue.take(),
        }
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

    /// Stops a draft this turn can no longer use: the answer it is writing was
    /// started before the quick reply spoke, so it cannot answer for it.
    fn abandon(&self) {
        self.cancel.cancel();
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
    let model = plan
        .models
        .model(selection, connection)
        .await?
        .cached_for(&plan.companion_id);
    let (asked, estimated) =
        model.draft_request(context.prompt(&dynamic, &context.input), tools)?;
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

    /// The deltas that arrived together are published in one round trip, while
    /// a cleared delta keeps its own place: it resets the client, so no text is
    /// ever merged across it.
    #[test]
    fn a_batch_coalesces_consecutive_text_and_never_across_a_clear() {
        let batch = |deltas: &[Option<&str>]| {
            coalesce(
                deltas
                    .iter()
                    .map(|delta| delta.map(str::to_owned))
                    .collect(),
            )
        };
        assert_eq!(
            batch(&[Some("こん"), Some("にちは"), Some("、元気？")]),
            [Some("こんにちは、元気？".to_owned())]
        );
        assert_eq!(
            batch(&[Some("一つ目"), None, Some("二つ目"), Some("の続き")]),
            [
                Some("一つ目".to_owned()),
                None,
                Some("二つ目の続き".to_owned())
            ]
        );
        // A delta that follows a clear starts a batch of its own, and two
        // clears in a row stay two.
        assert_eq!(
            batch(&[None, None, Some("あと"), None]),
            [None, None, Some("あと".to_owned()), None]
        );
        assert_eq!(batch(&[]), []);
    }

    /// The turn's one speech warm-up is shared: a quick reply that never speaks
    /// leaves the very engine the turn warmed in the head's hands, instead of
    /// costing it a resolution and a style load of its own.
    #[tokio::test]
    async fn a_warm_up_is_shared_by_both_stages_of_a_turn() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = crate::store::open(root.path()).await?;
        let models = crate::model::Models::new(db.clone(), root.path().to_owned())?;
        let connection = w::Connection {
            id: "fixture".into(),
            name: "fixture".into(),
            endpoint: "http://127.0.0.1:9/v1".into(),
            adapter: "openai-compatible".into(),
            enabled: true,
            kind: w::ProviderKind::Model.into(),
            ..Default::default()
        };
        let selection = w::ModelSelection {
            role: w::model_selection::Role::Synthesis.into(),
            connection_id: connection.id.clone(),
            model: "fixture".into(),
            ..Default::default()
        };
        let prepared = crate::voice::prepare_speech(
            &models,
            &db,
            crate::voice::SpeechSetup {
                companion: "ene".into(),
                selection,
                connection,
                voice: "fixture-voice".into(),
                tuning: crate::voice::Tuning::default(),
            },
            &CancellationToken::new(),
        )
        .await?;
        // The warm-up as a turn builds it: one future, held by both stages.
        let (prepared_tx, prepared_rx) = tokio::sync::oneshot::channel();
        let warming: futures_util::future::BoxFuture<'static, Option<PreparedSpeech>> =
            Box::pin(prepared_rx.map(|prepared| prepared.ok().flatten()));
        let warm: PrepareRx = warming.shared();
        let (quick_reply, head) = (warm.clone(), warm);
        assert!(
            prepared_tx.send(Some(prepared)).is_ok(),
            "the turn still awaits its engine"
        );
        let (quick_reply, head) = tokio::join!(quick_reply, head);
        let quick_reply = quick_reply.context("the quick reply lost the warm-up")?;
        let head = head.context("the head lost the warm-up")?;
        assert_eq!(quick_reply.voice, head.voice);
        assert_eq!(quick_reply.model.protocol(), head.model.protocol());
        assert_eq!(quick_reply.tuning.speed, head.tuning.speed);
        assert_eq!(
            quick_reply.model.selection.model,
            head.model.selection.model
        );
        Ok(())
    }
}
