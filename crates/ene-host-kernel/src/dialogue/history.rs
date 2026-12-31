//! One companion's prompt history: the timeline, with the recorded turns
//! replayed in place.
//!
//! A turn replays natively only where its place in the message sequence is
//! known, and then exactly as it was sent; everything else is projected as plain
//! text, so nothing the person said is lost. A `local_only` turn replays only
//! into a local connection.

use crate::models::{ResolvedModel, is_local_connection};
use ene_domain::{
    id::{CompanionId, MessageId, TurnId},
    types::SpeakerKind,
};
use ene_plugin_abi::model::{AssistantContent, AssistantMessage, CallId, Message, UserContent};
use ene_store::{
    timeline::StoredMessage,
    turns::{TurnRecord, TurnStepKind, TurnStepRecord},
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// The history one model call reads.
#[derive(Debug)]
pub(crate) struct ProjectedHistory {
    /// The messages, in the order they were said.
    pub messages: Vec<Message>,
    /// A turn that must not leave this machine is included.
    pub local_only: bool,
}

/// Projects one companion's history for one model call. `timeline` holds the
/// messages after `covered_up_to`, oldest first.
pub(crate) fn project(
    companion_id: &CompanionId,
    timeline: &[StoredMessage],
    turns: &[(TurnRecord, Vec<TurnStepRecord>)],
    covered_up_to: Option<i64>,
    older_messages_missing: bool,
    model: &ResolvedModel,
) -> ProjectedHistory {
    let local = is_local_connection(&model.connection);
    let mut answering: BTreeMap<&MessageId, Replay<'_>> = BTreeMap::new();
    let mut unprompted: VecDeque<Replay<'_>> = VecDeque::new();
    for (turn, steps) in turns {
        if !replays(
            turn,
            steps,
            timeline,
            covered_up_to,
            older_messages_missing,
            local,
        ) {
            continue;
        }
        let messages = replay_steps(steps, model);
        if messages.is_empty() {
            continue;
        }
        let replay = Replay { turn, messages };
        match turn.message_id.as_ref() {
            Some(answered) => {
                answering.entry(answered).or_insert(replay);
            }
            None => unprompted.push_back(replay),
        }
    }

    let mut history = History::default();
    for stored in timeline {
        // A turn that answers nothing comes before the first message said after
        // it, whether or not the one it followed is still there.
        while let Some(replay) =
            unprompted.pop_front_if(|replay| replay.turn.after_seq < stored.seq)
        {
            history.replay(replay);
        }
        if let Some(replay) = answering.remove(&stored.id) {
            // The answer directly follows the question, as it was sent.
            history.replay(replay);
        } else if !stored
            .turn_id
            .as_ref()
            .is_some_and(|turn_id| history.replayed.contains(turn_id))
        {
            // What a replayed turn said is already in its steps.
            history.messages.push(plain_message(companion_id, stored));
        }
    }
    for replay in unprompted {
        history.replay(replay);
    }
    drop_dangling_tool_calls(&mut history.messages);
    ProjectedHistory {
        messages: history.messages,
        local_only: history.local_only,
    }
}

/// Whether one recorded turn is replayed in place, or left out.
fn replays(
    turn: &TurnRecord,
    steps: &[TurnStepRecord],
    timeline: &[StoredMessage],
    covered_up_to: Option<i64>,
    older_messages_missing: bool,
    local: bool,
) -> bool {
    // A failed turn may have had its message taken back out of the timeline, a
    // running one has not spoken yet, and a local-only one never leaves the
    // machine it was produced on.
    if turn.state == "failed" || turn.ended_at.is_none() || (turn.local_only && !local) {
        return false;
    }
    match turn.message_id.as_ref() {
        // The answer replays only where its question is still in the page.
        Some(answered) => {
            !covered_up_to.is_some_and(|up_to| turn.after_seq <= up_to)
                && timeline.iter().any(|message| &message.id == answered)
        }
        // A turn that answers nothing comes before the first message said after
        // it, and has lost its place when the page was cut off before it.
        None => {
            steps.iter().any(|step| step.kind == TurnStepKind::Response)
                && !covered_up_to.is_some_and(|up_to| turn.after_seq < up_to)
                && !(older_messages_missing
                    && timeline
                        .first()
                        .is_some_and(|first| turn.after_seq < first.seq))
        }
    }
}

/// One turn whose recorded steps are sent again as they were.
struct Replay<'a> {
    turn: &'a TurnRecord,
    messages: Vec<Message>,
}

