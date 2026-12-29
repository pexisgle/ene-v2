//! The tokenization every search index and every search query shares.
//!
//! SQLite's `unicode61` tokenizer keeps a whole run of Japanese characters in
//! one token, so a one- or two-character query would never match. Indexed text
//! and queries therefore both pass through this character tokenizer: each CJK
//! character becomes a unigram, each adjacent pair a bigram, and an ASCII word
//! stays one lowercased token. `unicode61` then only has to split the tokens
//! apart, which it does at the spaces left between them.

/// The CJK characters tokenized into unigrams and bigrams: hiragana and
/// katakana, halfwidth katakana, and CJK unified ideographs with their
/// extension A.
fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{FF66}'..='\u{FF9F}'
    )
}

/// Whether `c` continues an ASCII word: letters, digits and `_`.
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// One run of characters of the same kind, as it appears in the text.
enum Run {
    /// An ASCII alphanumeric run, already lowercased.
    Word(String),
    /// A run of adjacent CJK characters, in order.
    Cjk(Vec<char>),
}

/// Splits `text` into the word and CJK runs both tokenizers work over.
/// Everything else (punctuation, spaces, symbols) separates runs and is
/// dropped, since it carries no word to search for.
fn runs(text: &str) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut word = String::new();
    let mut cjk: Vec<char> = Vec::new();
    for c in text.chars() {
        if is_word(c) {
            push_cjk(&mut cjk, &mut runs);
            word.push(c.to_ascii_lowercase());
        } else if is_cjk(c) {
            push_word(&mut word, &mut runs);
            cjk.push(c);
        } else {
            push_word(&mut word, &mut runs);
            push_cjk(&mut cjk, &mut runs);
        }
    }
    push_word(&mut word, &mut runs);
    push_cjk(&mut cjk, &mut runs);
    runs
}

/// Closes the word run being collected, when it holds anything.
fn push_word(word: &mut String, runs: &mut Vec<Run>) {
    if !word.is_empty() {
        runs.push(Run::Word(std::mem::take(word)));
    }
}

/// Closes the CJK run being collected, when it holds anything.
fn push_cjk(cjk: &mut Vec<char>, runs: &mut Vec<Run>) {
    if !cjk.is_empty() {
        runs.push(Run::Cjk(std::mem::take(cjk)));
    }
}

/// Column-separated tokens stored in FTS5 (`unigrams` and `bigrams`) so
/// 1-character queries hit `unigrams` and 2+-character CJK runs perform
/// order-sensitive phrase matching over `bigrams`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedTokens {
    /// Every CJK character as a unigram and every lowercased ASCII word.
    pub unigrams: String,
    /// Adjacent CJK character pairs in order and every lowercased ASCII word.
    pub bigrams: String,
}

/// Tokenizes `text` into separate `unigrams` and `bigrams` columns.
#[must_use]
pub fn tokenize_columns(text: &str) -> IndexedTokens {
    let mut unigrams: Vec<String> = Vec::new();
    let mut bigrams_col: Vec<String> = Vec::new();
    for run in runs(text) {
        match run {
            Run::Word(word) => {
                unigrams.push(word.clone());
                bigrams_col.push(word);
            }
            Run::Cjk(chars) => {
                unigrams.extend(chars.iter().map(char::to_string));
                bigrams_col.extend(bigrams(&chars));
            }
        }
    }
    IndexedTokens {
        unigrams: unigrams.join(" "),
        bigrams: bigrams_col.join(" "),
    }
}

/// The FTS5 query matching what [`tokenize_columns`] stored, or `None` when
/// the query holds no searchable character.
///
/// An ASCII word queries `unigrams:"word"`. A single CJK character queries
/// `unigrams:"猫"`. Longer CJK runs become an order-sensitive phrase match on
/// `bigrams` (e.g. `"東京駅"` -> `bigrams:"東京 京駅"`), so separated tokens
/// like `"東京"` + `"北京駅"` do not produce false positives.
#[must_use]
pub fn tokenize_for_query(query: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for run in runs(query) {
        match run {
            Run::Word(word) => parts.push(format!("unigrams:{}", quoted(&word))),
            Run::Cjk(chars) if chars.len() == 1 => {
                parts.push(format!("unigrams:{}", quoted(&chars[0].to_string())));
            }
            Run::Cjk(chars) => {
                let phrase = bigrams(&chars).join(" ");
                parts.push(format!("bigrams:{}", quoted(&phrase)));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" AND "))
    }
}

/// Every adjacent pair of `chars`, as strings.
fn bigrams(chars: &[char]) -> Vec<String> {
    chars.windows(2).map(|pair| pair.iter().collect()).collect()
}

/// One FTS5 string that matches its token exactly, with any quote doubled so
/// the phrase stays well formed.
fn quoted(token: &str) -> String {
    format!("\"{}\"", token.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_japanese_run_splits_into_unigrams_and_bigrams() {
        let tokens = tokenize_columns("猫の予定");
        assert_eq!(tokens.unigrams, "猫 の 予 定");
        assert_eq!(tokens.bigrams, "猫の の予 予定");

        let station = tokenize_columns("東京駅");
        assert_eq!(station.unigrams, "東 京 駅");
        assert_eq!(station.bigrams, "東京 京駅");
    }

    #[test]
    fn ascii_words_are_lowercased_and_kept_whole() {
        let tokens = tokenize_columns("gpt_4o and Rust");
        assert_eq!(tokens.unigrams, "gpt_4o and rust");
        assert_eq!(tokens.bigrams, "gpt_4o and rust");

        let mixed = tokenize_columns("2024年");
        assert_eq!(mixed.unigrams, "2024 年");
        assert_eq!(mixed.bigrams, "2024");
    }

    #[test]
    fn runs_are_separated_by_punctuation_and_spaces() {
        let tokens = tokenize_columns("東京、駅へ。");
        assert_eq!(tokens.unigrams, "東 京 駅 へ");
        assert_eq!(tokens.bigrams, "東京 駅へ");

        let empty = tokenize_columns("!!!");
        assert_eq!(empty.unigrams, "");
        assert_eq!(empty.bigrams, "");
    }

    #[test]
    fn a_query_uses_unigrams_for_short_tokens_and_phrases_for_cjk_runs() {
        assert_eq!(
            tokenize_for_query("Rust").as_deref(),
            Some("unigrams:\"rust\"")
        );
        assert_eq!(tokenize_for_query("猫").as_deref(), Some("unigrams:\"猫\""));
        assert_eq!(
            tokenize_for_query("予定").as_deref(),
            Some("bigrams:\"予定\"")
        );
        assert_eq!(
            tokenize_for_query("東京駅").as_deref(),
            Some("bigrams:\"東京 京駅\"")
        );
        assert_eq!(
            tokenize_for_query("猫の予定").as_deref(),
            Some("bigrams:\"猫の の予 予定\"")
        );
        assert_eq!(
            tokenize_for_query("Rust 予定").as_deref(),
            Some("unigrams:\"rust\" AND bigrams:\"予定\"")
        );
        assert_eq!(tokenize_for_query(""), None);
        assert_eq!(tokenize_for_query(" 、。"), None);
    }

    #[test]
    fn a_quote_only_separates_the_words_around_it() {
        assert_eq!(
            tokenize_for_query("say\"hi").as_deref(),
            Some("unigrams:\"say\" AND unigrams:\"hi\"")
        );
        assert_eq!(quoted("a\"b"), "\"a\"\"b\"");
    }
}
