//! Streaming text chunker for speech synthesis.
//!
//! The chunker trades a little prosody for latency: the first chunk is cut as
//! early as a natural clause allows, so audio starts while the model is still
//! writing. Later chunks wait for longer clauses so the voice keeps its rhythm.
//! Markdown noise and code are dropped, because reading them aloud only wastes
//! the listener's time.

/// Sentence-ending boundaries, cut as soon as they appear.
const SENTENCE_ENDS: &[char] = &['。', '！', '？', '\n', '.', '!', '?'];

/// Clause boundaries, cut once the clause carries enough weight.
const CLAUSE_ENDS: &[char] = &['、', ',', '…', '—', '：', ':', '；', ';'];

/// Trailing punctuation and brackets that belong to the chunk they follow.
const SENTENCE_TAIL: &[char] = &['」', '』', '）', ')', '"', '\'', '！', '？', '!', '?'];

/// Weighted length that opens the first clause: 8 Japanese or 16 ASCII chars.
const FIRST_CLAUSE_UNITS: usize = 16;

/// Weighted length that opens a steady-state clause: 32 Japanese or 64 ASCII.
const STEADY_UNITS: usize = 64;

/// Weighted length that forces the first chunk out even without punctuation:
/// 24 Japanese or 48 ASCII chars. Keeps the start of speech snappy.
const FIRST_MAX_UNITS: usize = 48;

/// Weighted length that forces a steady-state chunk out without punctuation:
/// 80 Japanese or 160 ASCII chars. Long enough to keep the prosody calm.
const STEADY_MAX_UNITS: usize = 160;

/// Single-character Japanese particles that a fallback cut may follow.
const SHORT_PARTICLES: &[char] = &['は', 'が', 'を', 'に', 'で', 'と', 'も', 'へ', 'や', 'の'];

/// Multi-character Japanese particles that a fallback cut may follow.
const LONG_PARTICLES: &[&str] = &["から", "まで", "けど", "ので", "のに", "より"];

/// Backticks in a row that open or close a fenced code block.
const FENCE_TICKS: u8 = 3;

/// Buffers streamed text and yields speech-ready chunks.
///
/// Before the first chunk is emitted the chunker is in its first-clause state
/// and cuts short clauses; afterwards it cuts long ones so the voice keeps a
/// natural rhythm. Call [`SpeechChunker::reset`] when a turn is abandoned, for
/// example because the companion starts a tool call.
#[derive(Clone, Debug, Default)]
pub struct SpeechChunker {
    buffer: String,
    /// Consecutive backticks seen at the end of the absorbed text.
    backticks: u8,
    in_code_fence: bool,
    emitted: bool,
}

impl SpeechChunker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pushes a streaming LLM text delta and returns zero or more chunks.
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        self.absorb(delta);
        self.drain_ready()
    }

    /// Flushes any remaining buffered text at the end of a turn.
    pub fn finish(&mut self) -> Option<String> {
        self.flush_backticks();
        let raw = core::mem::take(&mut self.buffer);
        self.in_code_fence = false;
        let chunk = sanitize_for_speech(&raw);
        if chunk.is_empty() {
            return None;
        }
        self.emitted = true;
        Some(chunk)
    }

    /// Resets internal buffer and returns to the first-clause state.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.backticks = 0;
        self.in_code_fence = false;
        self.emitted = false;
    }

    /// Whether any chunk has already been emitted in the current turn.
    pub fn has_emitted(&self) -> bool {
        self.emitted
    }

    /// Appends the speakable part of `delta`, dropping fenced code blocks.
    fn absorb(&mut self, delta: &str) {
        for ch in delta.chars() {
            if ch == '`' {
                self.backticks += 1;
                if self.backticks == FENCE_TICKS {
                    self.backticks = 0;
                    self.in_code_fence = !self.in_code_fence;
                }
                continue;
            }
            self.flush_backticks();
            if !self.in_code_fence {
                self.buffer.push(ch);
            }
        }
    }

    /// Emits backticks that were too few to open or close a fence.
    fn flush_backticks(&mut self) {
        if self.in_code_fence {
            self.backticks = 0;
            return;
        }
        for _ in 0..self.backticks {
            self.buffer.push('`');
        }
        self.backticks = 0;
    }

    fn drain_ready(&mut self) -> Vec<String> {
        let mut chunks = Vec::new();
        while let Some(end) = self.find_split() {
            let raw = self.split_prefix(end);
            let chunk = sanitize_for_speech(&raw);
            if chunk.is_empty() {
                continue;
            }
            self.emitted = true;
            chunks.push(chunk);
        }
        chunks
    }

    /// Splits `end` bytes off the buffer and returns them.
    fn split_prefix(&mut self, end: usize) -> String {
        let rest = self.buffer.split_off(end);
        core::mem::replace(&mut self.buffer, rest)
    }

    /// Byte offset just past the first boundary, if one is ready.
    ///
    /// Punctuation always wins. Text that carries no punctuation at all is cut
    /// by [`long_text_split`] once it grows past the current maximum, so a
    /// punctuation-free answer still starts speaking early.
    fn find_split(&self) -> Option<usize> {
        let text = self.buffer.as_str();
        let (threshold, max_units) = if self.emitted {
            (STEADY_UNITS, STEADY_MAX_UNITS)
        } else {
            (FIRST_CLAUSE_UNITS, FIRST_MAX_UNITS)
        };
        if let Some(end) = punctuation_split(text, threshold) {
            return Some(end);
        }
        if weighted_len(text) < max_units {
            return None;
        }
        long_text_split(text, max_units, threshold)
    }
}

