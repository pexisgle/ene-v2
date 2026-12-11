//! Semantic turn completeness for streaming voice transcripts.
//!
//! While a companion transcribes speech incrementally, the host decides whether
//! the text so far already reads as a finished turn. This module holds only the
//! rule set: no state, no IO, and no allocation beyond one lowercased word.

use core::cmp::Ordering;

/// Whether a transcript ending reads as a finished turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnCompleteness {
    /// The speaker finished the clause or made a request.
    Complete,
    /// The speaker is mid-clause and will most likely keep talking.
    Incomplete,
    /// Nothing points either way.
    Neutral,
}

/// Closing quotes and brackets that may trail the real ending.
const TRAILING_CLOSERS: &[char] = &['」', '』', '）', ')', '"', '\''];

/// Endings that leave the clause open on their own.
const INCOMPLETE_MARKERS: &[&str] = &["、", ",", "…", "・", "ー", "〜", "~", ":", "："];

/// Japanese fillers, conjunctive forms and trailing particles.
///
/// Longest first, so a suffix such as `"けれども"` is never masked by `"も"`.
const INCOMPLETE_JA_SUFFIXES: &[&str] = &[
    "っていうか",
    "というか",
    "けれども",
    "あのね",
    "ええと",
    "えーと",
    "えっと",
    "うーん",
    "けれど",
    "だけど",
    "なんか",
    "ながら",
    "だから",
    "あの",
    "その",
    "まあ",
    "けど",
    "から",
    "ので",
    "のに",
    "たり",
    "って",
    "て",
    "で",
    "が",
    "を",
    "に",
    "は",
    "も",
    "と",
    "や",
    "の",
    "へ",
];

/// Last words that leave an English clause open.
const INCOMPLETE_EN_WORDS: &[&str] = &[
    "and", "or", "but", "so", "because", "if", "when", "while", "that", "which", "to", "of", "in",
    "on", "at", "for", "with", "the", "a", "an", "uh", "um", "like",
];

/// Japanese sentence endings, greetings and request forms.
///
/// Checked before the single-character particle suffixes so a greeting such as
/// `"こんにちは"` never reads as the trailing particle `"は"`.
const COMPLETE_JA_SUFFIXES: &[&str] = &[
    "ありがとうございます",
    "おはようございます",
    "お願いします",
    "ありがとう",
    "おはよう",
    "こんにちは",
    "こんばんは",
    "おやすみ",
    "お願い",
    "ください",
    "でしょう",
    "ですね",
    "ですよ",
    "ますね",
    "ますよ",
    "ですか",
    "ますか",
    "だよね",
    "でした",
    "ました",
    "ません",
    "です",
    "ます",
    "だよ",
    "だね",
    "だな",
    "かな",
    "かも",
    "じゃん",
    "よね",
    "わかった",
    "了解",
    "オッケー",
    "教えて",
    "調べて",
    "やって",
    "作って",
    "見せて",
    "開いて",
    "閉じて",
    "止めて",
    "手伝って",
    "聞いて",
    "読んで",
    "書いて",
    "確認して",
    "実行して",
    "説明して",
    "検索して",
    "直して",
    "はい",
    "いいえ",
    "うん",
    "よ",
    "ね",
    "ぞ",
    "ぜ",
    "さ",
    "わ",
];

/// Standalone English confirmations that finish a turn.
const COMPLETE_EN_WORDS: &[&str] = &["ok", "okay", "yes", "no"];

/// Sentence-ending punctuation.
const COMPLETE_PUNCTUATION: &[char] = &['。', '！', '？', '.', '!', '?'];

/// Shortest total length for a `"…して"` request form to count as complete.
const STEM_REQUEST_CHARS: usize = 4;

/// Weight of a `"…して"` request form: longer than the trailing particle `"て"`.
const STEM_REQUEST_SCORE: usize = 3;

/// Bracket pairs that wrap noise and music tags such as `"[雑音]"`,
/// `"(無音)"` or `"（拍手）"`.
const NOISE_TAG_PAIRS: &[(char, char)] = &[
    ('(', ')'),
    ('（', '）'),
    ('[', ']'),
    ('【', '】'),
    ('<', '>'),
];

/// Whether a transcript contains anything worth acting on.
///
/// Bracketed noise/music tags and `♪` markers never carry actionable content,
/// so a segment that is only `"[雑音]"`, `"♪"` or bare punctuation is not
/// actionable, while short backchannels like `"うん"` or `"OK"` are, and real
/// speech keeps its meaning even with a tag attached (`"ありがとう（笑）"`).
pub fn is_actionable_transcript(text: &str) -> bool {
    strip_noise_tags(text).chars().any(char::is_alphanumeric)
}

