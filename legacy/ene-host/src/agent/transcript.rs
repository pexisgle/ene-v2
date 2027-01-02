//! What the model of one turn has read: the request it answers, and the rules
//! that keep it inside the context the model can take.
//!
//! The request grows only through this type, so every round the model is asked
//! has been fitted first, and the room the prompt, the tool outputs and a
//! picture take is counted in one place.

use super::{Ask, ToolOutput, TurnUsage};
use crate::{
    error::{Reason, Rejected, reject},
    model::{Model, picture},
};
use anyhow::{Result, ensure};
use ene_core::{
    conversation::{Action, Role},
    prompt::Prompt,
};
use rig_core::{
    completion::{
        AssistantContent, AssistantMessage, CompletionRequest, GenerationOptions, Message,
        ToolDefinition, Usage,
    },
    message::{ToolCall, ToolFunction, ToolName, ToolResult, ToolResultContent, UserContent},
};
use std::{borrow::Cow, collections::HashSet, sync::Arc};

/// The request one turn is answered with, and what it took to build it.
pub(super) struct Transcript {
    request: CompletionRequest,
    /// The tokens the opening request is estimated to take, which stands in for
    /// a provider that never says what it charged.
    estimated: usize,
    usage: TurnUsage,
    /// Whether the model is given the picture a call returned.
    reads_pictures: bool,
    /// The message the round of the latest results begins at: those are kept
    /// whole when the outputs are fitted.
    round: usize,
}

impl Transcript {
    /// The opening request of one turn, fitted to what the model takes.
    pub(super) fn new(model: &Model, ask: Ask<'_>) -> Result<Self> {
        let budget = model.budget();
        let history = ask.prompt.history.len();
        let (prompt, estimated) = fit_with_tools(ask.prompt, &ask.tools, budget)?;
        // A history that had to be trimmed filled the whole budget.
        let trimmed = prompt.history.len() < history;
        let longest = model.reply_limit();
        let max_tokens = ask.max_tokens.map_or(longest, |most| most.min(longest));
        Ok(Self {
            request: initial_request(&prompt, ask.tools, max_tokens, model.options()),
            estimated,
            usage: TurnUsage {
                budget,
                tokens: if trimmed { budget } else { 0 },
            },
            reads_pictures: model.reads_pictures(),
            round: 0,
        })
    }

    pub(super) fn request(&self) -> &CompletionRequest {
        &self.request
    }

    /// Whether the model is still offered a tool to call.
    pub(super) fn offers_tools(&self) -> bool {
        !self.request.tools.is_empty()
    }

    /// Takes the tools away, so the next round has to answer in words.
    pub(super) fn take_tools(&mut self) {
        self.request.tools.clear();
    }

    /// Adds the message the model's own reply carried, and states where the
    /// results it asked for begin.
    pub(super) fn asked(&mut self, message: Message) {
        self.request.chat_history.push(Arc::new(message));
        self.round = self.request.chat_history.len();
    }

    /// Adds what one call answered, with the picture it returned kept as the
    /// only one the model reads.
    pub(super) fn result(&mut self, call: &ToolCall, output: &ToolOutput) {
        if output.frame.is_some() {
            self.drop_pictures();
        }
        let result = ToolResult {
            is_error: output.failed,
            ..call.result(result_content(output, self.reads_pictures))
        };
        self.request
            .chat_history
            .push(Arc::new(Message::tool_results(vec![result])));
    }

    /// Adds what the model reads after a reply, which its own words never say.
    pub(super) fn note(&mut self, note: &'static str) {
        self.request
            .chat_history
            .push(Arc::new(Message::user(note)));
    }

    /// Counts what one reply charged: what the provider reported, or what the
    /// request is estimated to take when it reported nothing.
    pub(super) fn charge(&mut self, reported: &Usage) {
        let charged = reported
            .total_tokens
            .or(reported.input_tokens)
            .and_then(|tokens| usize::try_from(tokens).ok())
            .filter(|tokens| *tokens > 0)
            .unwrap_or(self.estimated);
        self.usage.tokens = self.usage.tokens.max(charged);
    }

