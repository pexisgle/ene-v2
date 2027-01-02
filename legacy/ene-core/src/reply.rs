//! One reply as it is written: what the listener may read now, and the clauses
//! the voice may say now.
//!
//! A reply is shown and spoken in the order its model wrote it, so the opening
//! it may start with - the tag of a silent reply - is held back until the words
//! after it show it was not one. What is streamed and what the history keeps
//! are then the same words, because both are read through a [`Reply`].

use crate::clauses::Clauses;
use crate::speech_guide::{MarkupFilter, SpeechGuide};

/// What a model writes when it chooses to say nothing.
const SILENT: &str = "<silent/>";

/// One reply as it is written.
#[derive(Debug)]
pub struct Reply {
    /// What the reply opened with, while it could still be a silent reply.
    opening: Option<String>,
    markup: MarkupFilter,
    clauses: Clauses,
}

/// One step of a reply: what the listener may read of it, and the clauses the
/// voice may say now.
#[derive(Debug)]
pub struct Piece {
    /// The text, without the speech model's markup.
    pub shown: String,
    /// The clauses to say, from the same text with its markup: the engine reads
    /// the tags.
    pub clauses: Vec<String>,
}

impl Reply {
    pub fn new(guide: &SpeechGuide) -> Self {
        Self {
            opening: Some(String::new()),
            markup: MarkupFilter::new(guide),
            clauses: Clauses::default(),
        }
    }

    /// Takes the next text of the reply, and answers what it gives to show and
    /// to say, or `None` while it gives nothing.
    pub fn push(&mut self, text: &str) -> Option<Piece> {
        let text = match self.opening.take() {
            None => text.to_owned(),
            Some(mut opening) => {
                opening.push_str(text);
                match opening_shown(&opening) {
                    Some(released) => released,
                    None => {
                        self.opening = Some(opening);
                        return None;
                    }
                }
            }
        };
        Some(self.piece(&text))
    }

    /// Ends the reply, and answers what it still held.
    pub fn finish(mut self) -> Option<Piece> {
        let released = self.opening.take().as_deref().and_then(opening_finished);
        let mut piece = match released {
            Some(text) => self.piece(&text),
            None => Piece {
                shown: String::new(),
                clauses: Vec::new(),
            },
        };
        piece.shown.push_str(&self.markup.finish());
        piece.clauses.extend(self.clauses.finish());
        (!piece.shown.is_empty() || !piece.clauses.is_empty()).then_some(piece)
    }

    fn piece(&mut self, text: &str) -> Piece {
        Piece {
            shown: self.markup.push(text),
            clauses: self.clauses.push(text),
        }
    }
}

/// What an opening that is not silent after all shows: its text, without the
/// whitespace in front of it and without the tag of a silent reply. `None`
/// while it is empty or could still become one.
fn opening_shown(opening: &str) -> Option<String> {
    let trimmed = opening.trim_start();
    if SILENT.starts_with(trimmed) {
        return None;
    }
    let Some(rest) = trimmed.strip_prefix(SILENT) else {
        return Some(trimmed.to_owned());
    };
    let rest = rest.trim_start();
    (!rest.is_empty()).then(|| rest.to_owned())
}

/// What is left of an opening at the end of a reply: the ordinary text it turned
/// out to be, or nothing when it was a silent reply or whitespace.
fn opening_finished(opening: &str) -> Option<String> {
    let trimmed = opening.trim_start();
    if trimmed.is_empty() || trimmed.starts_with(SILENT) {
        return None;
    }
    Some(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speech_guide::Markup;

    fn guide(markup: &str) -> SpeechGuide {
        SpeechGuide::new(crate::speech_guide::PLAIN_TEXT, markup)
    }

    /// What one reply shows and says over its deltas, as the listener reads it
    /// and the voice says it step by step.
    fn read(guide: &SpeechGuide, deltas: &[&str]) -> (String, Vec<String>) {
        let mut reply = Reply::new(guide);
        let (mut shown, mut said) = (String::new(), Vec::new());
        for delta in deltas {
            if let Some(piece) = reply.push(delta) {
                shown.push_str(&piece.shown);
                said.extend(piece.clauses);
            }
        }
        if let Some(piece) = reply.finish() {
            shown.push_str(&piece.shown);
            said.extend(piece.clauses);
        }
        (shown, said)
    }

    /// A silent reply is held back however it is written: split over deltas, or
    /// surrounded by whitespace. Words after it are what the listener reads.
    #[test]
    fn a_silent_reply_is_held_back_and_the_words_after_it_are_not() {
        let plain = SpeechGuide::default();
        for deltas in [
            &["<silent/>"] as &[&str],
            &["<sile", "nt", "/>"],
            &["\n  <silent/>  \n"],
            &["<silent/>", "  "],
        ] {
            let (shown, said) = read(&plain, deltas);
            assert_eq!(shown, "", "{deltas:?}");
            assert_eq!(said, [] as [String; 0]);
        }
        let (shown, _) = read(&plain, &["<silent/>", "はい。"]);
        assert_eq!(shown, "はい。");
        let (shown, _) = read(&plain, &["  <sile", "nt/>", "はい。"]);
        assert_eq!(shown, "はい。");
    }

    /// An opening that could still be a tag but turns out to be ordinary text
    /// is shown at the end of the reply.
    #[test]
    fn a_lone_bracket_is_ordinary_text_at_the_end() {
        let plain = SpeechGuide::default();
        for (deltas, expected) in [
            (&["<"] as &[&str], "<"),
            (&["1 <", " 2"], "1 < 2"),
            (&["<silent"], "<silent"),
            (&["  \n "], ""),
        ] {
            let (shown, _) = read(&plain, deltas);
            assert_eq!(shown, expected, "{deltas:?}");
        }
    }

    /// The listener reads the reply without the speech model's markup, while the
    /// voice is said the same text with it.
    #[test]
    fn markup_is_hidden_from_what_is_shown_and_kept_for_the_voice() {
        let guide = guide("angle,square");
        let (shown, _) = read(&guide, &["<happy>こんにちは", "[laughs]元気？"]);
        assert_eq!(shown, "こんにちは元気？");
        let (_, said) = read(&guide, &["<happy>こんにちは。", "[laughs]元気ですか。"]);
        assert_eq!(said, ["<happy>こんにちは。", "[laughs]元気ですか。"]);
        assert_eq!(guide.markup, [Markup::Angle, Markup::Square]);
    }
}
