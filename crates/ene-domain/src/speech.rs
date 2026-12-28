//! How a reply is spoken and heard: the markup a speech model reads, the
//! clauses a voice says one by one, and the rules that judge a transcript.
//!
//! Some speech models read tags such as `<happy>` or `[laughs]` in the text
//! they speak. The model, not ene, knows which, so each one says what the
//! language model should be told and which tags to hide from what the listener
//! reads. The defaults suit a model that reads plain text only.

use lazy_regex::regex;
use std::borrow::Cow;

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

/// The longest run after `<` or `[` still taken for a tag.
const MAX_TAG: usize = 64;

/// Whether `text` starts a tag that is still being written.
fn is_open_tag(text: &str) -> bool {
    let closer = text.chars().next().and_then(Markup::closer);
    closer.is_some_and(|(_, close)| text.len() <= MAX_TAG && !text.contains(close))
}

/// Hides markup from streamed text. A tag still being written is held back
/// until it closes, so the listener never sees half of one.
#[derive(Clone, Debug)]
pub struct MarkupFilter {
    markup: Vec<Markup>,
    pending: String,
}

impl MarkupFilter {
    /// A filter that hides the markup `guide` names.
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

/// The marks a speaker pauses at.
const SENTENCE_ENDS: [char; 7] = ['。', '！', '？', '\n', '.', '!', '?'];
const CLAUSE_ENDS: [char; 7] = ['、', '，', ',', '；', ';', '…', '—'];

/// What still belongs to the clause that a mark before it ended.
const TAIL: [char; 14] = [
    '」', '』', '）', ')', '"', '\'', '。', '！', '？', '.', '!', '?', '…', '—',
];

/// How much there is to say before a comma ends a clause, where a kana or a
/// kanji counts for two letters. The first clause of a reply may be short, so
/// that the voice starts early; the rest are long, so that it keeps its rhythm.
const FIRST_CLAUSE: usize = 16;
const LATER_CLAUSE: usize = 64;

/// The line around code.
const FENCE: &str = "```";

/// A reply as it is written, and what of it is left to say.
///
/// A clause is said once it is whole, so it ends where a speaker would pause: at
/// the end of a sentence, or at a comma once there is enough to say. Markdown,
/// code and addresses are left out, because hearing them helps nobody.
#[derive(Debug, Default)]
pub struct Clauses {
    written: String,
    started: bool,
    in_code: bool,
}

impl Clauses {
    /// Takes the next text of the reply, and answers the clauses it completes.
    pub fn push(&mut self, text: &str) -> Vec<String> {
        self.written.push_str(text);
        let mut clauses = Vec::new();
        while let Some(end) = self.pause() {
            let rest = self.written.split_off(end);
            let clause = std::mem::replace(&mut self.written, rest);
            clauses.extend(self.spoken(&clause));
        }
        clauses
    }

    /// Ends the reply, and answers what was left to say.
    pub fn finish(mut self) -> Option<String> {
        let rest = std::mem::take(&mut self.written);
        self.spoken(&rest)
    }

    /// Where the first clause that is whole ends.
    fn pause(&self) -> Option<usize> {
        let enough = if self.started {
            LATER_CLAUSE
        } else {
            FIRST_CLAUSE
        };
        let mut length = 0;
        self.written.char_indices().find_map(|(at, mark)| {
            length += if mark.is_ascii() { 1 } else { 2 };
            let ends =
                SENTENCE_ENDS.contains(&mark) || (CLAUSE_ENDS.contains(&mark) && length >= enough);
            let before = &self.written[..at];
            let after = &self.written[at + mark.len_utf8()..];
            let after = after.trim_start_matches(TAIL);
            let whole = ends && !is_number(before) && !goes_on(before, mark, after);
            whole.then_some(self.written.len() - after.len())
        })
    }