    pub(super) fn usage(&self) -> TurnUsage {
        self.usage
    }

    /// Brings the tool outputs within the room the context leaves them, which
    /// a picture in the request narrows.
    pub(super) fn fit(&mut self) -> Result<()> {
        let room = tool_room(self.usage.budget, self.holds_picture());
        if tool_context_of(&self.request.chat_history)? > room {
            fit_tool_outputs(&mut self.request.chat_history, self.round, room)?;
        }
        Ok(())
    }

    /// Whether a picture is in the request, which takes its share of the room.
    fn holds_picture(&self) -> bool {
        let mut messages = self.request.chat_history.iter();
        messages.any(|message| message.images().next().is_some())
    }

    /// Removes every picture the request holds, so only the latest is read.
    fn drop_pictures(&mut self) {
        for result in results(&mut self.request.chat_history) {
            result
                .content
                .retain(|item| !matches!(item, ToolResultContent::Image(_)));
        }
    }
}

fn initial_request(
    prompt: &Prompt<'_>,
    tools: Vec<ToolDefinition>,
    max_tokens: u64,
    options: GenerationOptions,
) -> CompletionRequest {
    let mut request = CompletionRequest::new(format!(
        "[Current context]\n{}\n[Latest input]\n{}",
        prompt.dynamic, prompt.input
    ))
    .options(options);
    let offered: HashSet<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    // The history goes before the request's own prompt, which stays the last
    // message a wire reads as the turn's input.
    let mut history = vec![Arc::new(Message::system(prompt.system))];
    if !prompt.summary.is_empty() {
        history.push(Arc::new(Message::system(format!(
            "Previous conversation summary: {}",
            prompt.summary
        ))));
    }
    for message in prompt.history {
        history.extend(replayed(message, &offered).into_iter().map(Arc::new));
    }
    request.chat_history.splice(0..0, history);
    request.tools = tools.into_iter().map(Arc::new).collect();
    request.max_tokens = Some(max_tokens);
    request
}

/// The messages one journal message replays as.
///
/// An action is the call the turn made followed by its result, which is what
/// the model read then: shown as the turn's own words instead, the companion's
/// past self appears to start work by saying so, and the next turn imitates it.
///
/// A call to a tool this request does not offer is left out, so a turn without
/// tools or a quick reply that never had `work` carries no call it could not
/// have made. Each action replayed whole keeps a call and its result together.
fn replayed(message: &ene_core::conversation::Message, offered: &HashSet<&str>) -> Vec<Message> {
    match message.role {
        Role::User => vec![Message::user(&message.text)],
        Role::Assistant => vec![Message::assistant(&message.text)],
        Role::Trigger => vec![Message::user(format!("[Host event] {}", message.text))],
        Role::Action => action_messages(&message.text, offered),
    }
}

/// The call and the result an action message states, or nothing when it names a
/// tool the request does not offer or holds no call this history can replay.
fn action_messages(text: &str, offered: &HashSet<&str>) -> Vec<Message> {
    let Ok(action) = serde_json::from_str::<Action>(text) else {
        return Vec::new();
    };
    if !offered.contains(action.tool.as_str()) {
        return Vec::new();
    }
    let Ok(name) = ToolName::new(action.tool) else {
        return Vec::new();
    };
    let call = ToolCall::from_wire(
        action.call,
        ToolFunction::new(name, serde_json::Value::Object(action.arguments)),
    );
    let result = call.result(vec![ToolResultContent::text(&action.output)]);
    vec![
        Message::Assistant(AssistantMessage::new(vec![AssistantContent::ToolCall(
            call,
        )])),
        Message::tool_results(vec![result]),
    ]
}

/// The tokens kept free for the provider's own framing of a request.
const PROMPT_RESERVE_TOKENS: usize = 512;

