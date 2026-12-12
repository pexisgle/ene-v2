//! How a speech model wants a reply written.
//!
//! Some speech models read tags such as `<happy>` or `[laughs]` in the text
//! they speak. The model, not ene, knows which, so each one says what the
//! language model should be told and which tags to hide from what the listener
//! reads. The defaults suit a model that reads plain text only.

use serde_json::{Map, Value};

/// What a model that reads plain text only asks the language model for.
pub const PLAIN_TEXT: &str =
    "発言はそのまま音声で読み上げられるため、Markdown・絵文字・記号の装飾は使いません。";

/// A way of writing that a speech model reads and the listener never sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Markup {
    /// `<happy>`
    Angle,
    /// `[laughs]`
    Square,
    /// `😊`
    Emoji,
}

impl Markup {
    fn parse(name: &str) -> Option<Self> {
        match name.trim() {
            "angle" => Some(Self::Angle),
            "square" => Some(Self::Square),
            "emoji" => Some(Self::Emoji),
            _ => None,
        }
    }

    fn closer(open: char) -> Option<(Self, char)> {
        match open {
            '<' => Some((Self::Angle, '>')),
            '[' => Some((Self::Square, ']')),
            _ => None,
        }
    }
}

/// The instructions a spoken reply adds to the prompt, and the markup hidden
/// from the text the listener reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeechGuide {
    pub instructions: String,
    pub markup: Vec<Markup>,
}

impl Default for SpeechGuide {
    fn default() -> Self {
        Self {
            instructions: PLAIN_TEXT.into(),
            markup: Vec::new(),
        }
    }
}

impl SpeechGuide {
    /// The guide a voice's settings describe: `speech_guide` replaces the
    /// instructions (an empty one adds none), and `speech_markup` lists the
    /// markup to hide, as `angle`, `square` and `emoji` separated by commas.
    pub fn from_params(params: &Map<String, Value>) -> Self {
        let mut guide = Self::default();
        if let Some(text) = params.get("speech_guide").and_then(Value::as_str) {
            text.trim().clone_into(&mut guide.instructions);
        }
        if let Some(names) = params.get("speech_markup").and_then(Value::as_str) {
            guide.markup = names.split(',').filter_map(Markup::parse).collect();
        }
        guide
    }

    /// `text` without the markup this guide hides.
    pub fn strip(&self, text: &str) -> String {
        let mut filter = MarkupFilter::new(self);
        let mut shown = filter.push(text);
        shown.push_str(&filter.finish());
        shown
    }
}

/// Hides markup from streamed text. A tag still being written is held back
/// until it closes, so the listener never sees half of one.
#[derive(Clone, Debug)]
pub struct MarkupFilter {
    markup: Vec<Markup>,
    pending: String,
}

/// The longest run after `<` or `[` still taken for a tag.
const MAX_TAG: usize = 64;

impl MarkupFilter {
    pub fn new(guide: &SpeechGuide) -> Self {
        Self {
            markup: guide.markup.clone(),
            pending: String::new(),
        }
    }

    /// The part of `delta` the listener may read now.
    pub fn push(&mut self, delta: &str) -> String {
        if self.markup.is_empty() {
            return delta.to_owned();
        }
        let mut shown = String::new();
        for ch in delta.chars() {
            if let Some(open) = self.pending.chars().next() {
                self.pending.push(ch);
                let close = Markup::closer(open).map(|(_, close)| close);
                if Some(ch) == close {
                    // A whole tag: the listener never sees it.
                    self.pending.clear();
                } else if self.pending.len() > MAX_TAG {
                    // Too long for a tag; it was ordinary text after all.
                    shown.push_str(&std::mem::take(&mut self.pending));
                }
                continue;
            }
            match Markup::closer(ch) {
                Some((kind, _)) if self.markup.contains(&kind) => self.pending.push(ch),
                _ if self.markup.contains(&Markup::Emoji) && is_emoji(ch) => {}
                _ => shown.push(ch),
            }
        }
        shown
    }

    /// What is still held back at the end of the reply: a tag that never
    /// closed is shown as it was written.
    pub fn finish(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }
}

/// Pictographs, their joiners and variation selectors.
fn is_emoji(ch: char) -> bool {
    matches!(ch as u32, 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0xFE0F | 0x200D)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guide(markup: &str) -> SpeechGuide {
        let params = serde_json::json!({"speech_markup": markup});
        SpeechGuide::from_params(params.as_object().unwrap())
    }

    #[test]
    fn the_default_asks_for_plain_text_and_hides_nothing() {
        let guide = SpeechGuide::from_params(&Map::new());
        assert_eq!(guide.instructions, PLAIN_TEXT);
        assert_eq!(
            guide.strip("<happy>はい[laughs]😊"),
            "<happy>はい[laughs]😊"
        );
    }

    #[test]
    fn a_voice_replaces_the_instructions_and_names_its_markup() {
        let params = serde_json::json!({"speech_guide": " [laughs] で笑う ", "speech_markup": "square, emoji, other"});
        let guide = SpeechGuide::from_params(params.as_object().unwrap());
        assert_eq!(guide.instructions, "[laughs] で笑う");
        assert_eq!(guide.markup, [Markup::Square, Markup::Emoji]);
    }

    #[test]
    fn only_the_named_markup_is_hidden() {
        assert_eq!(guide("angle").strip("<happy>はい[laughs]"), "はい[laughs]");
        assert_eq!(
            guide("square,emoji").strip("<happy>はい[laughs]😊"),
            "<happy>はい"
        );
    }

    #[test]
    fn a_tag_split_across_deltas_waits_until_it_closes() {
        let mut filter = MarkupFilter::new(&guide("angle"));
        assert_eq!(filter.push("こんにちは<ha"), "こんにちは");
        assert_eq!(filter.push("ppy>元気"), "元気");
        assert_eq!(filter.finish(), "");
    }

    #[test]
    fn an_unclosed_or_long_bracket_is_ordinary_text() {
        let mut filter = MarkupFilter::new(&guide("angle"));
        assert_eq!(filter.push("1 <"), "1 ");
        assert_eq!(filter.finish(), "<");
        let long = format!("<{}", "a".repeat(MAX_TAG + 1));
        assert_eq!(guide("angle").strip(&long), long);
    }
}
