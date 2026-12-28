//! What a turn or a draft answers from: the models it reaches, the voice it
//! speaks with, and the conversation as its prompt reads it.

use super::Cause;
use crate::{
    actor::{Actor, now},
    device::perception::Seen,
    journal,
    model::Assignment,
    voice::SpeechSetup,
};
use anyhow::Result;
use ene_core::{conversation::Message, prompt::Prompt, speech_guide::SpeechGuide, text::truncate};
use ene_rpc::{self as w, model_selection::Role};
use serde_json::json;
use std::borrow::Cow;

/// What the companions of a group are told: the voice reaches them all, so one
/// that is not addressed says nothing at all.
const GROUP_INSTRUCTION: &str = "
音声は他のコンパニオンにも届いています。自分宛てか、話題と自分の人格から判断してください。自分宛てでなければ、また「うん」「はい」のような短い相づちや独り言だけで返答を求めていない場合も、ツールを使わず <silent/> とだけ答えてください。";

/// What the one companion that hears a spoken utterance alone is told: there is
/// no group to stay quiet for, so only a backchannel that asks for no answer is.
const VOICE_BACKCHANNEL_INSTRUCTION: &str = "
これは音声入力による発話です。「うん」「はい」「なるほど」「ふーん」のような短い相づちや独り言だけで返答を求めていない場合は、ツールを使わず <silent/> とだけ答えるか、一言だけ短く返してください。";

/// What the quick reply is told, in the dynamic tail so the static prefix it
/// shares with the head stays byte for byte the same.
///
/// It never claims an effect: the head is the one that acts.
pub(super) const QUICK_REPLY_INSTRUCTION: &str = "
これは即答です。1〜2文ですぐに返してください。依頼には受け止め（例：わかった、見てみるね）、簡単な問いには短く答えてよい。完了や結果を断言しない。実行と詳しい答えはこのあと自分がよく考えて行う。";

/// What introduces the quick reply to the head, behind the latest input.
const QUICK_REPLY_ECHO: &str = "[あなたが既に口にした即答]";

/// What the head is told once the quick reply has spoken, right after the echo
/// of what it said: it answers from its own considered turn, corrects the quick
/// reply where it was wrong, and repeats none of it.
const HEAD_AFTER_QUICK_REPLY_INSTRUCTION: &str = "
直前の自分の発言は即答です。よく考えた本回答として、必要なら実行し、補足・訂正（間違っていたら自然に言い直す）をしてください。直前と同じことは繰り返さない。付け足すことがなければ <silent/> だけを出力する。";

/// What one turn or one draft answers from.
pub(super) struct Plan {
    /// The dialogue model, which the turn reaches off the actor.
    pub head: Assignment,
    /// The model that answers first, for a cause that opens with a quick reply.
    /// `None` also when the companion has no such model: the head answers alone.
    pub quick_reply: Option<Assignment>,
    pub embedding: Option<Assignment>,
    /// The voice the turn speaks with, or `None` when the companion has none.
    pub voice: Option<SpeechSetup>,
    pub context: Context,
    /// The store the turn's memory reads are made against, off the actor.
    pub db: sqlx::SqlitePool,
}

/// The conversation as the prompt reads it. Never changed once read.
pub(super) struct Context {
    pub companion: w::Companion,
    pub system: String,
    pub summary: String,
    pub history: Vec<Message>,
    pub mind: w::Mind,
    pub observation: Option<Seen>,
    pub notices: Vec<String>,
    pub input: String,
}

impl Plan {
    /// Reads everything a turn or a draft answers from, on the actor.
    pub(super) async fn read(
        actor: &mut Actor,
        companion: &str,
        turn: &str,
        input: &str,
        cause: Cause,
    ) -> Result<Self> {
        let stored = actor.companion(companion).await?;
        let head = actor.assigned(Some(&stored), Role::Dialogue).await?;
        let budget = head.window();
        let speech = SpeechSetup::read(actor, companion).await?;
        let mut context = Context::read(actor, stored.clone(), turn, input, budget).await?;
        context.system.push_str(instruction(cause));
        if let Some(speech) = &speech {
            context.system.push('\n');
            context.system.push_str(&speech.voice.guide().instructions);
        }
        let quick_reply = if cause == (Cause::Spoken { alone: true }) {
            actor.assigned(Some(&stored), Role::QuickReply).await.ok()
        } else {
            None
        };
        Ok(Self {
            head,
            quick_reply,
            embedding: actor.assigned(None, Role::Embedding).await.ok(),
            voice: speech,
            context,
            db: actor.db.clone(),
        })
    }