/// Drops bracketed noise/music tags and `♪` markers from `text`.
fn strip_noise_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut closer: Option<char> = None;
    for c in text.trim().chars() {
        match closer {
            // Inside a tag: keep nothing until its closing bracket arrives.
            Some(close) if c != close => {}
            Some(_) => closer = None,
            None if NOISE_TAG_PAIRS.iter().any(|&(open, _)| open == c) => {
                closer = NOISE_TAG_PAIRS
                    .iter()
                    .find_map(|&(open, close)| (open == c).then_some(close));
            }
            // `♪` opens a music tag that runs to the next `♪`, so a bare
            // marker or a full `♪...♪` wrap contributes nothing.
            None if c == '♪' => closer = Some('♪'),
            None => out.push(c),
        }
    }
    out
}

/// Classifies the ending of `text`.
pub fn assess_turn_completeness(text: &str) -> TurnCompleteness {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return TurnCompleteness::Neutral;
    }
    let core = trim_closers(trimmed);
    if core.is_empty() {
        return TurnCompleteness::Neutral;
    }
    classify(core)
}

/// Drops trailing quotes/brackets so `"」"` never hides the punctuation before it.
fn trim_closers(text: &str) -> &str {
    text.trim_end_matches(|c: char| TRAILING_CLOSERS.contains(&c))
        .trim_end()
}

/// Hesitation, mid-clause particles and dangling English connectors win over a
/// complete reading: committing early on `"明日の天気だけど"` cuts speech off.
///
/// Both rule sets are matched as suffixes and the longer match wins, so the
/// greeting `"こんにちは"` beats the trailing particle `"は"` while the filler
/// `"あのね"` beats the sentence ending `"ね"`.
fn classify(core: &str) -> TurnCompleteness {
    if ends_with_ellipsis(core) || ends_with_marker(core) {
        return TurnCompleteness::Incomplete;
    }
    match complete_score(core).cmp(&incomplete_score(core)) {
        Ordering::Greater => TurnCompleteness::Complete,
        Ordering::Less => TurnCompleteness::Incomplete,
        Ordering::Equal => TurnCompleteness::Neutral,
    }
}

/// How strongly the ending reads as finished; the longest match wins.
fn complete_score(core: &str) -> usize {
    if core
        .chars()
        .next_back()
        .is_some_and(|last| COMPLETE_PUNCTUATION.contains(&last))
    {
        return usize::MAX;
    }
    let suffixes = longest_suffix(core, COMPLETE_JA_SUFFIXES);
    let request = if ends_with_stem_request(core) {
        STEM_REQUEST_SCORE
    } else {
        0
    };
    suffixes
        .max(request)
        .max(last_word_score(core, COMPLETE_EN_WORDS))
}

/// How strongly the ending reads as unfinished.
fn incomplete_score(core: &str) -> usize {
    longest_suffix(core, INCOMPLETE_JA_SUFFIXES).max(last_word_score(core, INCOMPLETE_EN_WORDS))
}

fn longest_suffix(core: &str, suffixes: &[&str]) -> usize {
    suffixes
        .iter()
        .filter(|suffix| core.ends_with(*suffix))
        .map(|suffix| suffix.chars().count())
        .max()
        .unwrap_or(0)
}

fn ends_with_ellipsis(core: &str) -> bool {
    core.ends_with("..") || core.ends_with('…')
}

fn ends_with_marker(core: &str) -> bool {
    INCOMPLETE_MARKERS
        .iter()
        .any(|marker| core.ends_with(marker))
}

/// `"検索して"` asks for something; a bare `"買って"` does not.
fn ends_with_stem_request(core: &str) -> bool {
    core.ends_with("して") && core.chars().count() >= STEM_REQUEST_CHARS
}

