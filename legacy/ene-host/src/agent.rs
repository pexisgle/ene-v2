//! A model that acts: it answers, or it calls tools and reads what they said,
//! until it answers or its rounds are used up.
//!
//! The caller drives it, so what was said before a call is dealt with before
//! the call runs, and the caller alone decides what a call may do.

mod transcript;

use crate::{
    error::{Reason, Rejected, refusal, tool_failure},
    model::Model,
};
use anyhow::{Context as _, Result, ensure};
use ene_core::{call_markup::holds_call, prompt::Prompt};
use rig_core::{
    completion::{CompletionResponse, ToolDefinition},
    message::{StopReason, ToolCall},
};
use std::borrow::Cow;
use tokio::sync::mpsc;
use transcript::Transcript;

/// What an agent starts from.
pub(crate) struct Ask<'a> {
    pub prompt: Prompt<'a>,
    pub tools: Vec<ToolDefinition>,
    /// How many times it may call tools before it has to answer.
    pub rounds: usize,
    /// The most tokens one reply may take, when less than the model's own limit.
    pub max_tokens: Option<u64>,
}

/// How one reply of the model moves the work on.
pub(crate) enum Step {
    /// The answer, which ends the work.
    Answer(String),
    /// It acts: every call is to be run and given back with [`Agent::result`],
    /// in order, before the next step.
    Act(Vec<ToolCall>),
    /// It wrote a call as words, and is asked again. Nothing it wrote counts.
    Again,
}

/// One piece of work a model does, one step at a time: it reads what it has
/// read so far and answers, or asks for calls the caller runs and gives back.
pub(crate) struct Agent<'a> {
    model: &'a Model,
    transcript: Transcript,
    /// The rounds still left to call a tool in.
    rounds: usize,
    /// Whether the model was asked already for a call it wrote out as words.
    corrected: bool,
}

impl<'a> Agent<'a> {
    /// Starts one piece of work, with the prompt and the tools it is given
    /// fitted to what the model takes.
    pub(crate) fn new(model: &'a Model, ask: Ask<'_>) -> Result<Self> {
        Ok(Self {
            model,
            rounds: ask.rounds,
            transcript: Transcript::new(model, ask)?,
            corrected: false,
        })
    }

