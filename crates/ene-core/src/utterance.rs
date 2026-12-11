//! Rules that judge what a speaker said, without state or IO.

/// Bracket pairs that wrap noise and music tags such as `"[雑音]"`,
/// `"(無音)"` or `"（拍手）"`.
const NOISE_TAG_PAIRS: &[(char, char)] = &[
    ('(', ')'),
    ('（', '）'),
    ('[', ']'),
    ('【', '】'),
    ('<', '>'),
];

/// Words that only acknowledge the speaker, compared after symbols and
/// long-vowel marks are removed and the text is lowercased.
const BACKCHANNELS: &[&str] = &[
    "うん",
    "うむ",
    "ふむ",
    "ふん",
    "ふうん",
    "へえ",
    "へぇ",
    "ほう",
    "ほお",
    "はい",
    "ええ",
    "ああ",
    "あ",
    "お",
    "おお",
    "なるほど",
    "そうか",
    "そっか",
    "そうだね",
    "そうなんだ",
    "そうですね",
    "たしかに",
    "確かに",
    "mhm",
    "mm",
    "uhhuh",
    "yeah",
    "yes",
    "ok",
    "okay",
    "right",
    "isee",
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

/// Whether a transcript is only noise or backchannels such as `"うん、なるほど"`,
/// which let a companion that is speaking carry on.
pub fn is_backchannel(text: &str) -> bool {
    let words: Vec<char> = strip_noise_tags(text)
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() && !matches!(c, 'ー' | '〜'))
        .collect();
    let mut reachable = vec![false; words.len() + 1];
    reachable[0] = true;
    for start in 0..words.len() {
        if !reachable[start] {
            continue;
        }
        for word in BACKCHANNELS {
            let word: Vec<char> = word.chars().collect();
            if words[start..].starts_with(&word) {
                reachable[start + word.len()] = true;
            }
        }
    }
    reachable[words.len()]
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

#[cfg(test)]
mod tests {
    use super::{is_actionable_transcript, is_backchannel};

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
