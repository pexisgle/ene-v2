//! The pure four-layer prompt projector.
//!
//! ```text
//! 1. System  : base rules + Profile + plugin static_prefix   (cached)
//! 2. history : optional summary + the projected history      (cached)
//! 3. System  : timestamp + Body catalog + SpeechGuide + plugin dynamic_tail
//! 4. User    : the latest input
//! ```
//!
//! Layers 1 and 2 never mention anything that changes with the device, so a
//! presence that moves, or a reading voice that is switched off, leaves the
//! cached prefix byte-identical: only layer 3 changes.
//!
//! Layer 2 is built in [`history`](crate::history) from one order, the message
//! sequence: the recorded turns are replayed as `rig-core`'s own messages
//! where they belong in it — the user input, the model's `AssistantMessage`
//! with its reasoning, its signatures and its `origin`, and the tool results —
//! and the rest of the timeline is projected as text. This module only places
//! that history between the summary and the live tail.
//!
//! Layer 3 is this turn's `dynamic_tail` and is never written back into
//! `turn_steps`, so a past turn stays exactly what it was and a corrected old
//! memory never lingers inside it ([models](docs/design/models.md) 7-2,
//! [plugins](docs/design/plugins.md) 3-4).

use ene_domain::{
    id::PluginId,
    speech::SpeechGuide,
    types::{BodyCatalog, Profile},
};
use ene_plugin_abi::model::{AssistantContent, Message, UserContent};

/// How the person is labelled in the history and in the instructions: their
/// device's name says where they are, not who they are.
pub const USER_NAME: &str = "ユーザー";

/// What the presence the companion is on can do.
#[derive(Clone, Copy, Debug)]
pub struct PresenceView<'a> {
    /// The expressions the device declared; empty means it shows nothing.
    pub body: &'a BodyCatalog,
    /// What the reading voice expects to read.
    pub speech: &'a SpeechGuide,
    /// Whether the reply is spoken aloud.
    pub audio_output: bool,
}

/// Everything the prompt reads about one companion's world.
#[derive(Clone, Copy, Debug)]
pub struct DialoguePrompt<'a> {
    pub profile: &'a Profile,
    pub presence: PresenceView<'a>,
    /// How the person is labelled in the history.
    pub user_name: &'a str,
    /// The current instant, in the person's own timezone, so the model knows
    /// when "now" is.
    pub now: &'a str,
    /// The sliding summary the older history was folded into.
    pub summary: Option<&'a str>,
    /// The projected history: the timeline with the recorded turns replayed in
    /// place, oldest first.
    pub history: &'a [Message],
}

/// What the plugin hooks add to one turn.
#[derive(Clone, Copy, Debug, Default)]
pub struct PromptContext<'a> {
    /// `before_turn` contributions, already sorted by plugin id.
    pub static_prefixes: &'a [(PluginId, String)],
    /// `before_turn` contributions, already sorted by plugin id.
    pub dynamic_tails: &'a [(PluginId, String)],
}

/// Projects one turn into the four layers the model sees.
pub fn build_dialogue_messages(
    prompt: &DialoguePrompt<'_>,
    context: &PromptContext<'_>,
    latest: &str,
) -> Vec<Message> {
    let mut messages = vec![system(format!(
        "{}\n\n{}",
        base_instructions(prompt.user_name),
        profile_block(prompt.profile)
    ))];
    push_static_prefixes(&mut messages, context.static_prefixes);

    if let Some(summary) = prompt.summary.filter(|text| !text.trim().is_empty()) {
        messages.push(system(format!(
            "これまでの会話の要約（古い出来事は薄れている）:\n{summary}"
        )));
    }
    messages.extend(prompt.history.iter().cloned());

    let mut dynamic = vec![format!("現在の日時: {}", prompt.now)];
    if let Some(body) = body_instructions(prompt.presence.body) {
        dynamic.push(body);
    }
    if prompt.presence.audio_output && !prompt.presence.speech.instructions.trim().is_empty() {
        dynamic.push(format!(
            "この返答は音声で読み上げられます。{}",
            prompt.presence.speech.instructions.trim()
        ));
    }
    for (_, tail) in context.dynamic_tails {
        if !tail.trim().is_empty() {
            dynamic.push(tail.trim().to_owned());
        }
    }
    messages.push(system(dynamic.join("\n\n")));
    messages.push(user_text(latest));
    messages
}