/// The prompt fitted to what `tools` leave of `budget`, with the tokens the
/// turn is estimated to read.
///
/// Tool definitions take their share of the same token budget the prompt is
/// fitted to, so they are weighed in tokens rather than in the bytes they
/// occupy. A prompt that still cannot fit is reported with the sizes that kept
/// it out; their content stays out of the log.
fn fit_with_tools<'a>(
    prompt: Prompt<'a>,
    tools: &[ToolDefinition],
    budget: usize,
) -> Result<(Prompt<'a>, usize)> {
    let tool_bytes = serde_json::to_vec(tools)?.len();
    let tool_tokens = estimated_tokens(tool_bytes);
    let room = budget.saturating_sub(tool_tokens.saturating_add(PROMPT_RESERVE_TOKENS));
    let fixed_tokens = prompt.fixed_tokens();
    let Some(fitted) = prompt.fit(room) else {
        tracing::warn!(
            budget,
            room,
            fixed_tokens,
            tool_tokens,
            tool_bytes,
            tools = tools.len(),
            "prompt does not fit the model context"
        );
        return Err(reject(Reason::ContextExceeded));
    };
    let estimated = fitted.estimated_tokens().saturating_add(tool_tokens);
    Ok((fitted, estimated))
}

/// What a tool result tells the model when the call returned a picture the model
/// is not given, so that nothing is dropped in silence.
const PICTURE_DROPPED: &str = "(a picture was returned but this model is not given pictures)";

/// What the model reads for a tool result: its text, with the one picture a call
/// may return kept for a model that reads pictures and named in the text for a
/// model that reads text alone.
///
/// Every tool returns its picture, whichever its caller; whether the model is
/// given it belongs here, with the rules that know what the model reads.
fn result_content(output: &ToolOutput, reads_pictures: bool) -> Vec<ToolResultContent> {
    let text = shortened_output(&output.text);
    match &output.frame {
        Some(frame) if reads_pictures => vec![
            ToolResultContent::text(text),
            ToolResultContent::Image(picture(frame)),
        ],
        Some(_) => vec![ToolResultContent::text(format!(
            "{text}\n{PICTURE_DROPPED}"
        ))],
        None => vec![ToolResultContent::text(text)],
    }
}

/// Bytes converted to the tokens everything the budget weighs is measured in.
fn estimated_tokens(bytes: usize) -> usize {
    bytes.div_ceil(BYTES_PER_TOKEN)
}

/// How much of a long tool output is kept from its start and from its end, in
/// bytes. One that fits in both together is kept whole.
const OUTPUT_HEAD: usize = 8_000;
const OUTPUT_TAIL: usize = 4_000;

/// `text` with the middle of a long one left out.
///
/// A tool that writes its answer in a fixed order (a window tree with the rows
/// after a long value, a command with its exit code on the last line) says
/// what matters at the end as often as at the start. What stands for the middle
/// says how much it was, so the model knows what it did not read.
fn shortened_output(text: &str) -> Cow<'_, str> {
    if text.len() <= OUTPUT_HEAD + OUTPUT_TAIL {
        return Cow::Borrowed(text);
    }
    let head = &text[..text.floor_char_boundary(OUTPUT_HEAD)];
    let tail = &text[text.ceil_char_boundary(text.len() - OUTPUT_TAIL)..];
    let omitted = text.len() - head.len() - tail.len();
    Cow::Owned(format!("{head}\n[... {omitted} bytes omitted ...]\n{tail}"))
}

/// The context reserved for one resized screen frame, in tokens. Only the
/// latest frame is kept.
const SCREEN_FRAME_TOKENS: usize = 2048;

/// Tool output is measured in bytes against a budget in tokens. Three bytes a
/// token is exact for Japanese and errs safe for ASCII JSON, which runs closer
/// to four, so every byte count weighed against the budget converts at this
/// rate.
const BYTES_PER_TOKEN: usize = 3;

/// The bytes tool calls and their outputs may take: half the budget, less the
/// frame the latest screenshot keeps.
fn tool_room(budget: usize, frame: bool) -> usize {
    (budget / 2).saturating_sub(usize::from(frame) * SCREEN_FRAME_TOKENS) * BYTES_PER_TOKEN
}

/// An output of an earlier round longer than this many bytes yields its place
/// first, so a long session keeps working instead of stalling.
const OMIT_TOOL_OUTPUT_ABOVE_BYTES: usize = 2000;

