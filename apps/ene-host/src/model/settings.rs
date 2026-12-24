//! What an assignment may say about its model, and what it then reads.

use super::{
    adapters::Adapter,
    catalog::Facts,
    context::{self, Window},
};
use crate::settings::{self, Values};
use ene_rpc::{ModelKind, SettingField, SettingValues, model_selection::Role};
use rig_core::completion::Reasoning;

/// What the settings page calls each depth of reasoning Rig names.
const DEPTHS: [(&str, &str); 7] = [
    ("off", "オフ"),
    ("minimal", "最小"),
    ("low", "低"),
    ("medium", "中"),
    ("high", "高"),
    ("xhigh", "特高"),
    ("max", "最大"),
];

/// Whether a model is given the pictures a request carries.
const PICTURES: [(&str, &str, &str); 3] = [
    ("", "自動", "モデルが読める場合に渡す"),
    ("on", "渡す", "画面のスクリーンショットを渡す"),
    ("off", "渡さない", "文字だけで渡す"),
];

/// The widest vector an embedding may be asked for, well above any model's.
const MAX_DIMENSIONS: f64 = 65_536.0;

/// What an assignment may say about `model` in `role`, declared from what the
/// host already knows: nothing here asks the connection's server.
pub(crate) fn fields(
    role: Role,
    adapter: Adapter,
    model: &str,
    facts: &Facts,
    window: Window,
) -> Vec<SettingField> {
    let mut fields = Vec::new();
    let depths = facts.reasoning.choices();
    let depths = DEPTHS
        .iter()
        .filter(|(word, _)| depths.iter().any(|depth| depth.name == *word));
    let depths: Vec<_> = std::iter::once(("", "既定", "モデルの既定のまま"))
        .chain(depths.map(|(word, label)| (*word, *label, "")))
        .collect();
    if role.reasons() && depths.len() > 1 {
        fields.push(settings::choice(
            "reasoning_effort",
            "推論の深さ",
            "",
            &depths,
        ));
    }
    match role.kind() {
        Some(ModelKind::Language) => {
            let (least, most) = context::WINDOW_RANGE.into_inner();
            let (tokens, source) = (window.tokens.to_string(), window.source.name());
            fields.push(SettingField {
                description: format!("既定は {tokens} トークン（{source}）"),
                ..settings::number(
                    "context_window",
                    "文脈ウィンドウ",
                    &tokens,
                    least.into()..=most.into(),
                )
            });
            fields.push(settings::choice(
                "image_input",
                "画像（画面のスクリーンショットなど）",
                "",
                &PICTURES,
            ));
        }
        Some(ModelKind::Embedding) => {
            fields.push(settings::number(
                "dimensions",
                "次元数",
                "",
                1.0..=MAX_DIMENSIONS,
            ));
        }
        Some(ModelKind::Transcription) => {
            fields.push(settings::text("language", "言語（例: ja）", ""));
            if adapter.hears_keywords(model) {
                fields.push(settings::text("keywords", "聞き取る語（カンマ区切り）", ""));
            }
        }
        Some(ModelKind::Synthesis) if adapter.is_compatible() => {
            fields.push(settings::object("extra_body", "追加の本文（JSON）"));
        }
        Some(ModelKind::Synthesis) | None => {}
    }
    fields
}

/// What an assignment says about the model it names, read from its settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Settings {
    /// How deep the model reasons; `None` leaves its own default standing.
    pub(crate) depth: Option<Reasoning>,
    /// The window a person typed; `None` lets the host resolve it.
    pub(crate) window: Option<u32>,
    /// Whether a screen frame goes with a request; `None` lets the model decide.
    pub(crate) pictures: Option<bool>,
    /// The width an embedding answers with; `None` lets the provider decide.
    pub(crate) dimensions: Option<usize>,
    /// The language a recording is expected in.
    pub(crate) language: Option<String>,
    /// Words a transcription engine is told to hear for.
    pub(crate) keywords: Vec<String>,
    /// Fields a request carries as they are.
    pub(crate) extra_body: serde_json::Map<String, serde_json::Value>,
}