/// The longest a tag such as `<happy>` or `[laughs]` may be; a longer run
/// after `<` or `[` is ordinary text.
const MAX_TAG: usize = 64;

/// Whether byte `at` falls inside a tag a speech model reads, so a cut there
/// would hand the engine half a tag.
fn in_tag(text: &str, at: usize) -> bool {
    let before = &text[..at];
    let Some(open) = before.rfind(['<', '[']) else {
        return false;
    };
    let close = if before.as_bytes()[open] == b'<' {
        '>'
    } else {
        ']'
    };
    at - open <= MAX_TAG && !before[open..].contains(close)
}

/// Byte offset just past the first punctuation boundary, if one is ready.
fn punctuation_split(text: &str, threshold: usize) -> Option<usize> {
    for (i, c) in text.char_indices() {
        if in_tag(text, i) {
            continue;
        }
        let end = i + c.len_utf8();
        if c == '.' {
            if let Some(split) = dotted_boundary(text, i, threshold) {
                return Some(split);
            }
            continue;
        }
        if SENTENCE_ENDS.contains(&c) {
            return Some(take_tail(text, end));
        }
        let long_enough = weighted_len(&text[..end]) >= threshold;
        if CLAUSE_ENDS.contains(&c) && long_enough && clause_break_valid(text, i, c) {
            return Some(end);
        }
    }
    None
}

/// Fallback cut for punctuation-free text that reached `max_units`.
///
/// Only the prefix that fits `max_units` is considered, and the cut prefers, in
/// order: the end of the last whitespace run, a Japanese particle, a script
/// change from hiragana to kanji or katakana, and finally a hard cut that never
/// breaks a URL, an ASCII word or a number in half.
fn long_text_split(text: &str, max_units: usize, threshold: usize) -> Option<usize> {
    let mut limit = fit_len(text, max_units);
    // A tag still being written is never cut; the text before it may be.
    while limit > 0 && in_tag(text, limit) {
        limit = text[..limit].rfind(['<', '[']).unwrap_or(0);
    }
    if limit == 0 {
        return None;
    }
    let heavy_enough = |end: usize| weighted_len(&text[..end]) >= threshold;
    if let Some(end) = whitespace_split(text, limit).filter(|end| heavy_enough(*end)) {
        return Some(end);
    }
    if let Some(end) = particle_split(text, limit).filter(|end| heavy_enough(*end)) {
        return Some(end);
    }
    if let Some(end) = script_split(text, limit) {
        return Some(end);
    }
    Some(hard_split(text, limit))
}

/// Byte length of the longest prefix whose weighted length fits `max_units`.
fn fit_len(text: &str, max_units: usize) -> usize {
    let mut units = 0;
    for (i, c) in text.char_indices() {
        let weight = unit_len(c);
        if units + weight > max_units {
            return i;
        }
        units += weight;
    }
    text.len()
}

/// End of the last whitespace run inside `text[..limit]`, so the cut falls
/// between words and not inside one.
fn whitespace_split(text: &str, limit: usize) -> Option<usize> {
    text[..limit]
        .char_indices()
        .filter(|(i, c)| c.is_whitespace() && !in_tag(text, *i))
        .map(|(i, c)| i + c.len_utf8())
        .next_back()
}