    /// How the companion's voice wants a reply written.
    pub(super) fn guide(&self) -> SpeechGuide {
        self.voice
            .as_ref()
            .map_or_else(SpeechGuide::default, |speech| speech.voice.guide())
    }
}

/// What the system prompt ends with, for the causes that have more to say.
fn instruction(cause: Cause) -> &'static str {
    match cause {
        Cause::Spoken { alone: true } => VOICE_BACKCHANNEL_INSTRUCTION,
        Cause::Spoken { alone: false } => GROUP_INSTRUCTION,
        Cause::Typed | Cause::Event | Cause::Schedule => "",
    }
}

impl Context {
    /// The conversation as it stands, which a turn asks its model to answer.
    async fn read(
        actor: &mut Actor,
        companion: w::Companion,
        turn: &str,
        input: &str,
        budget: usize,
    ) -> Result<Self> {
        let mut mind = crate::memory::mind(actor, &companion.id).await?;
        ene_core::mind::expire_emotion(&mut mind.emotion, mind.observed_at, now());
        let notices = actor.stalled(&companion.id);
        let observation = actor
            .activations
            .get(companion.id.as_str())
            .and_then(|active| actor.observations.get(&active.device_id))
            .and_then(|current| current.seen.clone());
        let (summary, history) = {
            let mut db = actor.db.acquire().await?;
            let summary = journal::summary(&mut db, &companion.id).await?;
            let history = journal::prompt_history(&mut db, &companion.id, turn, budget).await?;
            (summary, history)
        };
        Ok(Self {
            system: crate::companion::persona(&companion).dialogue_prompt(),
            summary: summary.text,
            history,
            mind,
            observation,
            notices,
            input: input.to_owned(),
            companion,
        })
    }

    /// The tail of a prompt, which changes with every turn: the time, what the
    /// companion feels and remembers, and what it noticed.
    pub(super) fn dynamic(&self, memories: &[w::Memory]) -> String {
        let memories: Vec<_> = memories
            .iter()
            .map(|memory| json!({"id": memory.id, "text": truncate(&memory.text, 550)}))
            .collect();
        let mut dynamic = json!({
            "time": jiff::ZonedDateTime::now().to_string(),
            "mind": self.mind,
            "perception": self.observation,
            "memories": memories,
        });
        if !self.notices.is_empty() {
            dynamic["notices"] = json!(self.notices);
        }
        dynamic.to_string()
    }

    pub(super) fn prompt<'a>(&'a self, dynamic: &'a str, input: &'a str) -> Prompt<'a> {
        Prompt {
            system: &self.system,
            summary: &self.summary,
            history: &self.history,
            dynamic,
            input,
        }
    }
}

/// The head's latest input, with what the companion already said behind it.
///
/// Both ride in one user message: some providers read a trailing assistant turn
/// as the beginning of the answer rather than as something already said.
pub(super) fn head_input<'a>(input: &'a str, quick_reply: Option<&str>) -> Cow<'a, str> {
    let Some(quick_reply) = quick_reply else {
        return Cow::Borrowed(input);
    };
    Cow::Owned(format!(
        "{input}\n{QUICK_REPLY_ECHO}\n{quick_reply}{HEAD_AFTER_QUICK_REPLY_INSTRUCTION}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The quick reply is echoed behind the input, never as a turn of its own,
    /// and an input the companion said nothing after is its own input.
    #[test]
    fn a_quick_reply_is_echoed_behind_the_input() {
        assert_eq!(head_input("hello", None), "hello");
        let echoed = head_input("hello", Some("hi there"));
        assert!(echoed.starts_with("hello\n"), "{echoed}");
        let echo_at = echoed.find(QUICK_REPLY_ECHO).expect("the echo");
        assert!(echo_at > "hello".len());
        assert!(echoed.ends_with(HEAD_AFTER_QUICK_REPLY_INSTRUCTION));
    }
}
