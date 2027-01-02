//! What a turn starts from before it exists: what its words mean, and the
//! quick reply that opens it.
//!
//! A draft shows nothing, says nothing, saves nothing and calls no tool: the
//! turn it is handed to does all of that, so a gesture it asks for is bound to
//! that turn and approved like any other. Dropping a draft stops both.

use super::{
    Cause, Dialogue,
    plan::{Plan, QUICK_REPLY_INSTRUCTION},
};
use crate::{
    actor::{Host, id},
    agent::{Agent, Ask, Step},
    memory::Meaning,
    model::Assignment,
    tools::Toolset,
};
use anyhow::{Result, bail};
use rig_core::message::ToolCall;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;

/// The most tokens one quick reply may spend: a clause or two, answered at once
/// rather than composed.
const QUICK_REPLY_MAX_TOKENS: u64 = 80;

/// What one turn starts from, being made.
pub(crate) struct Draft {
    companion: String,
    input: String,
    /// `None` when the companion has no embedding model, or it does not answer.
    pub(super) meaning: AbortOnDropHandle<Option<Meaning>>,
    pub(super) quick_reply: Option<QuickReply>,
}

/// A quick reply as it streams, and what it ends with: the calls it asks for,
/// and the tools they belong to.
pub(super) struct QuickReply {
    pub deltas: mpsc::UnboundedReceiver<String>,
    pub written: AbortOnDropHandle<Result<(Vec<ToolCall>, Toolset)>>,
}

impl Draft {
    /// Drafts the turn that would answer `input`, before the speaker has
    /// finished.
    pub(crate) async fn of(host: &Host, companion: &str, input: String) -> Result<Self> {
        let companion = companion.to_owned();
        let plan = host
            .call(async move |actor| {
                let cause = Cause::Spoken { alone: true };
                Plan::read(actor, &companion, &id(), &input, cause).await
            })
            .await?;
        Ok(Self::start(host, &Arc::new(plan)))
    }

    /// Starts both halves side by side, so neither waits for the other.
    pub(super) fn start(host: &Host, plan: &Arc<Plan>) -> Self {
        let quick_reply = plan.quick_reply.clone().map(|model| {
            let (delta, deltas) = mpsc::unbounded_channel();
            let written = tokio::spawn(write(host.clone(), Arc::clone(plan), model, delta));
            QuickReply {
                deltas,
                written: AbortOnDropHandle::new(written),
            }
        });
        Self {
            companion: plan.context.companion.id.clone(),
            input: plan.context.input.clone(),
            meaning: AbortOnDropHandle::new(tokio::spawn(meaning(Arc::clone(plan)))),
            quick_reply,
        }
    }

    /// Whether this was drafted for the words `dialogue` answers.
    pub(super) fn answers(&self, dialogue: &Dialogue) -> bool {
        self.companion == dialogue.companion && self.input == dialogue.input
    }
}

async fn meaning(plan: Arc<Plan>) -> Option<Meaning> {
    let embedding = plan.embedding.clone()?;
    let meaning = async {
        let model = embedding.open().await?;
        Meaning::of(&plan.db, &model, &plan.context.input).await
    };
    meaning
        .await
        .inspect_err(|error| tracing::debug!(%error, "the input is recalled by its words alone"))
        .ok()
}

/// Writes the quick reply: the head's own prompt, told in its tail to answer at
/// once. It takes one step, so it reads no result of a call it asks for.
///
/// It remembers by the words alone, which costs no request, and only the
/// device's dialogue capabilities reach it: work, schedules, memories and skills
/// are the head's.
async fn write(
    host: Host,
    plan: Arc<Plan>,
    quick_reply: Assignment,
    delta: mpsc::UnboundedSender<String>,
) -> Result<(Vec<ToolCall>, Toolset)> {
    let context = &plan.context;
    let companion = &context.companion.id;
    let model = quick_reply.open().await?;
    let memories = crate::memory::recall(&plan.db, companion, &context.input, None).await?;
    let mut tools = Toolset::default();
    tools.extend(crate::tools::devices(&host, companion, true).await?);
    let dynamic = context.dynamic(&memories) + QUICK_REPLY_INSTRUCTION;
    let mut agent = Agent::new(
        &model,
        Ask {
            prompt: context.prompt(&dynamic, &context.input),
            tools: tools.definitions(),
            rounds: 1,
            max_tokens: Some(QUICK_REPLY_MAX_TOKENS),
        },
    )?;
    let calls = match agent.step(Some(delta)).await? {
        Step::Answer(_) => Vec::new(),
        Step::Act(calls) => calls,
        Step::Again => bail!("it wrote a tool call as text"),
    };
    Ok((calls, tools))
}