/// End of the last Japanese particle inside `text[..limit]`, provided the
/// character after it is not hiragana, so words like `はな` stay intact.
fn particle_split(text: &str, limit: usize) -> Option<usize> {
    let mut cut = None;
    for (i, _) in text[..limit].char_indices() {
        let Some(width) = particle_width(&text[i..]) else {
            continue;
        };
        let end = i + width;
        if end > limit || follows_hiragana(text, end) || in_tag(text, end) {
            continue;
        }
        cut = Some(end);
    }
    cut
}

/// Byte width of the Japanese particle that starts `rest`, if there is one.
fn particle_width(rest: &str) -> Option<usize> {
    if let Some(long) = LONG_PARTICLES.iter().find(|p| rest.starts_with(**p)) {
        return Some(long.len());
    }
    let first = rest.chars().next()?;
    SHORT_PARTICLES.contains(&first).then_some(first.len_utf8())
}

/// Whether the character at `end` is hiragana, i.e. a particle there is likely
/// part of a word rather than a grammatical joint.
fn follows_hiragana(text: &str, end: usize) -> bool {
    text[end..].chars().next().is_some_and(is_hiragana)
}

fn is_hiragana(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{309F}')
}

/// Start of the last kanji or katakana character that follows hiragana, which
/// is where Japanese words usually meet grammar.
fn script_split(text: &str, limit: usize) -> Option<usize> {
    let mut cut = None;
    for (i, c) in text[..limit].char_indices() {
        if !is_kanji_or_katakana(c) {
            continue;
        }
        if text[..i].chars().next_back().is_some_and(is_hiragana) && !in_tag(text, i) {
            cut = Some(i);
        }
    }
    cut
}

fn is_kanji_or_katakana(c: char) -> bool {
    matches!(
        c,
        '\u{30A0}'..='\u{30FF}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
    )
}

/// A cut at `limit`, pushed forward to the next whitespace boundary when it
/// would break a URL token, an ASCII word or a number in half. The resulting
/// chunk may exceed `max_units`, because a broken token would be worse.
fn hard_split(text: &str, limit: usize) -> usize {
    let mut end = limit;
    while end < text.len() && !cut_allowed(text, end) {
        match text[end..].find(char::is_whitespace) {
            Some(offset) => end += offset,
            None => return text.len(),
        }
    }
    end
}

/// Whether `end` is a safe cut point: not inside a URL, not inside a run of
/// ASCII alphanumerics and not between two digits.
fn cut_allowed(text: &str, end: usize) -> bool {
    if end == 0 || end >= text.len() {
        return true;
    }
    let Some((previous_start, previous)) = text[..end].char_indices().next_back() else {
        return true;
    };
    let after = text[end..].chars().next();
    if after.is_some_and(char::is_whitespace) {
        return true;
    }
    if token_around(text, previous_start).contains("://") || token_around(text, end).contains("://")
    {
        return false;
    }
    !(previous.is_ascii_alphanumeric() && after.is_some_and(|c| c.is_ascii_alphanumeric()))
}

/// Speech weight of one character: non-ASCII counts double.
fn unit_len(c: char) -> usize {
    if c.is_ascii() { 1 } else { 2 }
}

/// Length in units where non-ASCII characters count double, matching the
/// amount of speech a character carries.
fn weighted_len(s: &str) -> usize {
    s.chars().map(unit_len).sum()
}

/// Handles `.`: ellipsis breaks a clause, a lone dot ends a sentence, and dots
/// inside decimals, versions and URLs are not boundaries at all.
fn dotted_boundary(text: &str, i: usize, threshold: usize) -> Option<usize> {
    if !dot_is_candidate(text, i) {
        return None;
    }
    let run = text[i..].chars().take_while(|c| *c == '.').count();
    let end = i + run;
    if run > 1 {
        return (weighted_len(&text[..end]) >= threshold).then_some(end);
    }
    Some(take_tail(text, end))
}

fn dot_is_candidate(text: &str, i: usize) -> bool {
    if text[..i].ends_with('.') {
        return false;
    }
    let before = text[..i].chars().next_back();
    let after = text[i + 1..].chars().next();
    if before.is_some_and(|c| c.is_ascii_digit()) || after.is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    !token_around(text, i).contains("://")
}

