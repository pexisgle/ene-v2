//! The small text files a person sends along with a message.

use super::Pod;
use crate::ui::icons::Icon;
use anyhow::Result;
use gpui::{
    AppContext as _, Context, IntoElement, ParentElement as _, Styled as _,
    base::StyledExt as _,
    component::{
        ActiveTheme as _, Sizable as _,
        button::{Button, ButtonVariants as _},
        tag::Tag,
    },
    div,
};
use std::{
    io::Read as _,
    path::{Path, PathBuf},
};

/// How many files go with one message.
const MOST: usize = 3;
/// How long one of them may be, in bytes.
const LONGEST: u64 = 3 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Attachment {
    name: String,
    text: String,
}

/// Reads a file, unless it is anything but a short text.
///
/// The length is counted while reading, as the file may change meanwhile.
fn read(path: &Path) -> Result<Attachment> {
    let file = std::fs::File::open(path)?;
    anyhow::ensure!(file.metadata()?.is_file(), "not a file");
    let mut text = String::new();
    let length = file.take(LONGEST + 1).read_to_string(&mut text)?;
    anyhow::ensure!(length as u64 <= LONGEST, "too long");
    anyhow::ensure!(!text.contains('\0'), "not a text");
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let name = name.chars().filter(|c| !c.is_control()).take(120).collect();
    Ok(Attachment { name, text })
}

/// Adds the files to a message, each in a fence that its text cannot close.
pub(super) fn enclose(mut message: String, files: &[Attachment]) -> String {
    for Attachment { name, text } in files {
        let runs = text.split(|c| c != '`').map(str::len);
        let fence = "`".repeat(runs.max().unwrap_or(0).max(2) + 1);
        message.push_str(&format!(
            "\n\n添付ファイル《{name}》\n{fence}\n{text}\n{fence}"
        ));
    }
    message
}

impl Pod {
    /// Takes the files along with the next message, as far as they can be.
    pub(super) fn attach(&self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let read = cx.background_spawn(async move {
            let files = paths.iter().take(MOST).map(|path| read(path));
            (files.collect::<Vec<_>>(), paths.len() > MOST)
        });
        cx.spawn(async move |pod, cx| {
            let (files, mut refused) = read.await;
            let _closed = pod.update(cx, |pod, cx| {
                for file in files {
                    match file {
                        Ok(file) if pod.attachments.contains(&file) => {}
                        Ok(file) if pod.attachments.len() < MOST => pod.attachments.push(file),
                        _ => refused = true,
                    }
                }
                if refused {
                    pod.say(
                        "添付できるのは UTF-8 のテキストファイル 3 件までです（1 件 3 KB 以下）。",
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The files that go with the next message, each to be taken off again.
    pub(super) fn attached(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.attachments.is_empty() {
            return None;
        }
        let files = self.attachments.iter().enumerate().map(|(index, file)| {
            let remove = Button::new(("remove", index))
                .ghost()
                .xsmall()
                .icon(Icon::Close)
                .accessibility_label(format!("{} を外す", file.name))
                .on_click(cx.listener(move |pod, _, _, cx| {
                    pod.attachments.remove(index);
                    cx.notify();
                }));
            let name = div().min_w_0().truncate().child(file.name.clone());
            let tag = Tag::secondary().rounded_full().min_w_0();
            tag.bg(cx.theme().background).child(name).child(remove)
        });
        Some(div().flex_none().h_flex().gap_1().children(files))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_cannot_close_its_own_fence() {
        let file = Attachment {
            name: "a.md".into(),
            text: "```\n内容\n```".into(),
        };
        assert_eq!(
            enclose("確認して".into(), &[file]),
            "確認して\n\n添付ファイル《a.md》\n````\n```\n内容\n```\n````"
        );
    }

    #[test]
    fn only_a_short_text_is_read() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("a.txt");
        for (content, taken) in [
            ("内容".as_bytes().to_vec(), true),
            (vec![b'a'; LONGEST as usize], true),
            (vec![b'a'; LONGEST as usize + 1], false),
            (vec![0xff, 0xfe], false),
            (b"a\0b".to_vec(), false),
        ] {
            std::fs::write(&path, &content)?;
            assert_eq!(read(&path).is_ok(), taken, "{} bytes", content.len());
        }
        assert!(read(folder.path()).is_err());
        Ok(())
    }
}
