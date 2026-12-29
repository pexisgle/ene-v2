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

/// The text of one index entry: every token of the text, space separated, for
/// an FTS5 table that only splits tokens apart.
///
/// `"猫の予定"` becomes `"猫 の 予 定 猫の の予 予定"`.
#[must_use]
pub fn tokenize_for_index(text: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    for run in runs(text) {
        match run {
            Run::Word(word) => tokens.push(word),
            Run::Cjk(chars) => {
                tokens.extend(chars.iter().map(char::to_string));
                tokens.extend(bigrams(&chars));
            }
        }
    }
    tokens.join(" ")
}

/// The FTS5 query matching what [`tokenize_for_index`] stored, or `None` when
/// the query holds no searchable character.
///
/// An ASCII word is one quoted token. A single CJK character is its quoted
/// unigram, so one-character queries match. Longer CJK runs are the quoted
/// adjacent bigrams joined with `AND`, so `"東京駅"` asks for `"東京"` and
/// `"京駅"` together while `"予定"` stays one precise token.
#[must_use]
pub fn tokenize_for_query(query: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for run in runs(query) {
        match run {
            Run::Word(word) => parts.push(quoted(&word)),
            Run::Cjk(chars) if chars.len() == 1 => parts.push(quoted(&chars[0].to_string())),
            Run::Cjk(chars) => parts.extend(bigrams(&chars).into_iter().map(|pair| quoted(&pair))),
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
    fn a_japanese_run_becomes_unigrams_then_bigrams() {
        assert_eq!(tokenize_for_index("猫の予定"), "猫 の 予 定 猫の の予 予定");
        assert_eq!(tokenize_for_index("予定"), "予 定 予定");
        assert_eq!(tokenize_for_index("東京駅"), "東 京 駅 東京 京駅");
    }

    #[test]
    fn ascii_words_are_lowercased_and_kept_whole() {
        assert_eq!(tokenize_for_index("Rust"), "rust");
        assert_eq!(tokenize_for_index("gpt_4o and Rust"), "gpt_4o and rust");
        assert_eq!(tokenize_for_index("2024年"), "2024 年");
    }

    #[test]
    fn runs_are_separated_by_punctuation_and_spaces() {
        assert_eq!(tokenize_for_index("東京、駅へ。"), "東 京 東京 駅 へ 駅へ");
        assert_eq!(tokenize_for_index("猫 の 予定"), "猫 の 予 定 予定");
        assert_eq!(tokenize_for_index("!!!"), "");
        assert_eq!(tokenize_for_index(""), "");
    }

    #[test]
    fn a_query_quotes_words_and_pairs_them() {
        assert_eq!(tokenize_for_query("Rust").as_deref(), Some("\"rust\""));
        assert_eq!(tokenize_for_query("猫").as_deref(), Some("\"猫\""));
        assert_eq!(tokenize_for_query("予定").as_deref(), Some("\"予定\""));
        assert_eq!(
            tokenize_for_query("東京駅").as_deref(),
            Some("\"東京\" AND \"京駅\"")
        );
        assert_eq!(
            tokenize_for_query("猫の予定").as_deref(),
            Some("\"猫の\" AND \"の予\" AND \"予定\"")
        );
        assert_eq!(
            tokenize_for_query("Rust 予定").as_deref(),
            Some("\"rust\" AND \"予定\"")
        );
        assert_eq!(tokenize_for_query(""), None);
        assert_eq!(tokenize_for_query(" 、。"), None);
    }

    #[test]
    fn a_quote_only_separates_the_words_around_it() {
        assert_eq!(
            tokenize_for_query("say\"hi").as_deref(),
            Some("\"say\" AND \"hi\"")
        );
        assert_eq!(quoted("a\"b"), "\"a\"\"b\"");
    }
}