/// Clause markers that are not boundaries inside numbers or URLs.
fn clause_break_valid(text: &str, i: usize, c: char) -> bool {
    match c {
        ',' => !digits_around(text, i, c),
        ':' | '：' => !digits_around(text, i, c) && !token_around(text, i).contains("://"),
        _ => true,
    }
}

fn digits_around(text: &str, i: usize, c: char) -> bool {
    let before = text[..i].chars().next_back();
    let after = text[i + c.len_utf8()..].chars().next();
    before.is_some_and(|b| b.is_ascii_digit()) && after.is_some_and(|a| a.is_ascii_digit())
}

/// Consumes punctuation that belongs to the sentence that just ended.
fn take_tail(text: &str, mut end: usize) -> usize {
    while let Some(c) = text[end..].chars().next() {
        if !SENTENCE_TAIL.contains(&c) {
            break;
        }
        end += c.len_utf8();
    }
    end
}

/// The whitespace-delimited token containing byte `i`.
fn token_around(text: &str, i: usize) -> &str {
    let start = text[..i]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let end = text[i..]
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map_or(text.len(), |(at, _)| i + at);
    &text[start..end]
}

/// Strips Markdown, code fences and raw URLs so TTS does not read symbols.
pub fn sanitize_for_speech(text: &str) -> String {
    let unlinked = strip_markdown_links(text);
    let unurled = strip_urls(&unlinked);
    let flattened = flatten_lines(&unurled);
    let unmarked = strip_emphasis(&flattened);
    collapse_whitespace(&unmarked)
}

