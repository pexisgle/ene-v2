//! The pure four-layer prompt projector.
//!
//! ```text
//! 1. System  : base rules + Profile + plugin static_prefix + optional summary (cached)
//! 2. history : the projected history                                          (cached)
//! 3. User    : [runtime context: timestamp + Body + plugin dynamic_tail]
//!              + the latest input
//! ```
//!
//! Layers 1 and 2 are the stable prefix and never mention anything that changes
//! with the device or the wall clock. Layer 3 rides as the leading text part of
//! the final `Message::User`, so a provider without mid-conversation system
//! roles never hoists dynamic text into the top-level system prompt and busts
//! the prefix KV cache. It is never written back into `turn_steps`
//! ([models](docs/design/models.md) 7-2, [plugins](docs/design/plugins.md) 3-4).

use ene_domain::{
    id::PluginId,
    types::{BodyCatalog, Profile},
};
use ene_plugin_abi::model::{AssistantContent, Message, UserContent};

/// How the person is labelled in the history and in the instructions: their
/// device's name says where they are, not who they are.
pub const USER_NAME: &str = "ユーザー";

/// Everything one turn's prompt is built from: the companion's world, what the
/// hooks added, and the input being answered.
#[derive(Clone, Copy, Debug)]
pub struct DialoguePrompt<'a> {
    pub profile: &'a Profile,
    /// The expressions the device declared; empty means it shows nothing.
    pub body: &'a BodyCatalog,
    /// The current instant, in the person's own timezone, so the model knows
    /// when "now" is.
    pub now: &'a str,
    /// The sliding summary the older history was folded into.
    pub summary: Option<&'a str>,
    /// The projected history: the timeline with the recorded turns replayed in
    /// place, oldest first.
    pub history: &'a [Message],
    /// `before_turn` contributions, in any order.
    pub static_prefixes: &'a [(PluginId, String)],
    /// `before_turn` contributions, in any order.
    pub dynamic_tails: &'a [(PluginId, String)],
    /// The input this turn answers.
    pub latest: &'a str,
}

/// Projects one turn into the four layers the model sees:
/// - index `0`: one stable `Message::System` (rules, profile, static prefixes, optional summary)
/// - `1..len-1`: projected history
/// - `len-1`: one `Message::User` with the runtime context part first and `latest` second
pub fn build_dialogue_messages(prompt: &DialoguePrompt<'_>) -> Vec<Message> {
    let mut messages = vec![system(format!(
        "{}\n\n{}",
        base_instructions(USER_NAME),
        profile_block(prompt.profile)
    ))];
    push_static_prefixes(&mut messages, prompt.static_prefixes);

    if let Some(summary) = prompt.summary.filter(|text| !text.trim().is_empty())
        && let Some(first) = messages.first_mut()
    {
        append_text(
            first,
            &format!("これまでの会話の要約（古い出来事は薄れている）:\n{summary}"),
        );
    }
    messages.extend(prompt.history.iter().cloned());

    let mut dynamic = vec![format!("現在の日時: {}", prompt.now)];
    if let Some(body) = body_instructions(prompt.body) {
        dynamic.push(body);
    }
    let mut sorted_tails: Vec<&(PluginId, String)> = prompt.dynamic_tails.iter().collect();
    sorted_tails.sort_by(|left, right| left.0.cmp(&right.0));
    for (_, tail) in sorted_tails {
        if !tail.trim().is_empty() {
            dynamic.push(tail.trim().to_owned());
        }
    }
    let runtime_context = format!("[実行時コンテキスト]\n{}", dynamic.join("\n\n"));
    messages.push(Message::User {
        content: vec![
            UserContent::text(runtime_context),
            UserContent::text(prompt.latest),
        ],
    });
    messages
}