/// The history as it is put together.
#[derive(Default)]
struct History<'a> {
    messages: Vec<Message>,
    replayed: BTreeSet<&'a TurnId>,
    local_only: bool,
}

impl<'a> History<'a> {
    fn replay(&mut self, replay: Replay<'a>) {
        self.local_only |= replay.turn.local_only;
        self.replayed.insert(&replay.turn.id);
        self.messages.extend(replay.messages);
    }
}

/// One timeline message as the model reads it: the companion's own words are
/// `assistant`, everyone else is labelled.
fn plain_message(companion_id: &CompanionId, message: &StoredMessage) -> Message {
    let own = message.speaker_kind == SpeakerKind::Companion
        && message.companion_id.as_ref() == Some(companion_id);
    if own {
        Message::Assistant(AssistantMessage::new(vec![AssistantContent::text(
            message.text.clone(),
        )]))
    } else {
        Message::User {
            content: vec![UserContent::text(labelled(message))],
        }
    }
}

/// Someone else's words, under the name they said them and with the files they
/// sent.
fn labelled(message: &StoredMessage) -> String {
    let mut text = format!("[{}]: {}", message.speaker_name, message.text);
    for file in crate::state::attachments_of(&message.attachments_json) {
        text.push_str(&crate::attachment_text(&file));
    }
    text
}

/// One turn's steps as the model reads them, in position order. Steps of another
/// connection or model keep their text but lose their `native` items.
fn replay_steps(steps: &[TurnStepRecord], current: &ResolvedModel) -> Vec<Message> {
    let mut messages = Vec::new();
    for step in steps {
        let foreign = step.connection_id.as_ref() != Some(&current.connection.id)
            || step.model.as_deref() != Some(current.model_id.as_str());
        match step.kind {
            TurnStepKind::Input | TurnStepKind::ToolResult => {
                let Ok(message) = serde_json::from_str::<Message>(&step.parts_json) else {
                    continue;
                };
                messages.push(message);
            }
            TurnStepKind::Response => {
                let Ok(assistant) = serde_json::from_str::<AssistantMessage>(&step.parts_json)
                else {
                    continue;
                };
                let assistant = if foreign {
                    without_native(&assistant)
                } else {
                    assistant
                };
                if assistant.content.is_empty() {
                    continue;
                }
                messages.push(Message::Assistant(assistant));
            }
        }
    }
    messages
}

/// The same answer without the provider items it was decoded from: what a
/// different wire, provider or model may still read.
pub(crate) fn without_native(assistant: &AssistantMessage) -> AssistantMessage {
    AssistantMessage::new(
        assistant
            .content
            .iter()
            .cloned()
            .map(AssistantContent::into_canonical)
            .collect(),
    )
    .with_origin(assistant.origin.clone())
    .with_stop(assistant.stop.clone())
}

