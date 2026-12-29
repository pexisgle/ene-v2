//! The streaming parser that splits a reply into the text the listener reads,
//! the text the voice reads, and the body expressions between them.
//!
//! A reply may carry inline body tags `[[<kind>:<name> key=value ...]]` with
//! `<kind>` one of `expr`, `motion`, `look`, `effect`, the silent mark
//! `[[silent]]`, and the voice's own markup such as `[laughs]`. Everything
//! else — WikiLinks, `[[todo:item]]`, code — passes through as ordinary text.
//! The parser is fed deltas as the model writes them and never lets a
//! half-written tag leak into either text; feeding it the whole reply or one
//! character at a time gives the same concatenated result.
//!
//! Code spans are protected from tag parsing: a fenced block (``` ... ```)
//! protects across lines, and an inline span (`` `...` ``) buffers its text
//! until the matching closing backticks arrive. An inline span that meets a
//! newline, grows past `INLINE_LIMIT` chars, or is still open at `finish()`
//! is aborted: the opening backticks go out literally and the buffered text
//! is replayed through normal tag parsing, so one unclosed backtick never
//! mutes the `[[...]]` stripping for the rest of the reply.

use crate::{
    speech::{MarkupFilter, SpeechGuide},
    types::BodyCatalog,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The four kinds of inline body expression, written `[[<kind>:<name>]]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Expression {
    pub kind: ExpressionKind,
    pub name: String,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
}

/// The three outputs of one piece of a reply.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedChunk {
    /// What the listener reads: body tags and the speech guide's markup removed.
    pub display: String,
    /// What the voice reads: body tags removed, voice tags kept.
    pub tts: String,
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
    filter: MarkupFilter,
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
    /// the texts). `guide` is the voice's speech guide: its markup is hidden
    /// from `display` only, never from `tts`. `self_name` strips one leading
    /// `[<name>]: ` or `[<name>]：` prefix, the way a reply that answers in a
    /// multi-companion room is labelled.
    pub fn new(
        catalog: Option<BodyCatalog>,
        guide: Option<SpeechGuide>,
        self_name: Option<String>,
    ) -> Self {
        let prefix = self_name
            .filter(|name| !name.is_empty())
            .map(|name| [format!("[{name}]:"), format!("[{name}]：")]);
        Self {
            catalog,
            filter: MarkupFilter::new(&guide.unwrap_or_default()),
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
        let rest = self.filter.finish();
        self.emit_display(&rest, &mut chunk);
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

    /// Emits ordinary text into both outputs.
    fn emit(&mut self, text: &str, chunk: &mut ParsedChunk) {
        if text.is_empty() {
            return;
        }
        chunk.tts.push_str(text);
        let shown = self.filter.push(text);
        self.emit_display(&shown, chunk);
    }

    fn emit_char(&mut self, ch: char, chunk: &mut ParsedChunk) {
        let mut text = [0; 4];
        self.emit(ch.encode_utf8(&mut text), chunk);
    }

    fn emit_display(&mut self, shown: &str, chunk: &mut ParsedChunk) {
        if shown.chars().any(|c| !c.is_whitespace()) {
            self.audible = true;
        }
        chunk.display.push_str(shown);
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
    use crate::types::MotionInfo;

    struct Output {
        display: String,
        tts: String,
        expressions: Vec<Expression>,
        silent: bool,
    }

    /// The reply parsed in one piece and one character at a time; both must agree.
    fn parse(text: &str) -> Output {
        parse_with(text, None, None, None)
    }

    fn parse_with(
        text: &str,
        catalog: Option<BodyCatalog>,
        guide: Option<SpeechGuide>,
        self_name: Option<&str>,
    ) -> Output {
        let whole = run(text, catalog.clone(), guide.clone(), self_name, false);
        let streamed = run(text, catalog, guide, self_name, true);
        assert_eq!(whole.display, streamed.display, "display of {text:?}");
        assert_eq!(whole.tts, streamed.tts, "tts of {text:?}");
        assert_eq!(
            whole.expressions, streamed.expressions,
            "expressions of {text:?}"
        );
        assert_eq!(whole.silent, streamed.silent, "silent of {text:?}");
        whole
    }

    fn run(
        text: &str,
        catalog: Option<BodyCatalog>,
        guide: Option<SpeechGuide>,
        self_name: Option<&str>,
        streamed: bool,
    ) -> Output {
        let mut parser = ExpressionParser::new(catalog, guide, self_name.map(str::to_owned));
        let mut out = Output {
            display: String::new(),
            tts: String::new(),
            expressions: Vec::new(),
            silent: false,
        };
        let take = |chunk: ParsedChunk, out: &mut Output| {
            out.display.push_str(&chunk.display);
            out.tts.push_str(&chunk.tts);
            out.expressions.extend(chunk.expressions);
        };
        if streamed {
            for ch in text.chars() {
                let mut buf = [0; 4];
                take(parser.push(ch.encode_utf8(&mut buf)), &mut out);
            }
        } else {
            take(parser.push(text), &mut out);
        }
        out.silent = parser.is_silent();
        take(parser.finish(), &mut out);
        out
    }

    fn catalog() -> BodyCatalog {
        BodyCatalog {
            expressions: vec!["happy".to_owned(), "nod".to_owned()],
            motions: vec![MotionInfo {
                name: "wave".to_owned(),
                loop_motion: false,
                resting: false,
            }],
            looks: vec!["user".to_owned()],
            effects: vec!["celebrate".to_owned()],
        }
    }

    #[test]
    fn plain_text_passes_through() {
        let out = parse("こんにちは、[laughs] 元気？");
        assert_eq!(out.display, "こんにちは、[laughs] 元気？");
        assert_eq!(out.tts, "こんにちは、[laughs] 元気？");
        assert_eq!(out.expressions, Vec::<Expression>::new());
        assert!(!out.silent);
    }

    #[test]
    fn body_tags_are_stripped_and_collected() {
        let out = parse("[[expr:surprised]]えっ、本当！？[[motion:wave loop=false]]すごいね");
        assert_eq!(out.display, "えっ、本当！？すごいね");
        assert_eq!(out.tts, "えっ、本当！？すごいね");
        assert_eq!(
            out.expressions,
            [
                Expression {
                    kind: ExpressionKind::Expr,
                    name: "surprised".to_owned(),
                    params: BTreeMap::new(),
                },
                Expression {
                    kind: ExpressionKind::Motion,
                    name: "wave".to_owned(),
                    params: BTreeMap::from([("loop".to_owned(), "false".to_owned())]),
                },
            ]
        );
    }

    #[test]
    fn params_are_parsed_and_bad_tokens_skipped() {
        let out = parse("[[look:point x=0.5 y=0.2]][[motion:wave loop=true fast]]見て");
        assert_eq!(out.display, "見て");
        assert_eq!(
            out.expressions[0].params,
            BTreeMap::from([
                ("x".to_owned(), "0.5".to_owned()),
                ("y".to_owned(), "0.2".to_owned()),
            ])
        );
        assert_eq!(
            out.expressions[1].params,
            BTreeMap::from([("loop".to_owned(), "true".to_owned())])
        );
    }

    #[test]
    fn non_body_brackets_pass_through() {
        for text in [
            "[[WikiLink]] を見て",
            "[[todo:item]] を片付ける",
            "[[expr]] だけ",
            "[[e]]",
            "見て[[Wiki",
            "[[ex",
            "a ] b ]] c",
        ] {
            let out = parse(text);
            assert_eq!(out.display, text, "{text:?}");
            assert_eq!(out.tts, text, "{text:?}");
            assert_eq!(out.expressions, Vec::<Expression>::new(), "{text:?}");
        }
    }

    #[test]
    fn the_escape_outputs_literal_brackets() {
        let out = parse(r"\[[expr:happy]] です");
        assert_eq!(out.display, "[[expr:happy]] です");
        assert_eq!(out.expressions, Vec::<Expression>::new());
        assert_eq!(parse(r"a\[b").display, r"a\[b");
        assert_eq!(parse("end\\").display, "end\\");

        // The escape works for the silent mark too.
        let out = parse(r"\[[silent]]");
        assert_eq!(out.display, "[[silent]]");
        assert!(!out.silent);
    }

    #[test]
    fn code_is_never_parsed() {
        for text in [
            "`[[expr:happy]]` です",
            "```\n[[expr:happy]]\n```",
            "```rust\nlet x = [[1]];\n```\n終わり",
            "``[[expr:happy]]`` です",
        ] {
            let out = parse(text);
            assert_eq!(out.display, text, "{text:?}");
            assert_eq!(out.tts, text, "{text:?}");
            assert_eq!(out.expressions, Vec::<Expression>::new(), "{text:?}");
        }
        // After the code ends, tags parse again.
        let out = parse("`x`[[expr:happy]]y");
        assert_eq!(out.display, "`x`y");
        assert_eq!(out.expressions.len(), 1);
    }

    #[test]
    fn an_unclosed_backtick_never_mutes_the_tags() {
        // Unclosed on the same line: finish() replays the span as text.
        let out = parse("`oops [[expr:happy]]");
        assert_eq!(out.display, "`oops ");
        assert_eq!(out.expressions.len(), 1);

        // Unclosed at a newline: the span is replayed right away.
        let out = parse("`oops\n[[expr:happy]]");
        assert_eq!(out.display, "`oops\n");
        assert_eq!(out.tts, "`oops\n");
        assert_eq!(out.expressions.len(), 1);

        // The silent mark is stripped after an unclosed backtick too.
        let out = parse("`oops\n[[silent]]");
        assert_eq!(out.display, "`oops\n");
        assert_eq!(out.tts, "`oops\n");

        // A span that grows past the limit is given up on and replayed.
        let long = format!("`{}[[expr:happy]]", "a".repeat(300));
        let out = parse(&long);
        assert_eq!(out.display, format!("`{}", "a".repeat(300)));
        assert_eq!(out.expressions.len(), 1);

        // A lone trailing backtick is emitted as written.
        assert_eq!(parse("end`").display, "end`");
        assert_eq!(parse("end``").display, "end``");
    }

    #[test]
    fn the_old_xml_silent_mark_is_ordinary_text() {
        // `<silent/>` no longer collides with the voice's own XML-like tags.
        for text in [
            "<silent/>",
            "1 < 2",
            "<silent",
            "<silentx/>",
            "a <silent/> b",
        ] {
            let out = parse(text);
            assert_eq!(out.display, text, "{text:?}");
            assert_eq!(out.tts, text, "{text:?}");
            assert!(!out.silent, "{text:?}");
        }
    }

    #[test]
    fn silent_marker_is_stripped_and_tracked() {
        let out = parse("[[silent]]");
        assert_eq!(out.display, "");
        assert_eq!(out.tts, "");
        assert!(out.silent);

        let out = parse("[[expr:nod]][[silent]]");
        assert_eq!(out.display, "");
        assert_eq!(out.expressions.len(), 1);
        assert!(out.silent);

        let out = parse("[[silent]]  \n");
        assert!(out.silent, "whitespace-only display stays silent");

        let out = parse("はい[[silent]]");
        assert_eq!(out.display, "はい");
        assert!(!out.silent);

        let out = parse("[[silent]]はい");
        assert!(!out.silent);

        // A near miss is ordinary text.
        assert_eq!(parse("[[silent]").display, "[[silent]");
        assert_eq!(parse("[[silen]]").display, "[[silen]]");
        assert_eq!(parse("[[silentx]]").display, "[[silentx]]");
        assert_eq!(parse("[[silent").display, "[[silent");
    }

    #[test]
    fn the_catalog_drops_unknown_names() {
        let out = parse_with(
            "[[expr:happy]]A[[expr:sad]]B[[motion:wave]]C[[look:away]]D",
            Some(catalog()),
            None,
            None,
        );
        assert_eq!(out.display, "ABCD");
        assert_eq!(
            out.expressions
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["happy", "wave"]
        );
        // Without a catalog every name is kept.
        let out = parse("[[expr:sad]]A");
        assert_eq!(out.expressions.len(), 1);
    }

    #[test]
    fn unclosed_body_tags_are_dropped() {
        assert_eq!(parse("こんにちは[[expr:hap").display, "こんにちは");
        assert_eq!(parse("[[expr:").display, "");
        assert_eq!(parse("A[[motion:wave loop=t").display, "A");
        assert_eq!(
            parse("こんにちは[[expr:hap").expressions,
            Vec::<Expression>::new()
        );
    }

    #[test]
    fn voice_markup_is_hidden_from_display_only() {
        let guide = || Some(SpeechGuide::new("guide", "square,angle"));
        let out = parse_with("[[expr:happy]]はい[laughs]<happy>元気", None, guide(), None);
        assert_eq!(out.display, "はい元気");
        assert_eq!(out.tts, "はい[laughs]<happy>元気");
        assert_eq!(out.expressions.len(), 1);
    }

    #[test]
    fn the_self_name_prefix_is_stripped_once() {
        let name = Some("えね");
        assert_eq!(
            parse_with("[えね]: こんにちは", None, None, name).display,
            "こんにちは"
        );
        assert_eq!(
            parse_with("[えね]：こんにちは", None, None, name).display,
            "こんにちは"
        );
        assert_eq!(
            parse_with("[えね]:　こんにちは", None, None, name).display,
            "こんにちは"
        );
        assert_eq!(
            parse_with("[えね]:こんにちは", None, None, name).display,
            "こんにちは"
        );
        // No colon, no strip; and only at the very start.
        assert_eq!(
            parse_with("[えね] こんにちは", None, None, name).display,
            "[えね] こんにちは"
        );
        assert_eq!(
            parse_with("あ[えね]: こんにちは", None, None, name).display,
            "あ[えね]: こんにちは"
        );
        assert_eq!(
            parse_with("[えね]: あ[えね]: い", None, None, name).display,
            "あ[えね]: い"
        );
        // Without a self name nothing is stripped.
        assert_eq!(parse("[えね]: こんにちは").display, "[えね]: こんにちは");
    }

    #[test]
    fn a_leading_body_tag_still_parses_when_self_name_is_set() {
        let out = parse_with("[[expr:happy]]こんにちは！", None, None, Some("えね"));
        assert_eq!(out.display, "こんにちは！");
        assert_eq!(out.tts, "こんにちは！");
        assert_eq!(
            out.expressions,
            vec![Expression {
                kind: ExpressionKind::Expr,
                name: "happy".to_owned(),
                params: BTreeMap::new(),
            }]
        );
    }

    #[test]
    fn an_empty_name_is_stripped_without_an_expression() {
        let out = parse("A[[expr:]]B[[motion:  ]]C");
        assert_eq!(out.display, "ABC");
        assert_eq!(out.expressions, Vec::<Expression>::new());
    }
}