/// Whether the last word, ignoring punctuation and case, is one of `words`.
fn last_word_score(core: &str, words: &[&str]) -> usize {
    let Some(last) = core.split_whitespace().next_back() else {
        return 0;
    };
    let letters: String = last.chars().filter(char::is_ascii_alphabetic).collect();
    let word = letters.to_ascii_lowercase();
    if words.contains(&word.as_str()) {
        word.chars().count()
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::{TurnCompleteness, assess_turn_completeness, is_actionable_transcript};

    fn assert_complete(text: &str) {
        assert_eq!(
            assess_turn_completeness(text),
            TurnCompleteness::Complete,
            "{text:?} should be complete"
        );
    }

    fn assert_incomplete(text: &str) {
        assert_eq!(
            assess_turn_completeness(text),
            TurnCompleteness::Incomplete,
            "{text:?} should be incomplete"
        );
    }

    fn assert_neutral(text: &str) {
        assert_eq!(
            assess_turn_completeness(text),
            TurnCompleteness::Neutral,
            "{text:?} should be neutral"
        );
    }

    #[test]
    fn empty_input_is_neutral() {
        assert_neutral("");
        assert_neutral("   ");
        assert_neutral("\n\t ");
        assert_neutral("」");
    }

    #[test]
    fn japanese_sentences_ending_in_punctuation_are_complete() {
        assert_complete("明日の天気を教えてください。");
        assert_complete("それは面白い！");
        assert_complete("本当にそうですか？");
        assert_complete("今日はいい天気ですね。」");
    }

    #[test]
    fn polite_and_casual_endings_are_complete() {
        assert_complete("行きます");
        assert_complete("きれいでした");
        assert_complete("もう食べました");
        assert_complete("それはいいですね");
        assert_complete("そうだよね");
        assert_complete("そうかな");
        assert_complete("やるじゃん");
    }

    #[test]
    fn greetings_are_complete() {
        assert_complete("ありがとう");
        assert_complete("ありがとうございます");
        assert_complete("おはよう");
        assert_complete("おはようございます");
        assert_complete("こんにちは");
        assert_complete("こんばんは");
        assert_complete("おやすみ");
        assert_complete("はい");
        assert_complete("いいえ");
        assert_complete("了解");
        assert_complete("ok");
        assert_complete("それは OK.");
    }

    #[test]
    fn polite_requests_are_complete() {
        assert_complete("じゃあ、それでお願いします");
        assert_complete("明日の予定を教えて");
        assert_complete("これでいいですか");
        assert_complete("ちょっと待ってください");
    }

    #[test]
    fn ja_stem_requests_are_complete() {
        assert_complete("検索して");
        assert_complete("説明して");
        assert_complete("確認して");
        assert_complete("実行して");
        assert_complete("直して");
    }

    #[test]
    fn ja_hesitation_and_trailing_particles_are_incomplete() {
        assert_incomplete("えーと");
        assert_incomplete("ええと");
        assert_incomplete("あの");
        assert_incomplete("あのね");
        assert_incomplete("うーん");
        assert_incomplete("なんか");
        assert_incomplete("というか");
        assert_incomplete("明日の天気だけど");
        assert_incomplete("行ったけど");
        assert_incomplete("時間がないから");
        assert_incomplete("そうなので");
        assert_incomplete("昨日買って");
        assert_incomplete("それを買って");
        assert_incomplete("走って");
        assert_incomplete("こんにちは、あの");
        assert_incomplete("これは");
        assert_incomplete("東京の");
    }

    #[test]
    fn ja_clause_markers_are_incomplete() {
        assert_incomplete("それは、");
        assert_incomplete("待って…");
        assert_incomplete("ええと・");
        assert_incomplete("長いー");
        assert_incomplete("ここから〜");
        assert_incomplete("つまり:");
        assert_incomplete("つまり：");
    }

    #[test]
    fn english_connectors_are_incomplete() {
        assert_incomplete("I was going to the");
        assert_incomplete("we should ask and");
        assert_incomplete("I think that");
        assert_incomplete("let me check the");
        assert_incomplete("uh");
        assert_incomplete("Um");
        assert_incomplete("like");
    }

    #[test]
    fn english_sentences_ending_in_punctuation_are_complete() {
        assert_complete("Sounds good.");
        assert_complete("Really?");
        assert_complete("Nice!");
        assert_complete("It is 3.14 wide.");
    }

    #[test]
    fn ellipsis_is_incomplete() {
        assert_incomplete("そうですね...");
        assert_incomplete("そうですね…");
        assert_incomplete("Hmm...");
        assert_incomplete("Hmm..");
    }

    #[test]
    fn plain_words_and_numbers_are_neutral() {
        assert_neutral("東京");
        assert_neutral("hello");
        assert_neutral("3.14");
        assert_neutral("今日の天気");
        assert_neutral("あした");
        assert_neutral("It is fine");
    }

    #[test]
    fn noise_and_music_tags_are_not_actionable() {
        assert!(!is_actionable_transcript("[雑音]"));
        assert!(!is_actionable_transcript("(無音)"));
        assert!(!is_actionable_transcript("（拍手）"));
        assert!(!is_actionable_transcript("<音楽>"));
        assert!(!is_actionable_transcript("【BGM】"));
        assert!(!is_actionable_transcript("♪"));
        assert!(!is_actionable_transcript("♪音楽♪"));
        assert!(!is_actionable_transcript("（（雑音））"));
    }

    #[test]
    fn bare_punctuation_and_empty_input_are_not_actionable() {
        assert!(!is_actionable_transcript(""));
        assert!(!is_actionable_transcript("   "));
        assert!(!is_actionable_transcript("..."));
        assert!(!is_actionable_transcript("。"));
        assert!(!is_actionable_transcript("、"));
        assert!(!is_actionable_transcript("？"));
        assert!(!is_actionable_transcript("！"));
    }

    #[test]
    fn short_backchannels_are_actionable() {
        assert!(is_actionable_transcript("うん"));
        assert!(is_actionable_transcript("はい"));
        assert!(is_actionable_transcript("え？"));
        assert!(is_actionable_transcript("あ"));
        assert!(is_actionable_transcript("OK"));
        assert!(is_actionable_transcript("  うん  "));
        assert!(is_actionable_transcript("ありがとう（笑）"));
    }

    #[test]
    fn tags_never_hide_or_create_actionable_content() {
        assert!(!is_actionable_transcript("（笑）"));
        assert!(is_actionable_transcript("わかった（雑音あり）"));
        assert!(!is_actionable_transcript("（（雑音））"));
    }
}