impl Settings {
    /// What `saved` says of the model `facts` describe, read as `fields` declare
    /// it.
    pub(crate) fn of(fields: &[SettingField], facts: &Facts, saved: &SettingValues) -> Self {
        let values = Values::of(fields, saved);
        let depth = values.choice("reasoning_effort").unwrap_or_default();
        Self {
            depth: facts
                .reasoning
                .named(depth)
                .ok()
                .and_then(|depth| depth.reasoning),
            window: values.number("context_window").map(|tokens| tokens as u32),
            pictures: match values.choice("image_input") {
                Some("on") => Some(true),
                Some("off") => Some(false),
                _ => None,
            },
            dimensions: values.number("dimensions").map(|width| width as usize),
            language: match values.text("language") {
                "" => None,
                language => Some(language.to_owned()),
            },
            keywords: values
                .text("keywords")
                .split(',')
                .map(str::trim)
                .filter(|word| !word.is_empty())
                .map(str::to_owned)
                .collect(),
            extra_body: values.object("extra_body"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::adapters::{COMPATIBLE, LOCAL, OPENAI, RAW, VOICEVOX};
    use crate::testing::answers;
    use rig_core::{catalog::ReasoningSupport, completion::Effort};

    fn window() -> Window {
        Window::of(None, None, None)
    }

    /// The keys one role's model declares on an adapter.
    fn keys(role: Role, adapter: Adapter, model: &str) -> Vec<String> {
        fields(role, adapter, model, &Facts::default(), window())
            .into_iter()
            .map(|field| field.key)
            .collect()
    }

    /// A language model's window is shown as the host learned it, and an answer
    /// is read back within what a window may be.
    #[test]
    fn a_language_role_names_its_window_where_the_host_learned_it() {
        let facts = Facts::default();
        let reported = Window::of(None, Some(128_000), None);
        let fields = fields(Role::Dialogue, COMPATIBLE, "harbor/model", &facts, reported);
        let window = fields
            .iter()
            .find(|field| field.key == "context_window")
            .expect("a window");
        assert_eq!(window.default_value, "128000");
        assert!(window.description.contains("接続先の申告"), "{window:?}");
        let read = |said| Settings::of(&fields, &facts, &answers(said));
        let answered = read(&[("context_window", "32768"), ("image_input", "off")]);
        assert_eq!(answered.window, Some(32_768));
        assert_eq!(answered.pictures, Some(false));
        // A number outside what a window may be is kept at the edge of it, and
        // what is no number at all is no answer.
        assert_eq!(read(&[("context_window", "16")]).window, Some(1_024));
        assert_eq!(read(&[("context_window", "lots")]).window, None);
        assert_eq!(read(&[]).window, None, "the shown default is no answer");
    }

    /// Each role is asked only for what its model and the server behind it read.
    #[test]
    fn a_role_declares_what_its_model_reads() {
        assert_eq!(
            keys(Role::Dialogue, COMPATIBLE, "chat"),
            ["reasoning_effort", "context_window", "image_input"]
        );
        assert_eq!(keys(Role::Embedding, COMPATIBLE, "embed"), ["dimensions"]);
        // Only a server on OpenAI's protocol is sent a body of the person's own.
        assert_eq!(keys(Role::Synthesis, COMPATIBLE, "tts"), ["extra_body"]);
        assert_eq!(keys(Role::Synthesis, VOICEVOX, "tts"), [""; 0]);
        // Only the host's own speech engine is told what words to listen for.
        for (adapter, model) in [
            (COMPATIBLE, "whisper"),
            (RAW, "asr"),
            (LOCAL, "whisper-base"),
        ] {
            assert_eq!(keys(Role::Transcription, adapter, model), ["language"]);
        }
        let heard = "parakeet-tdt-ctc-0.6b-ja-dialogue";
        assert_eq!(
            keys(Role::Transcription, LOCAL, heard),
            ["language", "keywords"]
        );
    }

    /// A model is offered the depths it reasons at and no others, and none at all
    /// when it does not reason.
    #[test]
    fn a_model_is_offered_the_depths_it_reasons_at() {
        let facts = Facts {
            reasoning: ReasoningSupport::Listed {
                levels: vec![Effort::Low],
                budget: None,
                can_disable: true,
                default: None,
            },
            ..Default::default()
        };
        let declared = fields(Role::Dialogue, OPENAI, "gpt", &facts, window());
        let offered = declared[0].choices.iter().map(|choice| &*choice.value);
        assert_eq!(offered.collect::<Vec<_>>(), ["", "off", "low"]);
        let read = |word| {
            let saved = answers(&[("reasoning_effort", word)]);
            Settings::of(&declared, &facts, &saved).depth
        };
        assert_eq!(read("low"), Some(Reasoning::Effort(Effort::Low)));
        for word in ["", "max", "loud"] {
            assert_eq!(read(word), None, "{word}");
        }
        let thoughtless = Facts {
            reasoning: ReasoningSupport::None,
            ..Default::default()
        };
        let declared = fields(Role::Dialogue, OPENAI, "gpt", &thoughtless, window());
        assert!(declared.iter().all(|field| field.key != "reasoning_effort"));
    }

    /// A recording is expected in the language a person names, and in the words
    /// they listed.
    #[test]
    fn a_recording_is_read_in_a_language_and_a_list_of_words() {
        let heard = "parakeet-tdt-ctc-0.6b-ja-dialogue";
        let facts = Facts::default();
        let fields = fields(Role::Transcription, LOCAL, heard, &facts, window());
        let said = answers(&[("language", " ja "), ("keywords", "ene, 坂本さん ,, ")]);
        let read = Settings::of(&fields, &facts, &said);
        assert_eq!(read.language.as_deref(), Some("ja"));
        assert_eq!(read.keywords, ["ene", "坂本さん"]);
    }
}
