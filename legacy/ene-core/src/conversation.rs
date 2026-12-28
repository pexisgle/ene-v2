//! What a conversation is made of.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    Trigger,
    /// A tool call a turn made, with the output it answered. Only the prompt
    /// history replays it, as the call and its result: without it the
    /// companion's past self appears to have started work by saying so, and
    /// the next turn imitates that.
    Action,
}

/// One tool call a turn made, as the journal keeps it.
///
/// Its message text is this struct as compact JSON. The output is what the
/// model already read, capped; nothing else about the call is kept.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Action {
    /// The id the call was made with, which the result answers.
    pub call: String,
    pub tool: String,
    /// The arguments as the model sent them, always an object.
    pub arguments: serde_json::Map<String, serde_json::Value>,
    pub output: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Message {
    pub id: String,
    pub turn_id: String,
    pub role: Role,
    pub text: String,
    pub time: i64,
}
