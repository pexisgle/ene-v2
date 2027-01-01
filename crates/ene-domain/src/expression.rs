//! The streaming parser that splits a reply into the text the listener reads
//! and the body expressions between them.
//!
//! A reply may carry inline body tags `[[<kind>:<name> key=value ...]]` with
//! `<kind>` one of `expr`, `motion`, `look`, `effect`, and the silent mark
//! `[[silent]]`. Everything else — WikiLinks, `[[todo:item]]`, code — passes
//! through as ordinary text.
//! The parser is fed deltas as the model writes them and never lets a
//! half-written tag leak into the text; feeding it the whole reply or one
//! character at a time gives the same concatenated result.
//!
//! Code spans are protected from tag parsing: a fenced block (``` ... ```)
//! protects across lines, and an inline span (`` `...` ``) buffers its text
//! until the matching closing backticks arrive. An inline span that meets a
//! newline, grows past `INLINE_LIMIT` chars, or is still open at `finish()`
//! is aborted: the opening backticks go out literally and the buffered text
//! is replayed through normal tag parsing, so one unclosed backtick never
//! mutes the `[[...]]` stripping for the rest of the reply.

use crate::types::BodyCatalog;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

/// The four kinds of inline body expression, written `[[<kind>:<name>]]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExpressionKind {
    Expr,
    Motion,
    Look,
    Effect,
}

impl ExpressionKind {
    fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "expr" => Some(Self::Expr),
            "motion" => Some(Self::Motion),
            "look" => Some(Self::Look),
            "effect" => Some(Self::Effect),
            _ => None,
        }
    }
}

/// One body expression embedded in a reply.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Expression {
    pub kind: ExpressionKind,
    pub name: String,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
}

/// The outputs of one piece of a reply.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedChunk {
    /// What the listener reads: body tags removed.
    pub display: String,
    /// The body expressions the piece carried, in order.
    pub expressions: Vec<Expression>,
}

/// The tag prefixes that mark a body expression.
const BODY_TAGS: [&str; 4] = ["expr:", "motion:", "look:", "effect:"];

/// The inside of the `[[silent]]` mark that silences a reply.
const SILENT_TAG: &str = "silent";

/// How many backticks open or close a fenced code block.
const FENCE: u8 = 3;

/// The most chars an inline code span may buffer while waiting for its
/// closing backticks before it is given up on and replayed as ordinary text.
const INLINE_LIMIT: usize = 256;

#[derive(Debug)]
enum State {
    /// Matching the `[<name>]: ` prefix at the very start of the reply.
    Prefix,
    /// The prefix matched; deciding on one trailing space.
    PrefixSpace,
    /// Ordinary text.
    Text,
    /// A `\` that may begin the `\[[` escape.
    Escape,
    /// A `\[` that may begin the `\[[` escape.
    EscapeBracket,
    /// A `[` that may begin a `[[` tag.
    Bracket,
    /// Inside `[[...]]`, not yet known to be a body tag.
    Tag,
    /// Inside a confirmed body tag, waiting for `]]`.
    BodyTag,
}

/// The parser for one reply. See the module documentation for the grammar.
#[derive(Debug)]
pub struct ExpressionParser {
    catalog: Option<BodyCatalog>,
    prefix: Option<[String; 2]>,
    state: State,
    /// The text the current state is holding back until it is resolved.
    buf: String,
    /// Consecutive backticks just seen, not yet resolved into code state.
    tick_run: u8,
    in_fence: bool,
    /// Buffering a possible inline code span until its closing backticks.
    in_inline: bool,
    /// How many backticks opened the buffered inline span.
    inline_open: u8,
    /// The text buffered inside the inline span, without the opening ticks.
    inline_buf: String,
    /// `[[silent]]` was emitted.
    silent: bool,
    /// The display text produced so far is not only whitespace.
    audible: bool,
}