/// Removes tool calls that never got a result, and the messages left empty by
/// it: a round that hit the tool limit or a turn the person stopped may have
/// recorded a call the head never ran, which several providers refuse.
fn drop_dangling_tool_calls(messages: &mut Vec<Message>) {
    let answered: BTreeSet<CallId> = messages
        .iter()
        .filter_map(tool_results)
        .flatten()
        .filter_map(UserContent::as_tool_result)
        .map(|result| result.call.clone())
        .collect();
    for message in messages.iter_mut() {
        let Message::Assistant(assistant) = message else {
            continue;
        };
        let kept: Vec<AssistantContent> = assistant
            .content
            .iter()
            .filter(|content| match content {
                AssistantContent::ToolCall(call) => answered.contains(&call.id),
                _ => true,
            })
            .cloned()
            .collect();
        *assistant = AssistantMessage::new(kept)
            .with_origin(assistant.origin.clone())
            .with_stop(assistant.stop.clone());
    }
    let asked: BTreeSet<CallId> = messages
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .flat_map(AssistantMessage::tool_calls)
        .map(|call| call.id.clone())
        .collect();
    for message in messages.iter_mut() {
        if let Message::User { content } = message {
            content.retain(|part| match part {
                UserContent::ToolResult(result) => asked.contains(&result.call),
                _ => true,
            });
        }
    }
    messages.retain(|message| match message {
        Message::System { .. } => true,
        Message::User { content } => !content.is_empty(),
        Message::Assistant(assistant) => !assistant.content.is_empty(),
    });
}