    /// `clause` as it is said, or `None` when nothing of it is.
    fn spoken(&mut self, clause: &str) -> Option<String> {
        let code = self.in_code || clause.trim_start().starts_with(FENCE);
        self.in_code ^= clause.matches(FENCE).count() % 2 == 1;
        let said = plain(clause);
        if code || !said.contains(char::is_alphanumeric) {
            return None;
        }
        self.started = true;
        Some(said)
    }
}

/// Whether `text` is at most a number, as in front of an item of a list.
fn is_number(text: &str) -> bool {
    text.trim().chars().all(|c| c.is_ascii_digit())
}

/// Whether the words around `mark` belong together, or may once the next one is
/// written: it is inside a tag the voice reads, or an ASCII mark with no space
/// after it, as in `3.14`, `1,000` and `example.com`.
fn goes_on(before: &str, mark: char, after: &str) -> bool {
    if mark == '\n' {
        return false;
    }
    let tag = before.rfind(['<', '[']).map(|open| &before[open..]);
    let next = after.chars().next();
    tag.is_some_and(is_open_tag)
        || (mark.is_ascii() && next.is_none_or(|next| next.is_ascii_graphic()))
}

/// `text` without Markdown and addresses.
fn plain(text: &str) -> String {
    let unlinked = regex!(r"\[([^\]]*)\]\([^)]*\)").replace_all(text, "$1");
    let marks = regex!(r"(?m)^\s*(?:#+|[-*+])\s+|\*\*|__|~~|`|https?://[^\s)\]）。、」]*");
    let unmarked = marks.replace_all(&unlinked, "");
    unmarked.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether a transcript contains anything worth acting on.
///
/// Noise and music tags never carry actionable content, so a segment that is
/// only `"[雑音]"`, `"♪"` or bare punctuation is not actionable, while short
/// backchannels like `"うん"` or `"OK"` are, and real speech keeps its meaning
/// even with a tag attached (`"ありがとう（笑）"`).
pub fn is_actionable_transcript(text: &str) -> bool {
    strip_noise_tags(text).chars().any(char::is_alphanumeric)
}

/// Whether a transcript is only noise or backchannels such as `"うん、なるほど"`,
/// which let a companion that is speaking carry on.
pub fn is_backchannel(text: &str) -> bool {
    let words: String = strip_noise_tags(text)
        .chars()
        .filter(|c| c.is_alphanumeric() && !matches!(c, 'ー' | '〜'))
        .collect();
    regex!(
        r"(?xi) ^ (?:
        うん | うむ | ふむ | ふん | ふうん | へえ | へぇ | ほう | ほお | はい | ええ
        | ああ | あ | お | おお | なるほど | そうか | そっか | そうだね | そうなんだ
        | そうですね | たしかに | 確かに
        | mhm | mm | uhhuh | yeah | yes | ok | okay | right | isee
        )* $"
    )
    .is_match(&words)
}

/// `text` without its noise and music tags, such as `"[雑音]"`, `"（拍手）"` or
/// `"♪音楽♪"`, an unfinished one up to its end.
fn strip_noise_tags(text: &str) -> Cow<'_, str> {
    regex!(r"\([^)]*\)?|（[^）]*）?|\[[^\]]*\]?|【[^】]*】?|<[^>]*>?|♪[^♪]*♪?")
        .replace_all(text, "")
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

    /// Everything a reply says, written a character at a time as well as at once:
    /// both say the same.
    fn said(reply: &str) -> Vec<String> {
        let mut at_once = Clauses::default();
        let mut clauses = at_once.push(reply);
        clauses.extend(at_once.finish());
        let mut streamed = Clauses::default();
        let mut one_by_one: Vec<String> = reply
            .chars()
            .flat_map(|c| streamed.push(c.encode_utf8(&mut [0; 4])))
            .collect();
        one_by_one.extend(streamed.finish());
        assert_eq!(clauses, one_by_one, "{reply}");
        clauses
    }

    #[test]
    fn a_sentence_is_said_as_soon_as_it_is_whole() {
        let mut clauses = Clauses::default();
        assert_eq!(clauses.push("はい、"), [""; 0]);
        assert_eq!(clauses.push("わかりました。それ"), ["はい、わかりました。"]);
        assert_eq!(clauses.push("は良かった！"), ["それは良かった！"]);
        // An ASCII mark may turn out to be inside a word.
        assert_eq!(clauses.push("See you."), [""; 0]);
        assert_eq!(clauses.push(" Bye"), ["See you."]);
        assert_eq!(clauses.finish().as_deref(), Some("Bye"));
    }