impl ExpressionParser {
    /// A parser for one reply.
    ///
    /// `catalog` is the presence's body catalog: when given, expression names
    /// it does not list are dropped from `expressions` (still stripped from
    /// the text). `self_name` strips one leading `[<name>]: ` or `[<name>]：`
    /// prefix, the way a reply that answers in a multi-companion room is
    /// labelled.
    pub fn new(catalog: Option<BodyCatalog>, self_name: Option<String>) -> Self {
        let prefix = self_name
            .filter(|name| !name.is_empty())
            .map(|name| [format!("[{name}]:"), format!("[{name}]：")]);
        Self {
            catalog,
            state: if prefix.is_some() {
                State::Prefix
            } else {
                State::Text
            },
            prefix,
            buf: String::new(),
            tick_run: 0,
            in_fence: false,
            in_inline: false,
            inline_open: 0,
            inline_buf: String::new(),
            silent: false,
            audible: false,
        }
    }

    /// Takes the next piece of the reply as the model writes it.
    pub fn push(&mut self, delta: &str) -> ParsedChunk {
        let mut chunk = ParsedChunk::default();
        for ch in delta.chars() {
            self.step(ch, &mut chunk);
        }
        chunk
    }

    /// Ends the reply, flushing whatever is still held back. An unclosed body
    /// tag is dropped without a sound; any other held-back text is emitted as
    /// it was written. An inline code span still open here is aborted: its
    /// opening backticks go out literally and its text is replayed through
    /// normal tag parsing.
    pub fn finish(&mut self) -> ParsedChunk {
        let mut chunk = ParsedChunk::default();
        // Resolve any code state still open before flushing held text: a
        // pending backtick run and an unclosed inline span go out as written,
        // their text replayed through normal tag parsing. Each pass emits at
        // least one backtick literally, so this always terminates.
        while self.tick_run > 0 || self.in_inline {
            if self.tick_run > 0 {
                self.end_ticks(&mut chunk);
            }
            if self.in_inline {
                self.abort_inline(&mut chunk);
            }
        }
        match self.state {
            State::Prefix | State::Escape | State::EscapeBracket | State::Bracket | State::Tag => {
                let held = std::mem::take(&mut self.buf);
                self.emit(&held, &mut chunk);
            }
            State::PrefixSpace | State::Text | State::BodyTag => {
                self.buf.clear();
            }
        }
        self.state = State::Text;
        chunk
    }

    /// Whether the reply was marked `[[silent]]` and the display text produced
    /// is whitespace-only. Safe to call after `finish()`.
    pub fn is_silent(&self) -> bool {
        self.silent && !self.audible
    }

    fn step(&mut self, ch: char, chunk: &mut ParsedChunk) {
        match self.state {
            State::Prefix => self.step_prefix(ch, chunk),
            State::PrefixSpace => self.step_prefix_space(ch, chunk),
            State::Text => self.step_text(ch, chunk),
            State::Escape => self.step_escape(ch, chunk),
            State::EscapeBracket => self.step_escape_bracket(ch, chunk),
            State::Bracket => self.step_bracket(ch, chunk),
            State::Tag => self.step_tag(ch, chunk),
            State::BodyTag => self.step_body_tag(ch, chunk),
        }
    }

    fn step_prefix(&mut self, ch: char, chunk: &mut ParsedChunk) {
        let candidate = format!("{}{ch}", self.buf);
        if let Some(prefix) = &self.prefix
            && prefix.iter().any(|p| p.starts_with(&candidate))
        {
            self.buf = candidate;
            if prefix.iter().any(|p| p == &self.buf) {
                self.state = State::PrefixSpace;
                self.buf.clear();
            }
            return;
        }
        // Not the prefix after all: replay every held char through the normal state machine
        // so an opening `[[expr:...]]` or `[[silent]]` is parsed instead of emitted literally.
        self.state = State::Text;
        let held = std::mem::take(&mut self.buf);
        for c in held.chars() {
            self.step(c, chunk);
        }
        self.step(ch, chunk);
    }

    fn step_prefix_space(&mut self, ch: char, chunk: &mut ParsedChunk) {
        self.state = State::Text;
        if ch != ' ' && ch != '　' {
            self.step_text(ch, chunk);
        }
    }