/// One system message.
fn system(text: impl Into<String>) -> Message {
    Message::System {
        content: text.into(),
    }
}

/// One user message of plain text.
fn user_text(text: impl Into<String>) -> Message {
    Message::User {
        content: vec![UserContent::text(text)],
    }
}

/// The rules every companion is given, before its own profile.
fn base_instructions(user_name: &str) -> String {
    format!(
        "あなたは決まった1人のキャラクターとして、いま目の前の「{user_name}」と会話しています。\n\
         ・自分の人格と話し方を保ち、都合のいい秘書のように振る舞いません。\n\
         ・返答は自然な話し言葉で、ふだんの会話と同じ長さにします。\n\
         ・見ていないこと、確かめていないことを断定しません。\n\
         ・できないことは、できないと自分の言葉で伝えます。\n\
         ・言葉にせず頷くだけのときは、本文を書かずに [[silent]] とだけ返します。"
    )
}

/// The seven `Profile` fields, each labelled so the model knows what it reads.
fn profile_block(profile: &Profile) -> String {
    let mut lines = vec![format!("名前: {}", profile.name)];
    push_field(&mut lines, "人格", &profile.persona);
    push_field(&mut lines, "話し方", &profile.speech);
    for (label, values) in [
        ("性格の側面", &profile.facets),
        ("会話例", &profile.examples),
        ("背景", &profile.background),
        ("表現の語彙", &profile.expressions),
    ] {
        if values.iter().any(|value| !value.trim().is_empty()) {
            lines.push(format!("{label}:"));
            lines.extend(
                values
                    .iter()
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| format!("- {}", value.trim())),
            );
        }
    }
    lines.join("\n")
}

fn push_field(lines: &mut Vec<String>, label: &str, value: &str) {
    if !value.trim().is_empty() {
        lines.push(format!("{label}: {}", value.trim()));
    }
}

fn push_static_prefixes(messages: &mut Vec<Message>, prefixes: &[(PluginId, String)]) {
    let mut sorted: Vec<&(PluginId, String)> = prefixes.iter().collect();
    sorted.sort_by(|left, right| left.0.cmp(&right.0));
    for (_, prefix) in sorted {
        if prefix.trim().is_empty() {
            continue;
        }
        match messages.first_mut() {
            Some(first) => append_text(first, prefix.trim()),
            None => messages.push(system(prefix.trim())),
        }
    }
}

/// Appends one more paragraph to a message, keeping one block per paragraph.
fn append_text(message: &mut Message, text: &str) {
    match message {
        Message::System { content } => {
            content.push_str("\n\n");
            content.push_str(text);
        }
        Message::User { content } => content.push(UserContent::text(text)),
        Message::Assistant(assistant) => assistant
            .content
            .push(AssistantContent::text(text.to_owned())),
    }
}