/// `[label](url)` keeps its label; anything that is not a link stays as written.
fn strip_markdown_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find(']') else {
            out.push('[');
            rest = after;
            continue;
        };
        let label = &after[..close];
        let tail = &after[close + 1..];
        let Some(link) = tail.strip_prefix('(') else {
            out.push_str(&after[..=close]);
            rest = tail;
            continue;
        };
        let Some(end) = link.find(')') else {
            out.push_str(&after[..=close]);
            rest = tail;
            continue;
        };
        out.push_str(label);
        rest = &link[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Drops bare `http://` and `https://` URLs, up to whitespace or punctuation.
fn strip_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = url_start(rest) {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '。' | '、' | '」'))
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn url_start(text: &str) -> Option<usize> {
    let http = text.find("http://");
    let https = text.find("https://");
    match (http, https) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Drops heading hashes and bullet markers, and joins the lines with spaces.
fn flatten_lines(text: &str) -> String {
    text.lines()
        .map(strip_line_prefix)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_line_prefix(line: &str) -> &str {
    let trimmed = line.trim();
    let unhashed = trimmed.trim_start_matches('#');
    if unhashed.len() < trimmed.len() {
        return unhashed.trim_start();
    }
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .map_or(trimmed, str::trim_start)
}

fn strip_emphasis(text: &str) -> String {
    let unpaired = text.replace("**", "").replace("__", "").replace("~~", "");
    unpaired.replace('`', "")
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_tag_is_never_cut_in_two() {
        let mut chunker = super::SpeechChunker::new();
        let mut chunks = chunker.push("ありがとうございます<whisper, very softly>またね。");
        chunks.extend(chunker.finish());
        assert_eq!(
            chunks,
            ["ありがとうございます<whisper, very softly>またね。"]
        );
        let mut chunker = super::SpeechChunker::new();
        let long = "あいうえおかきくけこさしすせそたちつてとなにぬねのはひふへほ";
        let chunks = chunker.push(&format!("{long}[laughs gently and"));
        assert!(
            chunks.iter().all(|chunk| !chunk.contains('[')),
            "{chunks:?}"
        );
    }

    use super::{FIRST_MAX_UNITS, SpeechChunker, sanitize_for_speech, weighted_len};

    /// Japanese particles a fallback cut is allowed to follow.
    const PARTICLES: &[char] = &['は', 'が', 'を', 'に', 'で', 'と', 'も', 'へ', 'や', 'の'];

    fn collect(chunker: &mut SpeechChunker, deltas: &[&str]) -> Vec<String> {
        let mut chunks = Vec::new();
        for delta in deltas {
            chunks.extend(chunker.push(delta));
        }
        chunks
    }

    /// The rest of `text` after `first`, sanitized the way `finish` does it.
    fn first_suffix(text: &str, first: &str) -> String {
        sanitize_for_speech(&text[first.len()..])
    }

    #[test]
    fn first_clause_waits_for_enough_weight() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(chunker.push("はい、"), Vec::<String>::new());
        assert!(!chunker.has_emitted());
        assert_eq!(chunker.push("わかりました。"), ["はい、わかりました。"]);
        assert!(chunker.has_emitted());
    }

    #[test]
    fn first_clause_cuts_a_clause_of_eight_characters() {
        let mut chunker = SpeechChunker::new();
        // Eight Japanese characters are enough to speak the first clause.
        assert_eq!(chunker.push("本当にそうですね、"), ["本当にそうですね、"]);
        assert_eq!(chunker.finish(), None);
    }

    #[test]
    fn first_clause_hands_back_a_whole_sentence_early() {
        let mut chunker = SpeechChunker::new();
        // The only clause marker is too short to cut on, so the sentence
        // boundary ends the chunk instead of waiting for the turn to end.
        assert_eq!(
            chunker.push("なるほど、それは確かに面白いですね。"),
            ["なるほど、それは確かに面白いですね。"]
        );
        assert_eq!(chunker.finish(), None);
    }

    #[test]
    fn first_clause_splits_on_sentence_end_immediately() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(chunker.push("あ。"), ["あ。"]);
    }

    #[test]
    fn steady_state_waits_for_sentence_end_on_short_clauses() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(
            chunker.push("これは最初の文です。"),
            ["これは最初の文です。"]
        );
        assert_eq!(chunker.push("短い、節、です。"), ["短い、節、です。"]);
    }

    #[test]
    fn steady_state_splits_very_long_clauses() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(chunker.push("最初の文です。"), ["最初の文です。"]);
        let long = "あ".repeat(32);
        assert_eq!(
            chunker.push(&format!("{long}、つづき。")),
            [format!("{long}、"), "つづき。".to_string(),]
        );
    }

    #[test]
    fn decimals_and_thousands_separators_are_not_boundaries() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(
            chunker.push("円周率は 3.14 です。"),
            ["円周率は 3.14 です。"]
        );
        assert_eq!(
            chunker.push("合計は 1,000 円です。"),
            ["合計は 1,000 円です。"]
        );
    }

    #[test]
    fn timestamps_and_urls_are_not_clause_boundaries() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(
            chunker.push("12:30 に会いましょう。"),
            ["12:30 に会いましょう。"]
        );
        assert_eq!(
            chunker.push("詳細は https://example.com/a.b を見てください。"),
            ["詳細は を見てください。"]
        );
    }

    #[test]
    fn ellipsis_waits_instead_of_splitting_each_dot() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(
            chunker.push("そうですね...ちょっと待ってください。"),
            ["そうですね...ちょっと待ってください。"]
        );
    }

    #[test]
    fn trailing_brackets_stay_with_their_sentence() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(
            chunker.push("「行きます。」あとで。"),
            ["「行きます。」", "あとで。"]
        );
    }

    #[test]
    fn markdown_is_stripped_before_speaking() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(chunker.push("**重要** な点です。"), ["重要 な点です。"]);
        assert_eq!(chunker.push("## 見出し"), Vec::<String>::new());
        assert_eq!(chunker.finish(), Some("見出し".to_string()));
    }

    #[test]
    fn markdown_links_keep_their_label() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(
            chunker.push("詳しくは [ドキュメント](https://example.com) を参照してください。"),
            ["詳しくは ドキュメント を参照してください。"]
        );
    }

    #[test]
    fn fenced_code_is_skipped_across_deltas() {
        let mut chunker = SpeechChunker::new();
        let chunks = collect(
            &mut chunker,
            &[
                "これは説明です。\n``",
                "`rust\nlet x = 1;\n``",
                "`\n終わりです。",
            ],
        );
        assert_eq!(chunks, ["これは説明です。", "終わりです。"]);
        assert_eq!(chunker.finish(), None);
    }

    #[test]
    fn code_only_stream_produces_nothing() {
        let mut chunker = SpeechChunker::new();
        let chunks = collect(&mut chunker, &["```\n", "code();\n", "```"]);
        assert_eq!(chunks, Vec::<String>::new());
        assert_eq!(chunker.finish(), None);
        assert!(!chunker.has_emitted());
    }

    #[test]
    fn streaming_char_by_char_keeps_order() {
        let mut chunker = SpeechChunker::new();
        let text = "一つ目です。二つ目です。";
        let deltas: Vec<String> = text.chars().map(String::from).collect();
        let refs: Vec<&str> = deltas.iter().map(String::as_str).collect();
        let chunks = collect(&mut chunker, &refs);
        assert_eq!(chunks, ["一つ目です。", "二つ目です。"]);
    }

    #[test]
    fn finish_flushes_and_reset_returns_to_first_clause() {
        let mut chunker = SpeechChunker::new();
        assert_eq!(chunker.push("まだ話し"), Vec::<String>::new());
        assert_eq!(chunker.finish(), Some("まだ話し".to_string()));
        assert!(chunker.has_emitted());
        assert_eq!(chunker.finish(), None);
        chunker.reset();
        assert!(!chunker.has_emitted());
        assert_eq!(chunker.push("はい、"), Vec::<String>::new());
        assert_eq!(chunker.finish(), Some("はい、".to_string()));
    }

    #[test]
    fn long_japanese_text_without_punctuation_opens_the_first_chunk_early() {
        let mut chunker = SpeechChunker::new();
        let text =
            "私はそのとき急に思い出したので急いで家まで帰ったけど誰もいなかったから待つことにした";
        let chunks = collect(&mut chunker, &[text]);
        assert_eq!(
            chunks.len(),
            1,
            "the first chunk must not wait for finish()"
        );
        let first = &chunks[0];
        // The fallback keeps the first chunk short and cuts after a particle.
        assert!(weighted_len(first) <= FIRST_MAX_UNITS, "{first}");
        assert!(text.starts_with(first.as_str()), "{first}");
        let last = first.chars().next_back().expect("non-empty chunk");
        assert!(PARTICLES.contains(&last), "cut after {last} in {first}");
        assert_eq!(chunker.finish(), Some(first_suffix(text, first)));
    }

    #[test]
    fn long_english_text_without_punctuation_cuts_at_whitespace() {
        let mut chunker = SpeechChunker::new();
        let text = "the quick brown fox jumps over the lazy dog again and again";
        let chunks = collect(&mut chunker, &[text]);
        let first = chunks.first().expect("a chunk before the turn ends");
        assert!(weighted_len(first) <= FIRST_MAX_UNITS, "{first}");
        // Whole words only: the chunk is a prefix that stops at a word break.
        assert!(text.starts_with(first.as_str()), "{first}");
        assert!(text[first.len()..].starts_with(' '), "{first}");
        assert_eq!(chunker.finish(), Some(first_suffix(text, first)));
    }

    #[test]
    fn a_long_url_is_never_split_in_the_middle() {
        let mut chunker = SpeechChunker::new();
        let url = format!("https://example.com/{}", "a".repeat(200));
        let text = format!("{url} リンクです");
        let chunks = collect(&mut chunker, &[text.as_str()]);
        // The whole URL token is dropped by sanitizing; a mid-token cut would
        // leave a run of `a` behind and be spoken.
        assert_eq!(chunks, Vec::<String>::new());
        assert_eq!(chunker.finish(), Some("リンクです".to_string()));
    }

    #[test]
    fn a_long_digit_run_is_never_split() {
        let mut chunker = SpeechChunker::new();
        let digits = "1234567890".repeat(6);
        let text = format!("番号は{digits} の番号です");
        let chunks = collect(&mut chunker, &[text.as_str()]);
        let first = chunks.first().expect("a chunk before the turn ends");
        assert!(first.contains(&digits), "{first}");
        assert_eq!(chunker.finish(), Some("の番号です".to_string()));
    }

    #[test]
    fn sanitize_removes_emphasis_bullets_and_code() {
        assert_eq!(
            sanitize_for_speech("## 見出し\n- 項目\n* 別\n~~取消~~ と `コード` と __強調__"),
            "見出し 項目 別 取消 と コード と 強調"
        );
    }

    #[test]
    fn sanitize_drops_urls_and_unspeakable_text() {
        assert_eq!(sanitize_for_speech("https://example.com"), "");
        assert_eq!(sanitize_for_speech("   \n  "), "");
        assert_eq!(
            sanitize_for_speech("[ラベル](https://example.com/a) です"),
            "ラベル です"
        );
        assert_eq!(
            sanitize_for_speech("(https://example.com) を見て"),
            "() を見て"
        );
    }
}
