//! Fitting text to the room a caller has for it.

/// The first `limit` characters of `text`, or all of it when it is shorter.
///
/// Characters rather than bytes, so a memory or a tool output written in
/// Japanese is never cut inside one.
pub fn truncate(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((offset, _)) => &text[..offset],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_counts_characters_not_utf8_bytes() {
        assert_eq!(truncate("あいうえお", 2), "あい");
        assert_eq!(truncate("あいうえお", 0), "");
        assert_eq!(truncate("あいうえお", 99), "あいうえお");
        assert_eq!(truncate("abcdef", 3), "abc");
    }
}