/// The tag instructions, only for a device that declared a body.
fn body_instructions(body: &BodyCatalog) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    let mut text = String::from(
        "この端末は身体表現を表示できます。本文に次のタグを混ぜると、その場で表情や仕草が出ます。\n\
         [[expr:<name>]] [[motion:<name>]] [[look:<name>]] [[effect:<name>]]\n\
         タグは文章の区切りに置き、読み上げられる本文には含めません。",
    );
    for (label, names) in [
        ("表情", body.expressions.clone()),
        (
            "モーション",
            body.motions
                .iter()
                .map(|motion| motion.name.clone())
                .collect(),
        ),
        ("視線", body.looks.clone()),
        ("演出", body.effects.clone()),
    ] {
        if names.is_empty() {
            continue;
        }
        text.push_str(&format!("\n利用できる{label}: {}", names.join(", ")));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::types::MotionInfo;
    use ene_plugin_abi::model::{AssistantMessage, Message};

    /// The text one message shows the model.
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

    /// The role of one message as the model sees it.
    fn role_of(message: &Message) -> &'static str {
        match message {
            Message::System { .. } => "system",
            Message::User { .. } => "user",
            Message::Assistant(_) => "assistant",
        }
    }

    fn profile() -> Profile {
        Profile {
            name: "エネ".to_owned(),
            persona: "好奇心旺盛".to_owned(),
            speech: "やわらかい口調".to_owned(),
            facets: vec!["せっかち".to_owned()],
            examples: vec!["ユーザー：やあ / エネ：やあ！".to_owned()],
            background: vec!["ネットの海で生まれた".to_owned()],
            expressions: vec!["わくわく".to_owned()],
        }
    }

    fn catalog() -> BodyCatalog {
        BodyCatalog {
            expressions: vec!["happy".to_owned()],
            motions: vec![MotionInfo {
                name: "wave".to_owned(),
                loop_motion: false,
                resting: false,
            }],
            looks: vec!["user".to_owned()],
            effects: vec!["sparkle".to_owned()],
        }
    }

    /// One morning the projector is given, as [`history`](crate::history)
    /// would have built it.
    fn history() -> Vec<Message> {
        vec![
            user_text("[ユーザー]: おはよう"),
            Message::Assistant(AssistantMessage::new(vec![AssistantContent::text(
                "おはよう！",
            )])),
            user_text("[しずく]: おはようございます"),
        ]
    }

    fn presence<'a>(
        body: &'a BodyCatalog,
        speech: &'a SpeechGuide,
        audio_output: bool,
    ) -> PresenceView<'a> {
        PresenceView {
            body,
            speech,
            audio_output,
        }
    }

    /// One full turn: every layer present, and both plugin slots filled.
    fn layered_messages() -> Vec<Message> {
        let (profile, body, speech, history) =
            (profile(), catalog(), SpeechGuide::default(), history());
        let prompt = DialoguePrompt {
            profile: &profile,
            presence: presence(&body, &speech, true),
            user_name: "ユーザー",
            now: "2026-01-01T09:00:00+09:00[Asia/Tokyo]",
            summary: Some("enjoying a quiet morning"),
            history: &history,
        };
        let company = ene_domain::id::PluginId::from("ene.memory");
        let prefixes = [(company.clone(), "育った距離感: 近い".to_owned())];
        let tails = [(company, "いまは機嫌がいい".to_owned())];
        let context = PromptContext {
            static_prefixes: &prefixes,
            dynamic_tails: &tails,
        };
        build_dialogue_messages(&prompt, &context, "今日なにする？")
    }

    #[test]
    fn the_four_layers_arrive_in_order() {
        let messages = layered_messages();
        let roles: Vec<&str> = messages.iter().map(role_of).collect();
        assert_eq!(
            roles,
            vec![
                "system",
                "system",
                "user",
                "assistant",
                "user",
                "system",
                "user"
            ]
        );
        assert_eq!(text_of(&messages[2]), "[ユーザー]: おはよう");
        assert_eq!(
            text_of(&messages[3]),
            "おはよう！",
            "its own words are assistant"
        );
        assert_eq!(text_of(&messages[4]), "[しずく]: おはようございます");
        assert_eq!(
            text_of(&messages[6]),
            "今日なにする？",
            "the latest input is last"
        );
    }

    #[test]
    fn the_first_layer_carries_the_profile_and_the_plugin_prefix() {
        let first = text_of(&layered_messages()[0]);
        for expected in [
            "名前: エネ",
            "人格: 好奇心旺盛",
            "話し方: やわらかい口調",
            "性格の側面",
            "会話例",
            "背景",
            "表現の語彙",
            "育った距離感: 近い",
            "[[silent]]",
        ] {
            assert!(first.contains(expected), "{expected}\n{first}");
        }
    }

    #[test]
    fn the_dynamic_tail_carries_the_device_and_the_turn() {
        let messages = layered_messages();
        assert!(text_of(&messages[1]).contains("enjoying a quiet morning"));
        let dynamic = text_of(&messages[5]);
        for expected in [
            "2026-01-01T09:00:00+09:00[Asia/Tokyo]",
            "[[expr:<name>]]",
            "happy",
            "wave",
            "音声で読み上げられます",
            "いまは機嫌がいい",
        ] {
            assert!(dynamic.contains(expected), "{expected}\n{dynamic}");
        }
    }

    #[test]
    fn an_empty_body_catalog_adds_no_tag_instructions() {
        let (profile, empty, speech) = (profile(), BodyCatalog::default(), SpeechGuide::default());
        let prompt = DialoguePrompt {
            profile: &profile,
            presence: presence(&empty, &speech, false),
            user_name: "ユーザー",
            now: "2026-01-01T09:00:00Z",
            summary: None,
            history: &[],
        };
        let messages = build_dialogue_messages(&prompt, &PromptContext::default(), "やあ");
        let dynamic = text_of(&messages[1]);
        assert!(!dynamic.contains("[[expr:<name>]]"), "{dynamic}");
        assert!(!dynamic.contains("音声で読み上げられます"));
        assert_eq!(messages.len(), 3);
    }

    #[test]
    fn switching_the_reading_voice_off_drops_only_the_speech_guide() {
        let (profile, body, history) = (profile(), catalog(), history());
        let wide = SpeechGuide::new("ゆっくり朗読します", "square");
        let prompt_on = DialoguePrompt {
            profile: &profile,
            presence: presence(&body, &wide, true),
            user_name: "ユーザー",
            now: "2026-01-01T09:00:00Z",
            summary: None,
            history: &history,
        };
        let prompt_off = DialoguePrompt {
            presence: presence(&body, &wide, false),
            ..prompt_on
        };
        let on = build_dialogue_messages(&prompt_on, &PromptContext::default(), "やあ");
        let off = build_dialogue_messages(&prompt_off, &PromptContext::default(), "やあ");
        // The dynamic tail is the last layer before the latest input.
        assert!(text_of(&on[on.len() - 2]).contains("ゆっくり朗読します"));
        assert!(!text_of(&off[off.len() - 2]).contains("ゆっくり朗読します"));
        assert_eq!(on[0], off[0]);
    }

    #[test]
    fn a_device_change_keeps_the_cached_layers_byte_identical() {
        let (profile, speech, history) = (profile(), SpeechGuide::default(), history());
        let small = BodyCatalog {
            expressions: vec!["happy".to_owned()],
            ..BodyCatalog::default()
        };
        let large = catalog();
        let prompt = DialoguePrompt {
            profile: &profile,
            presence: presence(&small, &speech, true),
            user_name: "ユーザー",
            now: "2026-01-01T09:00:00Z",
            summary: Some("a morning chat"),
            history: &history,
        };
        let first = build_dialogue_messages(&prompt, &PromptContext::default(), "やあ");
        let moved = DialoguePrompt {
            presence: presence(&large, &speech, false),
            now: "2026-01-01T18:30:00Z",
            ..prompt
        };
        let second = build_dialogue_messages(&moved, &PromptContext::default(), "やあ");

        assert_eq!(first[0], second[0], "layer 1 is cached");
        assert_eq!(first[1], second[1], "the summary is cached");
        assert_eq!(first[2..5], second[2..5], "the history is cached");
        assert_ne!(first[5], second[5], "only the dynamic tail changes");
        assert_eq!(first[6], second[6]);
    }

    #[test]
    fn an_empty_summary_leaves_no_block() {
        let (profile, body, speech) = (profile(), catalog(), SpeechGuide::default());
        let prompt = DialoguePrompt {
            profile: &profile,
            presence: presence(&body, &speech, false),
            user_name: "ユーザー",
            now: "2026-01-01T09:00:00Z",
            summary: Some("   "),
            history: &[],
        };
        let messages = build_dialogue_messages(&prompt, &PromptContext::default(), "やあ");
        assert_eq!(messages.len(), 3);
        assert!(
            !messages
                .iter()
                .any(|message| text_of(message).contains("要約"))
        );
    }
}
