//! Rules that judge what a speaker said, without state or IO.

use lazy_regex::regex;
use std::borrow::Cow;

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