/// One system message.
fn system(text: impl Into<String>) -> Message {
    Message::System {
        content: text.into(),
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

    /// One user message of plain text.
    fn user_text(text: impl Into<String>) -> Message {
        Message::User {
            content: vec![UserContent::text(text)],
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

    /// One full turn: every layer present, and both plugin slots filled.
    fn layered_messages() -> Vec<Message> {
        let (profile, body, history) = (profile(), catalog(), history());
        let company = ene_domain::id::PluginId::from("ene.memory");
        let prompt = DialoguePrompt {
            profile: &profile,
            body: &body,
            now: "2026-01-01T09:00:00+09:00[Asia/Tokyo]",
            summary: Some("enjoying a quiet morning"),
            history: &history,
            static_prefixes: &[(company.clone(), "育った距離感: 近い".to_owned())],
            dynamic_tails: &[(company, "いまは機嫌がいい".to_owned())],
            latest: "今日なにする？",
        };
        build_dialogue_messages(&prompt)
    }

    #[test]
    fn the_four_layers_arrive_in_order() {
        let messages = layered_messages();
        let roles: Vec<&str> = messages.iter().map(role_of).collect();
        assert_eq!(
            roles,
            vec!["system", "user", "assistant", "user", "user"],
            "only index 0 may be system so Anthropic/Gemini keep the prefix cached"
        );
        assert_eq!(text_of(&messages[1]), "[ユーザー]: おはよう");
        assert_eq!(
            text_of(&messages[2]),
            "おはよう！",
            "its own words are assistant"
        );
        assert_eq!(text_of(&messages[3]), "[しずく]: おはようございます");
        let Message::User { content } = &messages[4] else {
            panic!("the final message must be user");
        };
        assert_eq!(content.len(), 2);
        assert!(
            content[0]
                .as_text()
                .is_some_and(|t| t.starts_with("[実行時コンテキスト]")),
            "the dynamic context leads the final user message"
        );
        assert_eq!(
            content[1].as_text(),
            Some("今日なにする？"),
            "the latest input is the last part"
        );
    }

    #[test]
    fn the_first_layer_carries_the_profile_summary_and_the_plugin_prefix() {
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
            "enjoying a quiet morning",
        ] {
            assert!(first.contains(expected), "{expected}\n{first}");
        }
        for forbidden in [
            "2026-01-01T09:00:00",
            "いまは機嫌がいい",
            "音声で読み上げられます",
        ] {
            assert!(
                !first.contains(forbidden),
                "{forbidden} leaked into system:\n{first}"
            );
        }
    }

    #[test]
    fn the_dynamic_tail_carries_the_device_and_the_turn() {
        let messages = layered_messages();
        let Message::User { content } = &messages[4] else {
            panic!("the final message must be user");
        };
        let dynamic = content[0].as_text().expect("runtime context text");
        for expected in [
            "2026-01-01T09:00:00+09:00[Asia/Tokyo]",
            "[[expr:<name>]]",
            "happy",
            "wave",
            "いまは機嫌がいい",
        ] {
            assert!(dynamic.contains(expected), "{expected}\n{dynamic}");
        }
        assert!(
            !dynamic.contains("音声で読み上げられます"),
            "the prompt asks nothing about a reading voice:\n{dynamic}"
        );
    }

    #[test]
    fn an_empty_body_catalog_adds_no_tag_instructions() {
        let (profile, empty) = (profile(), BodyCatalog::default());
        let prompt = DialoguePrompt {
            profile: &profile,
            body: &empty,
            now: "2026-01-01T09:00:00Z",
            summary: None,
            history: &[],
            static_prefixes: &[],
            dynamic_tails: &[],
            latest: "やあ",
        };
        let messages = build_dialogue_messages(&prompt);
        let dynamic = text_of(&messages[1]);
        assert!(!dynamic.contains("[[expr:<name>]]"), "{dynamic}");
        assert_eq!(messages.len(), 2);
    }

    #[test]
    fn a_device_change_keeps_the_cached_layers_byte_identical() {
        let (profile, history) = (profile(), history());
        let small = BodyCatalog {
            expressions: vec!["happy".to_owned()],
            ..BodyCatalog::default()
        };
        let large = catalog();
        let prompt = DialoguePrompt {
            profile: &profile,
            body: &small,
            now: "2026-01-01T09:00:00Z",
            summary: Some("a morning chat"),
            history: &history,
            static_prefixes: &[],
            dynamic_tails: &[],
            latest: "やあ",
        };
        let first = build_dialogue_messages(&prompt);
        let moved = DialoguePrompt {
            body: &large,
            now: "2026-01-01T18:30:00Z",
            ..prompt
        };
        let second = build_dialogue_messages(&moved);

        let split = first.len() - 1;
        assert_eq!(first[..split], second[..split], "layers 1 and 2 are cached");
        assert_ne!(
            first[split], second[split],
            "only the final user message changes"
        );
    }

    #[test]
    fn an_empty_summary_leaves_no_block() {
        let (profile, body) = (profile(), catalog());
        let prompt = DialoguePrompt {
            profile: &profile,
            body: &body,
            now: "2026-01-01T09:00:00Z",
            summary: Some("   "),
            history: &[],
            static_prefixes: &[],
            dynamic_tails: &[],
            latest: "やあ",
        };
        let messages = build_dialogue_messages(&prompt);
        assert_eq!(messages.len(), 2);
        assert!(
            !messages
                .iter()
                .any(|message| text_of(message).contains("要約"))
        );
    }
}