    fn step_text(&mut self, ch: char, chunk: &mut ParsedChunk) {
        if ch == '`' {
            // Held back until the run ends, so an inline span can still be
            // given up on and replayed as ordinary text.
            self.tick_run = self.tick_run.saturating_add(1);
            return;
        }
        if self.tick_run > 0 {
            self.end_ticks(chunk);
        }
        if self.in_fence {
            // Inside a fenced code block, everything is literal text.
            self.emit_char(ch, chunk);
            return;
        }
        if self.in_inline {
            if ch == '\n' {
                // An unclosed inline span ends at the line boundary.
                self.abort_inline(chunk);
                self.step(ch, chunk);
            } else {
                let mut text = [0; 4];
                self.buffer_inline(ch.encode_utf8(&mut text), chunk);
            }
            return;
        }
        match ch {
            '\\' => self.hold(State::Escape, ch),
            '[' => self.hold(State::Bracket, ch),
            _ => self.emit_char(ch, chunk),
        }
    }

    /// Applies what a run of backticks means now that the run has ended.
    fn end_ticks(&mut self, chunk: &mut ParsedChunk) {
        let run = std::mem::take(&mut self.tick_run);
        if self.in_fence {
            self.emit_ticks(run, chunk);
            if run >= FENCE {
                self.in_fence = false;
            }
        } else if self.in_inline {
            if run == self.inline_open {
                // The matching close: the whole span is literal code text.
                self.in_inline = false;
                self.emit_ticks(self.inline_open, chunk);
                let held = std::mem::take(&mut self.inline_buf);
                self.emit(&held, chunk);
                self.emit_ticks(run, chunk);
            } else {
                // Not the matching close: the run is part of the span's text.
                self.buffer_inline(&"`".repeat(run as usize), chunk);
            }
        } else if run >= FENCE {
            self.emit_ticks(run, chunk);
            self.in_fence = true;
        } else {
            // A possible inline code span: buffer it until it closes, so an
            // unclosed backtick cannot mute the tags that follow.
            self.in_inline = true;
            self.inline_open = run;
            self.inline_buf.clear();
        }
    }

    /// Emits `run` backticks as literal text.
    fn emit_ticks(&mut self, run: u8, chunk: &mut ParsedChunk) {
        self.emit(&"`".repeat(run as usize), chunk);
    }

    /// Adds text to the buffered inline span, aborting the span when it grows
    /// past the limit: an unclosed backtick must not mute the rest of the reply.
    fn buffer_inline(&mut self, text: &str, chunk: &mut ParsedChunk) {
        self.inline_buf.push_str(text);
        if self.inline_buf.chars().count() > INLINE_LIMIT {
            self.abort_inline(chunk);
        }
    }

    /// Gives up on the buffered inline span: the opening backticks go out
    /// literally and the held text is replayed through the normal state
    /// machine, so any tag inside it is parsed after all.
    fn abort_inline(&mut self, chunk: &mut ParsedChunk) {
        self.in_inline = false;
        self.emit_ticks(self.inline_open, chunk);
        let held = std::mem::take(&mut self.inline_buf);
        for c in held.chars() {
            self.step(c, chunk);
        }
    }

    fn step_escape(&mut self, ch: char, chunk: &mut ParsedChunk) {
        if ch == '[' {
            self.state = State::EscapeBracket;
            self.buf.push(ch);
            return;
        }
        self.state = State::Text;
        let held = std::mem::take(&mut self.buf);
        self.emit(&held, chunk);
        self.step_text(ch, chunk);
    }

    fn step_escape_bracket(&mut self, ch: char, chunk: &mut ParsedChunk) {
        self.state = State::Text;
        if ch == '[' {
            // The `\[[` escape: a literal `[[`.
            self.buf.clear();
            self.emit("[[", chunk);
            return;
        }
        let held = std::mem::take(&mut self.buf);
        self.emit(&held, chunk);
        self.step_text(ch, chunk);
    }

    fn step_bracket(&mut self, ch: char, chunk: &mut ParsedChunk) {
        if ch == '[' {
            self.state = State::Tag;
            self.buf.push(ch);
            return;
        }
        self.state = State::Text;
        let held = std::mem::take(&mut self.buf);
        self.emit(&held, chunk);
        self.step_text(ch, chunk);
    }