    /// Asks the model for its next reply. `written` receives it as it is
    /// written, and closes when the reply ends.
    ///
    /// Nothing here is cancelled: a caller that may be stopped wraps this in
    /// its own token, and runs what the step asks for outside it.
    pub(crate) async fn step(
        &mut self,
        written: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<Step> {
        if self.rounds == 0 && self.transcript.offers_tools() {
            // The last round is spent: the model is given no tool to call, and
            // is told so after the results it read.
            self.transcript.take_tools();
            self.transcript.note(TOOL_ROUNDS_USED_UP_NOTE);
        }
        self.transcript.fit()?;
        let response = self
            .model
            .reply(self.transcript.request(), written.as_ref())
            .await?;
        self.transcript.charge(&response.usage);
        match response.stop() {
            StopReason::ToolUse => self.act(&response),
            StopReason::Stop | StopReason::Length => self.answer(response.text()),
            _ => anyhow::bail!("unhandled completion status"),
        }
    }

    /// Gives back what one call of the last step did.
    pub(crate) fn result(&mut self, call: &ToolCall, output: Result<ToolOutput>) {
        let output = output.unwrap_or_else(|error| {
            // A message written for one call can quote its arguments, so only a
            // fixed one is logged.
            let reason = match refusal(&error) {
                Some(Cow::Borrowed(text)) => text,
                Some(Cow::Owned(_)) => "refused",
                None => "internal",
            };
            tracing::warn!(tool = %call.function.name, reason, "tool call failed");
            ToolOutput::failed(tool_failure(&error))
        });
        self.transcript.result(call, &output);
    }

    /// What the work cost so far.
    pub(crate) fn usage(&self) -> TurnUsage {
        self.transcript.usage()
    }

    /// Takes the round the reply asked to act in, and answers the calls the
    /// caller is to run.
    fn act(&mut self, response: &CompletionResponse) -> Result<Step> {
        ensure!(self.rounds > 0, Rejected(Reason::ToolRoundsSpent));
        self.rounds -= 1;
        let message = response.message().context("missing tool call message")?;
        self.transcript.asked(message);
        Ok(Step::Act(response.tool_calls().cloned().collect()))
    }

    /// Reads the reply that stopped: an answer ends the work, and a call
    /// written out as words is asked for once.
    fn answer(&mut self, text: String) -> Result<Step> {
        if !holds_call(&text) {
            return Ok(Step::Answer(text));
        }
        // Only the fact and the size are logged, never the markup.
        tracing::warn!(len = text.len(), "the reply held a tool call as text");
        // A reply that comes back as words again, or one with no round left to
        // call in, ends the work on the markup.
        ensure!(
            !self.corrected && self.rounds > 0 && self.transcript.offers_tools(),
            Rejected(Reason::CallAsText)
        );
        self.corrected = true;
        self.transcript.note(TOOL_CALL_AS_TEXT_NOTE);
        Ok(Step::Again)
    }
}

/// How much of the model's context a piece of work took, in tokens.
#[derive(Clone, Copy)]
pub(crate) struct TurnUsage {
    /// What the model leaves for the prompt.
    pub(crate) budget: usize,
    /// The most one of its requests took.
    pub(crate) tokens: usize,
}

/// What one call answered.
pub(crate) struct ToolOutput {
    pub text: String,
    pub frame: Option<ene_rpc::ScreenFrame>,
    /// Whether the call did not do what it was asked to, which the model and the
    /// hooks are told.
    pub failed: bool,
}

impl ToolOutput {
    /// What a call that did not do its work says of it.
    pub(crate) fn failed(text: String) -> Self {
        Self {
            failed: true,
            ..text.into()
        }
    }
}

impl From<String> for ToolOutput {
    fn from(text: String) -> Self {
        Self {
            text,
            frame: None,
            failed: false,
        }
    }
}

/// What the model reads when its own call came back as words, so the next
/// round goes through the tool interface or answers plainly.
const TOOL_CALL_AS_TEXT_NOTE: &str = "Your last message contained a tool call written as text. Call the tool through the tool interface, or answer in plain words.";

/// What the model reads when its last round is spent: the tools are gone, so
/// the turn ends with what the results it read actually say.
const TOOL_ROUNDS_USED_UP_NOTE: &str = "No tool round is left in this turn, and the tools are no longer available. Answer now in plain words: say what was done and what is left undone, and do not claim anything you could not confirm.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        error::rejection,
        testing::{Reply, Scripted, connection_to, models, provider, selection},
    };
    use ene_rpc::model_selection::Role as ModelRole;
    use rig_core::message::ToolName;
    use serde_json::json;
    use std::iter::repeat_n;

    /// What one call of the turn's tool writes, which a request is read for.
    const LOOKED_UP: &str = "one tab is open";

    /// An answer that calls the one tool the turn offers.
    fn calling() -> Reply {
        Reply::call("lookup", json!({"q": "x"}))
    }

    /// A work model reached at the scripted models' `endpoint`.
    async fn work_model(endpoint: &str) -> Result<Model> {
        let connection = connection_to("harbor", provider("openai-compatible", endpoint));
        let selection = selection(ModelRole::Work, "harbor", "fixture");
        models().await?.model(selection, connection).await
    }

    /// The turn's prompt.
    fn prompt() -> Prompt<'static> {
        Prompt {
            system: "be terse",
            summary: "",
            history: &[],
            dynamic: "",
            input: "list the tabs",
        }
    }

    /// The one tool the turn offers.
    fn tools() -> Result<Vec<ToolDefinition>> {
        Ok(vec![ToolDefinition::new(
            ToolName::new("lookup")?,
            "Look something up.",
            json!({"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}),
        )])
    }

    /// One turn of the given model, calling the tool `lookup` for as many
    /// rounds as the script asks for.
    async fn answered(model: &Model, rounds: usize) -> Result<String> {
        let mut agent = Agent::new(
            model,
            Ask {
                prompt: prompt(),
                tools: tools()?,
                rounds,
                max_tokens: None,
            },
        )?;
        loop {
            match agent.step(None).await? {
                Step::Answer(text) => return Ok(text),
                Step::Again => {}
                Step::Act(calls) => {
                    for call in calls {
                        agent.result(&call, Ok(LOOKED_UP.to_owned().into()));
                    }
                }
            }
        }
    }

    /// A turn may call tools as often as its caller allows, and stops at the
    /// rounds it was given: operating a window needs many of them, a dialogue
    /// turn a few.
    #[tokio::test]
    async fn a_turn_takes_as_many_rounds_as_it_is_given() -> Result<()> {
        let models = Scripted::start().await?;
        let last = Reply::say("Two tabs are open.");
        models.answer(ModelRole::Work, repeat_n(calling(), 11).chain([last]));
        let model = work_model(&models.endpoint).await?;
        assert_eq!(answered(&model, 11).await?, "Two tabs are open.");
        assert_eq!(models.asked(ModelRole::Work).len(), 12);
        // The same script against a turn given eight rounds stops at the limit.
        let before = models.asked(ModelRole::Work).len();
        models.answer(ModelRole::Work, [calling()]);
        let error = answered(&model, 8)
            .await
            .err()
            .context("the round limit must hold")?;
        assert!(
            rejection(&error) == Some(Rejected(Reason::ToolRoundsSpent)),
            "{error}"
        );
        assert_eq!(models.asked(ModelRole::Work).len() - before, 9);
        Ok(())
    }

    /// The request after the last round carries no tool, and ends with the note
    /// that tells the model to answer in plain words.
    #[tokio::test]
    async fn the_request_after_the_last_round_has_no_tools_and_ends_with_the_note() -> Result<()> {
        let models = Scripted::start().await?;
        let last = Reply::say("Opened one tab.");
        models.answer(ModelRole::Work, repeat_n(calling(), 8).chain([last]));
        let model = work_model(&models.endpoint).await?;
        assert_eq!(answered(&model, 8).await?, "Opened one tab.");
        let requests = models.asked(ModelRole::Work);
        assert_eq!(requests.len(), 9);
        // The round before the last one still offered the tool.
        assert_eq!(requests[7].tools(), ["lookup"]);
        let last = &requests[8];
        assert!(
            last.tools().is_empty(),
            "the last round offers no tool: {:?}",
            last.tools()
        );
        let messages = last.messages();
        // Everything the last request says, in the order the model reads it.
        let spoken: Vec<&str> = messages
            .iter()
            .flat_map(|message| match &message["content"] {
                serde_json::Value::String(text) => vec![text.as_str()],
                serde_json::Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
        // The note is the last thing the model reads, after the output of the
        // call the last round ran.
        assert_eq!(spoken.last().copied(), Some(TOOL_ROUNDS_USED_UP_NOTE));
        assert!(
            spoken.iter().any(|text| text.contains(LOOKED_UP)),
            "the last round's output is read before the note: {spoken:?}"
        );
        Ok(())
    }

    /// A reply that writes a call out as words after the last round has no
    /// round left to make it in: the turn fails on that, so the markup never
    /// becomes the report of work that did not happen.
    #[tokio::test]
    async fn a_call_written_as_text_after_the_last_round_fails_the_turn() -> Result<()> {
        let models = Scripted::start().await?;
        let last = Reply::say("<tool_calls>\n{\"name\": \"lookup\"}\n</tool_calls>");
        models.answer(ModelRole::Work, repeat_n(calling(), 8).chain([last]));
        let model = work_model(&models.endpoint).await?;
        let error = answered(&model, 8)
            .await
            .err()
            .context("a call written as text with no round left must fail")?;
        assert!(
            rejection(&error) == Some(Rejected(Reason::CallAsText)),
            "{error}"
        );
        Ok(())
    }
}
