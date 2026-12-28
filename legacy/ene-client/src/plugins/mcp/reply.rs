//! What a companion gets of a tool's result: its text and its first picture.

use crate::network::Output;
use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ene_rpc::{OperationResult, ScreenFrame};
use ene_workspace::picture;
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::json;
use std::borrow::Cow;

/// The room the text of a result has once it is written as JSON. The rest is for
/// what surrounds it.
const TEXT_ROOM: usize = OperationResult::MAX_JSON - 1024;

/// Turns a tool result into the text and picture a companion gets.
///
/// The text is shortened line by line first, when the plugin caps how long a
/// line may be: one long value (a document's text inside a window's tree) would
/// otherwise push every row after it out of what the host keeps.
pub(super) fn reply(result: CallToolResult, max_line_chars: Option<usize>) -> Result<Output> {
    let mut text = Vec::new();
    let mut frame = None;
    for content in result.content {
        match content {
            ContentBlock::Text(part) => text.push(match max_line_chars {
                Some(cap) => shorten_lines(&part.text, cap),
                None => part.text,
            }),
            ContentBlock::Image(image) if frame.is_none() => match picture(&image.data) {
                Ok(picture) => frame = Some(picture),
                Err(error) => text.push(format!("(picture left out: {error})")),
            },
            _ => {}
        }
    }
    let mut text = text.join("\n");
    if let Some(end) = overflow(&text) {
        text.truncate(end);
        text.push_str("\n(the rest was left out)");
    }
    ensure!(result.is_error != Some(true), "the tool failed: {text}");
    Ok(Output {
        value: json!({ "text": text }),
        frame,
    })
}

/// Where `text` outgrows [`TEXT_ROOM`], if it does. JSON writes a quote or a line
/// break in two bytes and another control character in six.
fn overflow(text: &str) -> Option<usize> {
    let mut written = 0;
    text.char_indices()
        .find(|(_, character)| {
            written += match character {
                '"' | '\\' | '\n' | '\r' | '\t' => 2,
                control if control.is_ascii_control() => 6,
                other => other.len_utf8(),
            };
            written > TEXT_ROOM
        })
        .map(|(at, _)| at)
}

/// The characters kept of a shortened line's end, which is where a row of an
/// element tree writes the actions it offers.
const LINE_TAIL_CHARS: usize = 80;

/// `text` with the middle of every long line left out: its first `cap`
/// characters stay, and its last [`LINE_TAIL_CHARS`], with a marker between them
/// that says how many are missing.
///
/// Lines are split on `\n` alone, so a `\r` stays inside its line, as part of
/// it: the text of a document is one row and must not become rows of its own.
/// Counting is in characters, not bytes, so a cap falls on the same place in
/// Japanese as in ASCII.
fn shorten_lines(text: &str, cap: usize) -> String {
    let lines: Vec<_> = text.split('\n').map(|line| shorten(line, cap)).collect();
    lines.join("\n")
}

/// One line, shortened as [`shorten_lines`] describes.
fn shorten(line: &str, cap: usize) -> Cow<'_, str> {
    let kept = cap + LINE_TAIL_CHARS;
    let chars = line.chars().count();
    if chars <= kept {
        return line.into();
    }
    let head = &line[..byte_at_char(line, cap)];
    let tail = &line[byte_at_char(line, chars - LINE_TAIL_CHARS)..];
    format!("{head} …[{} chars omitted] {tail}", chars - kept).into()
}

/// The byte `line`'s `index`th character starts at, or its length when it has
/// fewer than that.
fn byte_at_char(line: &str, index: usize) -> usize {
    line.char_indices()
        .nth(index)
        .map_or(line.len(), |(at, _)| at)
}

/// A server's picture as the JPEG frame the host takes, kept at its own size
/// so positions read from it stay right.
fn picture(data: &str) -> Result<ScreenFrame> {
    let pixels = picture::decode(&STANDARD.decode(data)?)?;
    let (width, height) = pixels.dimensions();
    ensure!(
        width.max(height) <= ScreenFrame::MAX_EDGE,
        "it is larger than {} pixels",
        ScreenFrame::MAX_EDGE
    );
    Ok(ScreenFrame::new(picture::encode(&pixels)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Result<String> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(width, height).write_to(&mut bytes, image::ImageFormat::Png)?;
        Ok(STANDARD.encode(bytes.into_inner()))
    }

    #[test]
    fn a_picture_keeps_its_size_or_is_left_out() -> Result<()> {
        let frame = picture(&png(1568, 900)?)?;
        let size = image::load_from_memory(&frame.jpeg)?.to_rgb8().dimensions();
        assert_eq!(size, (1568, 900));
        assert!(frame.jpeg.starts_with(&[0xff, 0xd8]));
        assert!(picture(&png(1569, 10)?).is_err());
        assert!(picture("not a picture").is_err());
        Ok(())
    }

    #[test]
    fn a_long_text_is_cut_to_what_fits_as_json() -> Result<()> {
        let quotes = "\"".repeat(OperationResult::MAX_JSON);
        let content = vec![ContentBlock::text(quotes)];
        let answer = reply(CallToolResult::success(content), None)?;
        let sent = answer.value.to_string();
        assert!(sent.len() <= OperationResult::MAX_JSON);
        assert!(sent.contains("the rest was left out"));
        Ok(())
    }

    #[test]
    fn a_line_with_nothing_to_leave_out_stays_as_it_is() {
        // A `\r`, as documents write their own breaks with, is a part of its line.
        let fits = format!("{}\r{}\nnext", "あ".repeat(99), "い".repeat(100));
        let cap = 200 - LINE_TAIL_CHARS;
        assert_eq!(shorten_lines(&fits, cap), fits);
        assert_ne!(shorten_lines(&fits, cap - 1), fits);
    }

    #[test]
    fn a_long_row_keeps_its_head_its_end_and_what_was_left_out() {
        let row = format!(
            "- [6] Document \"テキスト\" [value=\"{}\" actions=[set_value,text,scroll]]",
            "あ".repeat(14_000)
        );
        let count = row.chars().count();
        let head: String = row.chars().take(400).collect();
        let tail: String = row.chars().skip(count - LINE_TAIL_CHARS).collect();
        let left_out = count - 400 - LINE_TAIL_CHARS;
        assert_eq!(
            shorten_lines(&format!("{row}\nnext"), 400),
            format!("{head} …[{left_out} chars omitted] {tail}\nnext")
        );
        assert!(tail.ends_with("actions=[set_value,text,scroll]]"));
    }
}
