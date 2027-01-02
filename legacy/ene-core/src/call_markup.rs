//! A tool call a model wrote out as words instead of making one.
//!
//! A gateway that serves a model trained on call tokens sometimes lets the
//! markup through as ordinary text. Read as an answer it becomes the report of
//! work that never happened, so the reply holding it is recognised and asked
//! again.

use lazy_regex::regex;

/// Whether `text` holds a tool call the model wrote as words instead of
/// calling the tool.
///
/// Only the shapes a leaked call takes count: a reply that opens with the tag of
/// a call, the tokens DeepSeek's models are trained on, or the `DSML` tags its
/// gateway leaks, whichever bars and spacing it writes around their names. A
/// reply that merely mentions `DSML` or such a tag answers as it stands.
pub fn holds_call(text: &str) -> bool {
    regex!(
        r"(?xi)
        ^\s* < (?: tool_calls? > | tool\ name= )
        | <｜tool▁calls?▁(?:begin|end)｜>
        | </? [｜|│▁\s]* DSML [｜|│▁\s]*
          (?: invoke | parameter | calls | tool_calls | function | arguments | result )"
    )
    .is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` with `|` for each fullwidth bar and `^` for the separator a
    /// tokenizer writes between the words of a token: neither is
    /// distinguishable in a source file.
    fn written(text: &str) -> String {
        text.replace('|', "\u{FF5C}").replace('^', "\u{2581}")
    }

    /// A whole call as a model wrote it: two bars on each side of the name and
    /// a space before each tag.
    fn leaked_call() -> String {
        written(concat!(
            "<||DSML|| calls>\n",
            "<||DSML|| invoke name=\"device__plugin_computer-use_get_window_state\">\n",
            "<||DSML|| parameter name=\"pid\" string=\"false\">28444</||DSML|| parameter>\n",
            "</||DSML|| invoke>\n",
            "</||DSML|| calls>",
        ))
    }

    /// A call written as words is recognised in every shape the gateway's
    /// models write it, so the turn asks for the call it meant instead of
    /// ending on the markup.
    #[test]
    fn a_tool_call_written_as_words_is_recognised() {
        assert!(holds_call(&leaked_call()));
        // The opening tag spelled in code points, so the characters of the
        // fixture are proven.
        assert!(leaked_call().starts_with("<\u{FF5C}\u{FF5C}DSML\u{FF5C}\u{FF5C} calls>"));
        // The variants: one bar on each side, the separator some copies keep,
        // the closing tag alone, and a tag whose name has no bar after it.
        for variant in [
            "<|DSML| calls>",
            "<|^DSML^| calls>",
            "<||^DSML|| calls>",
            "<|^DSML^|invoke name=\"click\" string=\"true\">x</|^DSML^|invoke>",
            "</|^DSML^| invoke>",
            "<||^DSML^|parameter name=\"keys\">[\"ctrl\",\"n\"]",
            "<^DSML^invoke name=\"click\">x</invoke>",
        ] {
            assert!(holds_call(&written(variant)), "{variant} is a leaked call");
        }
        // The tokens DeepSeek's older models write in place of a call.
        for token in [
            "<|tool^calls^begin|>",
            "<|tool^calls^end|>",
            "<|tool^call^begin|>",
            "<|tool^call^end|>",
        ] {
            assert!(holds_call(&written(token)), "{token} is a leaked call");
        }
        // A call rendered as a plain tag is the reply from its first word
        // whether or not the name is spelled in another case.
        for text in [
            "<tool_calls>\n{\"name\": \"device__work_ls\"}\n</tool_calls>",
            "  \n\t<tool_calls>\n</tool_calls>",
            "<tool_call>",
            "<TOOL_CALLS>",
            "<tool name=\"device__work_ls\">\n{\"path\": \".\"}\n</tool>",
            "\n<ToOl NaMe=\"device__work_ls\">",
        ] {
            assert!(holds_call(text), "{text} is a leaked call");
        }
    }

    /// A reply that only talks about DSML, or that happens to hold a bar or the
    /// marker, is an answer: reading it as a leak would throw away what the
    /// model meant to say.
    #[test]
    fn ordinary_words_are_not_a_leaked_call() {
        for text in [
            written("DSML is how this gateway spells a tool call."),
            written("The DSML markup and the ^DSML marker are one family."),
            written("The log line mentions DSML and nothing else."),
            written("I could not reach the window; shall I try again?"),
            written("a | b, and < < , and 12345"),
            written("DSML| is a marker, |DSML too"),
            written("|DSML>invoke"),
            written("<DSML> says which format this is."),
            written("|DSML| invoke is what the markup calls it."),
            // A reply that mentions an opening tag in the middle of a sentence
            // is talking about it, not making a call with it.
            written("I left the call as <tool_calls> by mistake; shall I try again?"),
            written("The note reads: answer plainly, never <tool name=\"x\">."),
            written("書式は <tool_call> です。"),
        ] {
            assert!(!holds_call(&text), "{text} is ordinary words");
        }
    }
}