/// Every tool result one message hands back, if it hands back any.
fn tool_results(message: &Message) -> Option<&[UserContent]> {
    match message {
        Message::User { content } => Some(content),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::StoredConnection;
    use ene_domain::{id::ConnectionId, safety::Attachment, types::Modality};

    const NOW: &str = "2026-01-01T00:00:00Z";

    fn stored(
        seq: i64,
        kind: SpeakerKind,
        companion: Option<&str>,
        name: &str,
        text: &str,
    ) -> StoredMessage {
        StoredMessage {
            seq,
            id: MessageId::new_uuid(),
            speaker_kind: kind,
            companion_id: companion.map(CompanionId::from),
            speaker_name: name.to_owned(),
            turn_id: None,
            origin_utterance_id: None,
            origin_client_id: None,
            input: None,
            text: text.to_owned(),
            attachments_json: "[]".to_owned(),
            interrupted: false,
            internal_tool_json: None,
            created_at: NOW.to_owned(),
            cause_kind: None,
            cause_label: None,
            witness_companion_ids: vec![CompanionId::from("ene")],
        }
    }

    /// The person's own words.
    fn said(seq: i64, text: &str) -> StoredMessage {
        stored(seq, SpeakerKind::User, None, "ユーザー", text)
    }

    fn model(local: bool) -> ResolvedModel {
        ResolvedModel {
            slot: "language".to_owned(),
            connection: StoredConnection {
                id: ConnectionId::from("conn"),
                adapter: if local { "local" } else { "fake" }.to_owned(),
                label: "a provider".to_owned(),
                endpoint: None,
                secret_slot: None,
                settings: serde_json::Map::new(),
                is_local: local,
            },
            model_id: "model".to_owned(),
            settings: serde_json::Map::new(),
            modality: Modality::Language,
        }
    }

    fn turn(
        id: &str,
        after_seq: i64,
        message: Option<&StoredMessage>,
        local_only: bool,
    ) -> TurnRecord {
        TurnRecord {
            id: TurnId::from(id),
            companion_id: CompanionId::from("ene"),
            cause_kind: "user.text".to_owned(),
            cause_label: None,
            cause_text: None,
            utterance_id: None,
            client_id: None,
            message_id: message.map(|message| message.id.clone()),
            after_seq,
            local_only,
            state: "completed".to_owned(),
            failure_reason: None,
            started_at: NOW.to_owned(),
            ended_at: Some(NOW.to_owned()),
        }
    }

    fn step(turn_id: &str, position: i64, kind: TurnStepKind, text: &str) -> TurnStepRecord {
        let parts_json = match kind {
            TurnStepKind::Response => {
                serde_json::to_string(&AssistantMessage::new(vec![AssistantContent::text(text)]))
                    .unwrap_or_default()
            }
            _ => serde_json::to_string(&Message::User {
                content: vec![UserContent::text(text)],
            })
            .unwrap_or_default(),
        };
        TurnStepRecord {
            turn_id: TurnId::from(turn_id),
            position,
            kind,
            parts_json,
            connection_id: Some(ConnectionId::from("conn")),
            model: Some("model".to_owned()),
        }
    }

    /// A turn that answered `message`, as the kernel records it.
    fn answered(
        id: &str,
        message: &StoredMessage,
        question: &str,
        answer: &str,
    ) -> (TurnRecord, Vec<TurnStepRecord>) {
        (
            turn(id, message.seq, Some(message), false),
            vec![
                step(id, 0, TurnStepKind::Input, question),
                step(id, 1, TurnStepKind::Response, answer),
            ],
        )
    }

    fn text_of(message: &Message) -> String {
        match message {
            Message::System { content } => content.clone(),
            Message::User { content } => content
                .iter()
                .filter_map(|part| part.as_text().map(str::to_owned))
                .collect::<Vec<_>>()
                .join("\n"),
            Message::Assistant(assistant) => assistant.text(),
        }
    }

    fn texts(history: &ProjectedHistory) -> Vec<String> {
        history.messages.iter().map(text_of).collect()
    }

    #[test]
    fn an_answer_is_replayed_where_its_question_was() {
        let (first, other) = (said(1, "おはよう"), said(2, "なんでもない話"));
        let answer = stored(3, SpeakerKind::Companion, Some("ene"), "エネ", "おはよう！");
        let mut answer = answer;
        answer.turn_id = Some(TurnId::from("t1"));
        let timeline = [first.clone(), other.clone(), answer];
        let turns = [answered("t1", &first, "おはよう", "おはよう！")];

        let history = project(
            &CompanionId::from("ene"),
            &timeline,
            &turns,
            None,
            false,
            &model(false),
        );

        assert_eq!(
            texts(&history),
            ["おはよう", "おはよう！", "[ユーザー]: なんでもない話"],
            "the answer follows its question, and the saved message is not said twice"
        );
        assert!(!history.local_only);
    }

    #[test]
    fn a_turn_that_answers_nothing_follows_the_message_it_came_after() {
        let first = said(1, "おはよう");
        let (record, steps) = answered("t1", &first, "おはよう", "おはよう！");
        // A time-driven murmur: it answers no message and comes after the first.
        let murmur = turn("t2", first.seq, None, false);
        let timeline = [first, said(2, "静かだね")];

        let history = project(
            &CompanionId::from("ene"),
            &timeline,
            &[
                (record, steps),
                (
                    murmur,
                    vec![step("t2", 0, TurnStepKind::Response, "ひまだなあ")],
                ),
            ],
            None,
            false,
            &model(false),
        );

        assert_eq!(
            texts(&history),
            [
                "おはよう",
                "おはよう！",
                "ひまだなあ",
                "[ユーザー]: 静かだね"
            ]
        );
    }

    #[test]
    fn what_the_summary_covers_is_not_replayed_again() {
        let (first, second) = (said(1, "むかしの話"), said(2, "最近の話"));
        let turns = [
            answered("t1", &first, "むかしの話", "そうだね"),
            answered("t2", &second, "最近の話", "うん"),
        ];

        let history = project(
            &CompanionId::from("ene"),
            std::slice::from_ref(&second),
            &turns,
            Some(1),
            false,
            &model(false),
        );

        assert_eq!(texts(&history), ["最近の話", "うん"]);
    }

    #[test]
    fn a_local_only_turn_is_read_only_where_it_was_produced() {
        // An observation is no message in the timeline: only the turn holds it.
        let question = said(2, "どう？");
        let mut local = turn("t1", 1, None, true);
        local.cause_kind = "presence.observation".to_owned();
        let turns = [
            (
                local,
                vec![
                    step("t1", 0, TurnStepKind::Input, "画面に変更がある"),
                    step("t1", 1, TurnStepKind::Response, "見えたよ"),
                ],
            ),
            answered("t2", &question, "どう？", "なんともない"),
        ];
        let timeline = [question];

        let cloud = project(
            &CompanionId::from("ene"),
            &timeline,
            &turns,
            None,
            false,
            &model(false),
        );
        assert_eq!(
            texts(&cloud),
            ["どう？", "なんともない"],
            "an observation a local model was trusted with never leaves the machine"
        );
        assert!(!cloud.local_only);

        let here = project(
            &CompanionId::from("ene"),
            &timeline,
            &turns,
            None,
            false,
            &model(true),
        );
        assert_eq!(
            texts(&here),
            ["画面に変更がある", "見えたよ", "どう？", "なんともない"]
        );
        assert!(here.local_only, "the call has to stay local");
    }

    #[test]
    fn a_turn_older_than_a_cut_off_page_is_left_out() {
        let newer = said(5, "近ごろの話");
        let murmur = turn("t1", 1, None, false);
        let steps = vec![step("t1", 0, TurnStepKind::Response, "むかしむかし")];

        let history = project(
            &CompanionId::from("ene"),
            std::slice::from_ref(&newer),
            &[(murmur, steps)],
            None,
            true,
            &model(false),
        );
        assert_eq!(
            texts(&history),
            ["[ユーザー]: 近ごろの話"],
            "a turn whose place was cut off is not replayed in the wrong order"
        );

        // Without the cut, it still comes before the window.
        let whole = project(
            &CompanionId::from("ene"),
            std::slice::from_ref(&newer),
            &[(
                turn("t1", 1, None, false),
                vec![step("t1", 0, TurnStepKind::Response, "むかしむかし")],
            )],
            None,
            false,
            &model(false),
        );
        assert_eq!(texts(&whole), ["むかしむかし", "[ユーザー]: 近ごろの話"]);
    }

    #[test]
    fn a_plain_message_carries_the_files_that_came_with_it() {
        let mut message = said(1, "これを読んで");
        message.attachments_json = serde_json::to_string(&[Attachment {
            name: "memo.txt".to_owned(),
            content: "牛乳を買う".to_owned(),
        }])
        .expect("the fixture is a list");

        let history = project(
            &CompanionId::from("ene"),
            &[message],
            &[],
            None,
            false,
            &model(false),
        );

        assert_eq!(
            texts(&history),
            ["[ユーザー]: これを読んで\n\n（添付ファイル: memo.txt）\n牛乳を買う"]
        );
    }

    /// A turn that cannot be replayed leaves the person's message in plain text:
    /// a failed turn, one still running, and one whose steps no longer decode.
    #[test]
    fn a_turn_that_cannot_be_replayed_leaves_its_message_in_plain_text() {
        let broken = TurnStepRecord {
            turn_id: TurnId::from("t1"),
            position: 0,
            kind: TurnStepKind::Input,
            parts_json: "not json".to_owned(),
            connection_id: None,
            model: None,
        };
        for (case, ended, steps) in [
            ("a failed turn", "failed", None),
            ("a running turn", "completed", None),
            ("steps that no longer decode", "completed", Some(broken)),
        ] {
            let message = said(1, "答えてほしかった");
            let (mut record, recorded) = answered("t1", &message, "答えてほしかった", "ごめん");
            record.state = ended.to_owned();
            if case == "a running turn" {
                record.ended_at = None;
            }
            let steps = match steps {
                Some(broken) => vec![broken.clone()],
                None => recorded,
            };

            let history = project(
                &CompanionId::from("ene"),
                std::slice::from_ref(&message),
                &[(record, steps)],
                None,
                false,
                &model(false),
            );

            assert_eq!(texts(&history), ["[ユーザー]: 答えてほしかった"], "{case}");
        }
    }
}