const OMITTED_TOOL_OUTPUT: &str = "[Previous tool output omitted to preserve context]";

const TRIMMED_TOOL_OUTPUT: &str = "\n[Output trimmed to fit the context]";

/// Brings the tool context within `room` bytes: large outputs of the rounds
/// before `round` yield first, then those of that round and after are cut from
/// their ends, so one long reply narrows the model's view instead of ending the
/// turn. Fails only when the calls themselves exceed the room.
fn fit_tool_outputs(history: &mut [Arc<Message>], round: usize, room: usize) -> Result<()> {
    for text in outputs(&mut history[..round]) {
        if text.len() > OMIT_TOOL_OUTPUT_ABOVE_BYTES {
            OMITTED_TOOL_OUTPUT.clone_into(text);
        }
    }
    let mut excess = tool_context_of(history)?.saturating_sub(room);
    for text in outputs(&mut history[round..]) {
        let whole = text.len();
        if excess == 0 || whole <= TRIMMED_TOOL_OUTPUT.len() {
            continue;
        }
        let kept = whole.saturating_sub(excess + TRIMMED_TOOL_OUTPUT.len());
        text.truncate(text.floor_char_boundary(kept));
        text.push_str(TRIMMED_TOOL_OUTPUT);
        excess = excess.saturating_sub(whole - text.len());
    }
    let total = tool_context_of(history)?;
    if total > room {
        // Sizes only: the outputs themselves stay out of the log.
        tracing::warn!(total, room, "tool calls exceed the context left for them");
    }
    ensure!(total <= room, Rejected(Reason::ContextExceeded));
    Ok(())
}

/// The bytes one tool output is counted for beside its text: the call it names
/// and the fields that frame it.
const OUTPUT_FRAMING_BYTES: usize = 128;

/// The bytes the tool calls and their outputs take of the context.
fn tool_context_of(history: &[Arc<Message>]) -> Result<usize> {
    let mut total = 0;
    for message in history {
        if let Message::Assistant(assistant) = message.as_ref()
            && assistant.tool_calls().next().is_some()
        {
            total += serde_json::to_vec(message.as_ref())?.len();
        }
        for item in message.results().flat_map(|result| &result.content) {
            if let ToolResultContent::Text(text) = item {
                total += text.text.len() + OUTPUT_FRAMING_BYTES;
            }
        }
    }
    Ok(total)
}

/// Every tool result `history` holds, oldest first.
fn results(history: &mut [Arc<Message>]) -> impl Iterator<Item = &mut ToolResult> {
    let messages = history.iter_mut().map(Arc::make_mut);
    let parts = messages.filter_map(|message| match message {
        Message::User { content } => Some(content),
        _ => None,
    });
    parts.flatten().filter_map(|part| match part {
        UserContent::ToolResult(result) => Some(result),
        _ => None,
    })
}