    /// The voice starts on a short clause, and later pauses at a comma only when
    /// it has said enough.
    #[test]
    fn a_comma_ends_a_clause_once_there_is_enough_to_say() {
        assert_eq!(
            said("本当にそうですね、私も、そう思います。短い、節、です。"),
            [
                "本当にそうですね、",
                "私も、そう思います。",
                "短い、節、です。"
            ]
        );
        let long = "あ".repeat(32);
        assert_eq!(
            said(&format!("最初の文です。{long}、つづき。")),
            ["最初の文です。", &format!("{long}、"), "つづき。"]
        );
    }

    #[test]
    fn a_mark_inside_a_number_or_an_address_ends_nothing() {
        for whole in [
            "円周率は 3.14 です。",
            "合計は 1,000 円です。",
            "It is 1,234,567.89 in total",
            "example.com を見てください。",
            "1. 牛乳を買う",
        ] {
            assert_eq!(said(whole), [whole]);
        }
    }

    #[test]
    fn marks_in_a_row_stay_with_what_they_end() {
        let mut clauses = Clauses::default();
        assert_eq!(
            clauses.push("「行きます。」え？！そうですね...ちょっと待って。"),
            [
                "「行きます。」",
                "え？！",
                "そうですね...",
                "ちょっと待って。"
            ]
        );
        assert_eq!(
            said("He said \"go.\" Then he left."),
            ["He said \"go.\"", "Then he left."]
        );
    }

    /// A tag the voice reads is handed to it whole.
    #[test]
    fn a_tag_is_never_cut_in_two() {
        assert_eq!(
            said("ありがとうございます<whisper, very softly>またね。"),
            ["ありがとうございます<whisper, very softly>またね。"]
        );
    }

    #[test]
    fn markdown_and_addresses_are_not_read_aloud() {
        for (written, heard) in [
            ("## 見出し\n", &["見出し"][..]),
            (
                "- **項目** と `コード`\n* ~~取消~~\n",
                &["項目 と コード", "取消"],
            ),
            (
                "[文書](https://example.com/a.b) を参照。",
                &["文書 を参照。"],
            ),
            (
                "詳細は https://example.com/a?b=c にあります。",
                &["詳細は にあります。"],
            ),
            ("https://example.com\n---\n「」\n", &[]),
        ] {
            assert_eq!(said(written), heard, "{written}");
        }
    }

    #[test]
    fn code_is_not_read_aloud() {
        assert_eq!(
            said("説明です。\n```rust\nif a < 1.0 {\n    b[0];\n}\n```\n終わりです。"),
            ["説明です。", "終わりです。"]
        );
        assert_eq!(said("```\ncode();\n```"), [""; 0]);
    }

    #[test]
    fn noise_tags_and_bare_punctuation_are_not_actionable() {
        for text in [
            "[雑音]",
            "(無音)",
            "（拍手）",
            "<音楽>",
            "【BGM】",
            "♪",
            "♪音楽♪",
            "（（雑音））",
            "（笑）",
            "",
            "   ",
            "...",
            "。",
            "、",
            "？",
            "！",
        ] {
            assert!(!is_actionable_transcript(text), "{text}");
        }
    }

    #[test]
    fn short_backchannels_and_tagged_speech_are_actionable() {
        for text in [
            "うん",
            "はい",
            "え？",
            "あ",
            "OK",
            "  うん  ",
            "ありがとう（笑）",
            "わかった（雑音あり）",
        ] {
            assert!(is_actionable_transcript(text), "{text}");
        }
    }

    #[test]
    fn backchannels_and_noise_let_the_companion_carry_on() {
        for text in [
            "うん",
            "うんうん",
            "うーん、なるほど。",
            "へぇー",
            "はい、はい",
            "そっか",
            "OK!",
            "Uh-huh",
            "[雑音]",
            "",
        ] {
            assert!(is_backchannel(text), "{text}");
        }
    }

    #[test]
    fn anything_with_meaning_stops_the_companion() {
        for text in [
            "ちょっと待って",
            "うん、でも違う",
            "はいはい、それで？",
            "え？",
            "ねえ",
            "no",
        ] {
            assert!(!is_backchannel(text), "{text}");
        }
    }
}
