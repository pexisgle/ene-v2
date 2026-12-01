use std::ops::Range;

/// The byte range of a single nonempty match, counting overlapping occurrences.
pub fn unique_edit_range(text: &str, old: &str) -> Option<Range<usize>> {
    if old.is_empty() {
        return None;
    }
    let start = text.find(old)?;
    (text.rfind(old) == Some(start)).then_some(start..start + old.len())
}

#[cfg(test)]
mod tests {
    use super::unique_edit_range;

    #[test]
    fn edits_require_one_nonempty_match_including_overlaps() {
        assert_eq!(unique_edit_range("アイウ", "イ"), Some(3..6));
        for (text, old) in [
            ("aaa", "aa"),
            ("あああ", "ああ"),
            ("aa", "a"),
            ("a", "b"),
            ("", ""),
        ] {
            assert_eq!(unique_edit_range(text, old), None);
        }
    }
}
