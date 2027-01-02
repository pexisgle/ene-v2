//! How a speech model wants a reply written.
//!
//! Some speech models read tags such as `<happy>` or `[laughs]` in the text
//! they speak. The model, not ene, knows which, so each one says what the
//! language model should be told and which tags to hide from what the listener
//! reads. The defaults suit a model that reads plain text only.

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
    /// The guide a voice's two texts describe: `guide` replaces the instructions,
    /// and `markup` lists what to hide, as `angle`, `square` and `emoji`
    /// separated by commas.
    pub fn new(guide: &str, markup: &str) -> Self {
        Self {
            instructions: guide.trim().to_owned(),
            markup: markup.split(',').filter_map(Markup::parse).collect(),
        }
    }
}

/// Hides markup from streamed text. A tag still being written is held back
/// until it closes, so the listener never sees half of one.
#[derive(Clone, Debug)]
pub(crate) struct MarkupFilter {
    markup: Vec<Markup>,
    pending: String,
}

/// The longest run after `<` or `[` still taken for a tag.
const MAX_TAG: usize = 64;

/// Whether `text` starts a tag that is still being written.
pub(crate) fn is_open_tag(text: &str) -> bool {
    let closer = text.chars().next().and_then(Markup::closer);
    closer.is_some_and(|(_, close)| text.len() <= MAX_TAG && !text.contains(close))
}

impl MarkupFilter {
    pub(crate) fn new(guide: &SpeechGuide) -> Self {
        Self {
            markup: guide.markup.clone(),
            pending: String::new(),
        }
    }

    /// The part of `delta` the listener may read now.
    pub(crate) fn push(&mut self, delta: &str) -> String {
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
    pub(crate) fn finish(&mut self) -> String {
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
        SpeechGuide::new(PLAIN_TEXT, markup)
    }

    /// `text` as the listener reads it, through a filter that sees the whole
    /// reply.
    fn shown(guide: &SpeechGuide, text: &str) -> String {
        let mut filter = MarkupFilter::new(guide);
        let mut shown = filter.push(text);
        shown.push_str(&filter.finish());
        shown
    }

    #[test]
    fn the_default_asks_for_plain_text_and_hides_nothing() {
        let guide = SpeechGuide::default();
        assert_eq!(guide.instructions, PLAIN_TEXT);
        assert_eq!(
            shown(&guide, "<happy>はい[laughs]😊"),
            "<happy>はい[laughs]😊"
        );
    }

    #[test]
    fn a_voice_replaces_the_instructions_and_names_its_markup() {
        let guide = SpeechGuide::new(" [laughs] で笑う ", "square, emoji, other");
        assert_eq!(guide.instructions, "[laughs] で笑う");
        assert_eq!(guide.markup, [Markup::Square, Markup::Emoji]);
        // A voice that asks for nothing adds no instruction at all.
        assert_eq!(SpeechGuide::new("", "").instructions, "");
    }

    #[test]
    fn only_the_named_markup_is_hidden() {
        assert_eq!(
            shown(&guide("angle"), "<happy>はい[laughs]"),
            "はい[laughs]"
        );
        assert_eq!(
            shown(&guide("square,emoji"), "<happy>はい[laughs]😊"),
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
        assert_eq!(shown(&guide("angle"), &long), long);
    }
}