    fn step_tag(&mut self, ch: char, chunk: &mut ParsedChunk) {
        self.buf.push(ch);
        if self.buf.ends_with("]]") {
            let inner = self.buf[2..self.buf.len() - 2].to_owned();
            self.state = State::Text;
            self.buf.clear();
            if inner == SILENT_TAG {
                self.silent = true;
            } else if is_body_tag(&inner) {
                self.finish_body_tag(&inner, chunk);
            } else {
                // A complete bracket pair that is not a body tag: ordinary text.
                self.emit(&format!("[[{inner}]]"), chunk);
            }
            return;
        }
        if ch == ']' {
            // A trailing `]` may still become the `]]` that closes a tag.
            return;
        }
        let inner = &self.buf[2..];
        if is_body_tag(inner) {
            self.state = State::BodyTag;
        } else if !could_be_body_tag(inner) && !could_be_silent(inner) {
            // Not a body tag after all: the held text is ordinary text.
            self.state = State::Text;
            let held = std::mem::take(&mut self.buf);
            self.emit(&held, chunk);
        }
    }

    fn step_body_tag(&mut self, ch: char, chunk: &mut ParsedChunk) {
        self.buf.push(ch);
        if self.buf.ends_with("]]") {
            let inner = self.buf[2..self.buf.len() - 2].to_owned();
            self.state = State::Text;
            self.buf.clear();
            self.finish_body_tag(&inner, chunk);
        }
    }

    /// Collects a complete body tag. The tag itself never reaches either text;
    /// the expression is kept unless the catalog does not list its name.
    fn finish_body_tag(&mut self, inner: &str, chunk: &mut ParsedChunk) {
        let Some((tag, rest)) = inner.split_once(':') else {
            return;
        };
        let Some(kind) = ExpressionKind::from_tag(tag) else {
            return;
        };
        let mut parts = rest.split_whitespace();
        let Some(name) = parts.next() else {
            return;
        };
        if let Some(catalog) = &self.catalog
            && !catalog.contains(kind, name)
        {
            return;
        }
        let params = parts
            .filter_map(|part| {
                part.split_once('=')
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
            })
            .collect();
        chunk.expressions.push(Expression {
            kind,
            name: name.to_owned(),
            params,
        });
    }

    /// Moves to `state`, holding `ch` in the buffer until it is resolved.
    fn hold(&mut self, state: State, ch: char) {
        self.state = state;
        self.buf.clear();
        self.buf.push(ch);
    }

    /// Emits ordinary text into the display output.
    fn emit(&mut self, text: &str, chunk: &mut ParsedChunk) {
        if text.is_empty() {
            return;
        }
        if text.chars().any(|c| !c.is_whitespace()) {
            self.audible = true;
        }
        chunk.display.push_str(text);
    }

    fn emit_char(&mut self, ch: char, chunk: &mut ParsedChunk) {
        let mut text = [0; 4];
        self.emit(ch.encode_utf8(&mut text), chunk);
    }
}

/// Whether `inner` starts with one of the body tag prefixes.
fn is_body_tag(inner: &str) -> bool {
    BODY_TAGS.iter().any(|tag| inner.starts_with(tag))
}

/// Whether `inner` could still grow into a body tag prefix.
fn could_be_body_tag(inner: &str) -> bool {
    BODY_TAGS.iter().any(|tag| tag.starts_with(inner))
}

