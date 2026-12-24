//! What a voice says of a reply, clause by clause while the reply is written.
//!
//! A clause is said once it is whole, so it ends where a speaker would pause: at
//! the end of a sentence, or at a comma once there is enough to say. Markdown,
//! code and addresses are left out, because hearing them helps nobody.

use crate::speech_guide::is_open_tag;
use lazy_regex::regex;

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
#[derive(Debug, Default)]
pub(crate) struct Clauses {
    written: String,
    started: bool,
    in_code: bool,
}

impl Clauses {
    /// Takes the next text of the reply, and answers the clauses it completes.
    pub(crate) fn push(&mut self, text: &str) -> Vec<String> {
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
    pub(crate) fn finish(mut self) -> Option<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
