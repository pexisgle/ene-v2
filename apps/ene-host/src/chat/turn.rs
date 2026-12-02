//! The spawned half of a dialogue turn: generation, delta streaming and the
//! embedding recall that narrows the prompt.
//!
//! Nothing here touches the actor directly. The runner owns clones of what it
//! needs and reaches the single actor through `Host::call`, which is what keeps
//! a long generation off the actor thread.

use super::dialogue::dynamic;
use super::*;
use anyhow::Context as _;

/// The model roles one dialogue turn resolved before it was spawned.
pub(super) struct TurnRoles {
    pub(super) dialogue: (w::ModelSelection, w::Connection),
    pub(super) embedding: Option<(w::ModelSelection, w::Connection)>,
}

/// What a spawned dialogue turn needs from the actor it was started on. It owns
/// clones so the turn can retrieve, generate and report without holding the
/// actor, whose single thread must stay free.
pub(super) struct TurnRunner {
    pub(super) host: Host,
    pub(super) models: crate::model::Models,
    pub(super) db: sqlx::SqlitePool,
    pub(super) roles: TurnRoles,
}

impl TurnRunner {
    /// Runs the turn and hands back everything the actor needs to finish it.
    pub(super) async fn run(
        &self,
        dialogue: std::sync::Arc<Dialogue>,
        trigger: Trigger,
        mut context: Conversation,
    ) -> (
        std::sync::Arc<Dialogue>,
        Vec<w::Memory>,
        Result<(String, bool, crate::model::TurnUsage)>,
    ) {
        let result = self.reply(&dialogue, trigger, &mut context).await;
        (dialogue, context.memories, result)
    }

    /// Retrieves the memories this turn may recall, then generates the reply.
    async fn reply(
        &self,
        dialogue: &std::sync::Arc<Dialogue>,
        trigger: Trigger,
        context: &mut Conversation,
    ) -> Result<(String, bool, crate::model::TurnUsage)> {
        let (selection, connection) = self.roles.dialogue.clone();
        let model = self.models.model(selection, connection).await?;
        let mut tools = dialogue_tools(trigger)?;
        tools.extend(
            super::capabilities::definitions(&self.host, &dialogue.companion, trigger).await?,
        );
        let (output, receive) = tokio::sync::mpsc::channel::<Option<String>>(32);
        let observed = observe_reply(&self.host, dialogue, receive);
        self.retrieve(dialogue, context).await?;
        let dynamic = dynamic(
            &context.state,
            &context.memories,
            context.observation.as_ref(),
            &context.notices,
        )?;
        let generation = model.respond(
            context.prompt(&dynamic),
            tools,
            &dialogue.cancel,
            (!dialogue.scheduled).then_some(output),
            |call| execute_tool(self.host.clone(), dialogue.clone(), call),
        );
        let (text, (speech, sentence)) = tokio::join!(generation, observed);
        let reply = text?;
        if dialogue.deferred.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(invalid("scheduled work needs a configured work model"));
        }
        let streamed = speech.is_some();
        if let Some(queue) = speech
            && !sentence.trim().is_empty()
        {
            let _closed = queue.send(sentence).await;
        }
        Ok((reply.text, streamed, reply.usage))
    }

    /// Replaces the turn's memories with the ones the embedding role recalled.
    /// A missing role, a provider error or a slow answer leaves the lexical
    /// memories standing, so recall degrades instead of failing the turn.
    async fn retrieve(
        &self,
        dialogue: &std::sync::Arc<Dialogue>,
        context: &mut Conversation,
    ) -> Result<()> {
        let retrieval = async {
            let (selection, connection) = self
                .roles
                .embedding
                .clone()
                .context("embedding role unavailable")?;
            let model = self.models.model(selection, connection).await?;
            crate::memory::vectors::recall(
                &self.db,
                &model,
                crate::memory::vectors::Recall {
                    companion: &dialogue.companion,
                    question: &context.input,
                    memories: &context.memories,
                },
                &dialogue.cancel,
            )
            .await
        };
        let memories =
            match tokio::time::timeout(std::time::Duration::from_secs(8), retrieval).await {
                Ok(Ok(memories)) => memories,
                _ => std::mem::take(&mut context.memories),
            };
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
}

async fn observe_reply(
    host: &Host,
    dialogue: &std::sync::Arc<Dialogue>,
    mut receive: tokio::sync::mpsc::Receiver<Option<String>>,
) -> (Option<tokio::sync::mpsc::Sender<String>>, String) {
    let mut combined = String::new();
    let mut speech = None::<tokio::sync::mpsc::Sender<String>>;
    let mut sentence = String::new();
    while let Some(delta) = receive.recv().await {
        let cleared = delta.is_none();
        if cleared {
            combined.clear();
            sentence.clear();
            speech.take();
        }
        let text = delta.unwrap_or_default();
        let delta = if dialogue.grouped && combined.len() < 9 {
            combined.push_str(&text);
            if !cleared && "<silent/>".starts_with(combined.trim()) {
                continue;
            }
            combined.clone()
        } else {
            text
        };
        sentence.push_str(&delta);
        let boundary = sentence
            .rfind(['。', '！', '？', '.', '!', '?', '\n'])
            .map(|offset| offset + sentence[offset..].chars().next().map_or(0, char::len_utf8));
        let request_speech = !cleared && speech.is_none() && boundary.is_some();
        let dialogue = dialogue.clone();
        let result = host
            .call(move |actor| {
                Box::pin(async move {
                    if !actor
                        .conversations
                        .turns
                        .get(&dialogue.companion)
                        .is_some_and(|turn| turn.id == dialogue.turn)
                        || (!cleared && !actor.claim(&dialogue).await)
                    {
                        return Ok((false, None));
                    }
                    actor.emit_delta(w::TextDelta {
                        companion_id: dialogue.companion.clone(),
                        turn_id: dialogue.turn.clone(),
                        text: delta,
                        reset: cleared,
                        ..Default::default()
                    });
                    let queue = if request_speech {
                        crate::voice::speech_queue(actor, &dialogue.companion).await?
                    } else {
                        None
                    };
                    Ok((true, queue))
                })
            })
            .await;
        let Ok((true, queue)) = result else {
            break;
        };
        if queue.is_some() {
            speech = queue;
        }
        if let (Some(queue), Some(boundary)) = (&speech, boundary) {
            let text = sentence.drain(..boundary).collect::<String>();
            if queue.send(text).await.is_err() {
                break;
            }
        }
    }
    (speech, sentence)
}