/// Whether `inner` could still grow into the `[[silent]]` mark.
fn could_be_silent(inner: &str) -> bool {
    SILENT_TAG.starts_with(inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The display text and expressions of `input`, whether it is fed whole
    /// or one character at a time.
    fn parse_whole_and_by_char(
        catalog: Option<BodyCatalog>,
        self_name: Option<String>,
        input: &str,
    ) -> (String, Vec<Expression>) {
        let mut whole = ExpressionParser::new(catalog.clone(), self_name.clone());
        let mut chunk = whole.push(input);
        let finished = whole.finish();
        chunk.display.push_str(&finished.display);
        chunk.expressions.extend(finished.expressions);

        let mut by_char = ExpressionParser::new(catalog, self_name);
        let mut split = ParsedChunk::default();
        for c in input.chars() {
            let piece = by_char.push(&c.to_string());
            split.display.push_str(&piece.display);
            split.expressions.extend(piece.expressions);
            assert!(
                by_char.is_silent() == whole.is_silent(),
                "silent differs at {c:?}"
            );
        }
        let finished = by_char.finish();
        split.display.push_str(&finished.display);
        split.expressions.extend(finished.expressions);
        assert_eq!(
            split.display, chunk.display,
            "char by char differs: {input:?}"
        );
        assert_eq!(split.expressions, chunk.expressions, "{input:?}");
        (chunk.display, chunk.expressions)
    }

    #[test]
    fn a_reply_splits_into_the_text_and_the_expressions() {
        let cases = [
            ("こんにちは", "こんにちは", vec![]),
            (
                "えっ[[expr:surprised]]本当！？",
                "えっ本当！？",
                vec![json!({"kind": "expr", "name": "surprised", "params": {}})],
            ),
            (
                "[[motion:wave loop=true]]やあ[[look:user]]",
                "やあ",
                vec![
                    json!({"kind": "motion", "name": "wave", "params": {"loop": "true"}}),
                    json!({"kind": "look", "name": "user", "params": {}}),
                ],
            ),
            // A bracket pair that is no body tag, or an unfinished one.
            ("[[todo:buy milk]]", "[[todo:buy milk]]", vec![]),
            ("[[expr:happy", "", vec![]),
            ("[[todo:x", "[[todo:x", vec![]),
            // An escaped `[[` is text.
            (r"\[[expr:happy]]", "[[expr:happy]]", vec![]),
            // Code is protected, and an unclosed backtick only holds itself.
            ("`[[expr:happy]]`", "`[[expr:happy]]`", vec![]),
            (
                "```\n[[expr:happy]]\n```",
                "```\n[[expr:happy]]\n```",
                vec![],
            ),
            (
                "`a\n[[expr:happy]]",
                "`a\n",
                vec![json!({"kind": "expr", "name": "happy", "params": {}})],
            ),
            // A body tag with no name is stripped and carried by neither.
            ("a[[expr:]]b", "ab", vec![]),
        ];
        for (input, display, expressions) in cases {
            let (shown, found) = parse_whole_and_by_char(None, None, input);
            assert_eq!(shown, display, "{input:?}");
            assert_eq!(
                found
                    .iter()
                    .map(|e| serde_json::to_value(e).expect("json"))
                    .collect::<Vec<_>>(),
                expressions,
                "{input:?}"
            );
        }
    }

    #[test]
    fn an_unclosed_backtick_never_mutes_the_tags() {
        let long = "x".repeat(INLINE_LIMIT + 1);
        for text in ["a ", long.as_str()] {
            let (display, expressions) =
                parse_whole_and_by_char(None, None, &format!("`{text}[[expr:happy]]"));
            assert_eq!(display, format!("`{text}"));
            assert_eq!(expressions.len(), 1, "{text:?}");
        }
    }

    #[test]
    fn the_silent_mark_silences_only_a_reply_with_no_words() {
        let silent = |input: &str| {
            let mut parser = ExpressionParser::new(None, None);
            parser.push(input);
            parser.finish();
            parser.is_silent()
        };
        assert!(silent("[[silent]]"));
        assert!(silent("[[silent]]  "), "whitespace keeps the silence");
        assert!(!silent("[[silent]]hello"), "words break the silence");
        assert!(!silent("hello"), "an unmarked reply is never silent");
    }

    #[test]
    fn a_catalog_drops_the_names_the_body_does_not_have() {
        let catalog = BodyCatalog {
            expressions: vec!["happy".to_owned()],
            ..BodyCatalog::default()
        };
        let (display, expressions) =
            parse_whole_and_by_char(Some(catalog), None, "[[expr:happy]][[expr:sad]]x");
        assert_eq!(display, "x", "both tags are stripped");
        assert_eq!(expressions.len(), 1);
        assert_eq!(expressions[0].name, "happy");
    }

    #[test]
    fn a_name_prefix_is_stripped_from_the_start_only() {
        let name = Some("エネ".to_owned());
        for (input, expected) in [
            ("[エネ]: こんにちは", "こんにちは"),
            ("[エネ]：こんにちは", "こんにちは"),
            ("[エネ]:  [expr:happy]", " [expr:happy]"),
            ("こんにちは [エネ]: x", "こんにちは [エネ]: x"),
            ("[ユキ]: こんにちは", "[ユキ]: こんにちは"),
        ] {
            let (display, _) = parse_whole_and_by_char(None, name.clone(), input);
            assert_eq!(display, expected, "{input:?}");
        }
    }
}
