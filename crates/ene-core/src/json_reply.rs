//! Reading the JSON a model was asked to answer with.

/// Parses the JSON body of a reply, inside the Markdown fence models keep
/// adding even when the prompt asks for JSON only.
pub(crate) fn parse<T: serde::de::DeserializeOwned>(text: &str) -> serde_json::Result<T> {
    serde_json::from_str(strip_fence(text))
}

/// Returns the JSON body of a reply, dropping an optional Markdown fence and
/// language tag whether or not the fence spans several lines or is closed.
fn strip_fence(text: &str) -> &str {
    let text = text.trim();
    let Some(body) = text.strip_prefix("```") else {
        return text;
    };
    let body = body
        .trim_start_matches(|character: char| character.is_ascii_alphabetic())
        .trim();
    body.strip_suffix("```").map_or(body, str::trim)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_crlf_and_unclosed_fences_are_unwrapped() {
        assert_eq!(strip_fence("```{\"a\":1}```"), "{\"a\":1}");
        assert_eq!(strip_fence("```json{\"a\":1}```"), "{\"a\":1}");
        assert_eq!(strip_fence("```JSON\r\n{\"a\":1}\r\n```"), "{\"a\":1}");
        assert_eq!(strip_fence("```json\n{\"a\":1}"), "{\"a\":1}");
        assert_eq!(strip_fence(" {\"a\":1} "), "{\"a\":1}");
    }
}