/// The text of every tool result `history` holds, oldest first.
fn outputs(history: &mut [Arc<Message>]) -> impl Iterator<Item = &mut String> {
    let items = results(history).flat_map(|result| &mut result.content);
    items.filter_map(|item| match item {
        ToolResultContent::Text(text) => Some(&mut text.text),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use rig_core::message::CallId;
    use serde_json::json;

    fn tool_result(id: &str, text: String) -> Result<Arc<Message>> {
        Ok(Arc::new(Message::tool_results(vec![ToolResult {
            call: CallId::from_wire(id),
            name: ToolName::new("shell")?,
            content: vec![ToolResultContent::text(text)],
            is_error: false,
        }])))
    }

    fn only_text(message: &Message) -> String {
        texts(std::slice::from_ref(message)).concat()
    }

    /// The texts of every tool result `messages` carry, oldest first.
    fn texts<'a>(messages: impl IntoIterator<Item = &'a Message>) -> Vec<String> {
        let messages = messages.into_iter();
        let results = messages.flat_map(Message::results);
        let items = results.flat_map(|result| &result.content);
        items
            .filter_map(|item| match item {
                ToolResultContent::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect()
    }

    /// A transcript of a turn that has read nothing yet.
    fn transcript(reads_pictures: bool) -> Transcript {
        Transcript {
            request: CompletionRequest::new("hi"),
            estimated: 0,
            usage: TurnUsage {
                budget: 1_000_000,
                tokens: 0,
            },
            reads_pictures,
            round: 0,
        }
    }

    fn call(id: &str) -> Result<ToolCall> {
        Ok(ToolCall::from_wire(
            id.to_owned(),
            ToolFunction::new(ToolName::new("screen")?, json!({})),
        ))
    }

    fn picture() -> ene_rpc::ScreenFrame {
        ene_rpc::ScreenFrame::new(vec![1, 2, 3])
    }

    fn screen(text: &str) -> ToolOutput {
        ToolOutput {
            text: text.into(),
            frame: Some(picture()),
            failed: false,
        }
    }

    /// How many pictures the request carries.
    fn pictures(transcript: &Transcript) -> usize {
        let messages = transcript.request.chat_history.iter();
        messages.flat_map(|message| message.images()).count()
    }

    /// A picture a call returned reaches a model that reads pictures, whichever
    /// caller made the call, and a model that reads text alone is told that one
    /// was returned instead of losing it in silence.
    #[test]
    fn a_picture_is_kept_for_a_model_that_reads_one_and_named_for_a_model_that_does_not()
    -> Result<()> {
        let said = |frame, reads_pictures| {
            let output = ToolOutput {
                text: "the screen".into(),
                frame,
                failed: false,
            };
            let content = result_content(&output, reads_pictures);
            let message = Message::tool_results(vec![call("call-1")?.result(content)]);
            anyhow::Ok((only_text(&message), message.images().count()))
        };
        assert_eq!(said(Some(picture()), true)?, ("the screen".into(), 1));
        let named = format!("the screen\n{PICTURE_DROPPED}");
        assert_eq!(said(Some(picture()), false)?, (named, 0));
        // A result without a picture is the text alone, whichever the model
        // reads.
        for reads_pictures in [true, false] {
            assert_eq!(said(None, reads_pictures)?, ("the screen".into(), 0));
        }
        Ok(())
    }

    /// Only the latest picture is read, so a turn that looks at several screens
    /// spends the room of one: what each result said stays beside them.
    #[test]
    fn the_transcript_keeps_one_picture_and_the_words_of_every_result() -> Result<()> {
        let mut transcript = transcript(true);
        let (first, second) = (call("call-1")?, call("call-2")?);
        transcript.asked(Message::assistant("looking"));
        transcript.result(&first, &screen("the first screen"));
        transcript.asked(Message::assistant("looking again"));
        transcript.result(&second, &screen("the second screen"));
        assert_eq!(pictures(&transcript), 1, "a turn reads one picture");
        let history = &transcript.request.chat_history;
        assert_eq!(
            texts(history.iter().map(Arc::as_ref)),
            ["the first screen", "the second screen"],
            "an older result loses its picture, never its words"
        );
        let latest = history.last().context("no result was kept")?;
        assert_eq!(latest.images().count(), 1, "the latest picture is kept");
        Ok(())
    }

    /// One tool definition whose JSON runs to about `bytes` bytes.
    fn tool_of_about(bytes: usize) -> Result<ToolDefinition> {
        Ok(ToolDefinition::new(
            ToolName::new("mcp__files_read")?,
            "a".repeat(bytes),
            serde_json::json!({}),
        ))
    }

    fn prompt_of<'a>(system: &'a str) -> Prompt<'a> {
        Prompt {
            system,
            summary: "",
            history: &[],
            dynamic: "",
            input: "brief",
        }
    }

    /// Definitions are weighed in tokens, as the rest of the prompt is: some leave
    /// room for it, and some leave none.
    #[test]
    fn tool_definitions_share_the_budget_with_the_prompt() -> Result<()> {
        let budget = 16_000;
        let prompt = || prompt_of("system");
        let tools = [tool_of_about(20_000)?];
        let (_, estimated) = fit_with_tools(prompt(), &tools, budget)?;
        let weight = estimated_tokens(serde_json::to_vec(&tools)?.len());
        assert_eq!(estimated, prompt().fixed_tokens() + weight);

        let refused = fit_with_tools(prompt(), &[tool_of_about(60_000)?], budget).err();
        let refused = refused.context("no room is left")?.to_string();
        assert!(refused.contains("exceeds the model's context"), "{refused}");
        Ok(())
    }

    #[test]
    fn older_large_tool_outputs_yield_and_the_latest_round_is_kept() -> Result<()> {
        let mut history = vec![
            Arc::new(Message::system("system")),
            tool_result("call-1", "あ".repeat(5000))?,
            tool_result("call-2", "short".into())?,
            Arc::new(Message::assistant("working")),
            tool_result("call-3", "い".repeat(5000))?,
        ];
        let room = tool_context_of(&history)? - 1;
        fit_tool_outputs(&mut history, 4, room)?;
        assert_eq!(only_text(&history[1]), OMITTED_TOOL_OUTPUT);
        assert_eq!(only_text(&history[2]), "short");
        assert_eq!(only_text(&history[4]).chars().count(), 5000);
        Ok(())
    }

    #[test]
    fn a_latest_output_too_long_for_the_room_is_trimmed_not_fatal() -> Result<()> {
        let mut history = vec![
            Arc::new(Message::system("system")),
            tool_result("call-1", "a".repeat(5000))?,
            tool_result("call-2", "い".repeat(4000))?,
        ];
        let room = 3000;
        fit_tool_outputs(&mut history, 2, room)?;
        let after = tool_context_of(&history)?;
        assert!(after <= room);
        assert_eq!(only_text(&history[1]), OMITTED_TOOL_OUTPUT);
        let latest = only_text(&history[2]);
        assert!(latest.starts_with('い') && latest.ends_with(TRIMMED_TOOL_OUTPUT));
        Ok(())
    }

    #[test]
    fn outputs_inside_the_room_are_kept_whole() -> Result<()> {
        let mut history = vec![tool_result("call-1", "x".repeat(1000))?];
        let before = tool_context_of(&history)?;
        fit_tool_outputs(&mut history, 0, before)?;
        assert_eq!(tool_context_of(&history)?, before);
        assert_eq!(only_text(&history[0]).len(), 1000);
        Ok(())
    }

    /// What a tool writes last (the rows after a long value, a command's exit
    /// code) says as much as what it writes first, so a long output keeps both
    /// ends and says how much it left out, never tearing a character.
    #[test]
    fn a_long_output_keeps_both_of_its_ends() {
        let text = format!("first row\n{}\nlast row", "あ".repeat(20_000));
        let fitted = shortened_output(&text);
        assert!(fitted.starts_with("first row\nあ"));
        assert!(fitted.ends_with("あ\nlast row"));
        let (head, rest) = fitted.split_once("\n[... ").expect("the marker");
        let (count, tail) = rest
            .split_once(" bytes omitted ...]\n")
            .expect("the whole marker");
        let count: usize = count.parse().expect("the count the marker states");
        assert_eq!(head.len() + count + tail.len(), text.len());
        assert!((OUTPUT_HEAD - 2..=OUTPUT_HEAD).contains(&head.len()));
        assert!((OUTPUT_TAIL - 2..=OUTPUT_TAIL).contains(&tail.len()));
        // One that fits in both ends together is handed on as it is.
        let whole = "a".repeat(OUTPUT_HEAD + OUTPUT_TAIL);
        assert!(matches!(shortened_output(&whole), Cow::Borrowed(_)));
    }

    #[test]
    fn the_tool_room_is_counted_in_tokens_and_leaves_a_frame_its_share() {
        // An 8192-token local model keeps a 7168-token budget; a screenshot
        // and a window list must both fit in it.
        assert_eq!(tool_room(7168, false), 3584 * BYTES_PER_TOKEN);
        assert_eq!(
            tool_room(7168, true),
            (3584 - SCREEN_FRAME_TOKENS) * BYTES_PER_TOKEN
        );
        assert_eq!(tool_room(1000, true), 0);
    }
}
