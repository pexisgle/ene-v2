//! User-selected text files held locally until the composer is sent.

use super::*;
use std::io::Read as _;

const MAX_FILES: usize = 3;
const MAX_FILE_BYTES: u64 = 3 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Attachment {
    name: String,
    text: String,
}

pub(super) fn add(
    window: &mut Window,
    character: String,
    paths: Vec<PathBuf>,
    cx: &mut Context<Window>,
) {
    if window.companion != character {
        window.select_companion(character.clone(), cx);
    }
    let task = cx.background_spawn(async move {
        let mut rejected = paths.len() > MAX_FILES;
        let mut files = Vec::new();
        for path in paths.iter().take(MAX_FILES) {
            match read(path) {
                Ok(file) => files.push(file),
                Err(_) => rejected = true,
            }
        }
        (files, rejected)
    });
    cx.spawn(async move |this, cx| {
        let (files, rejected) = task.await;
        let _closed = this.update(cx, |window, cx| {
            let stored = window.attachments.entry(character).or_default();
            let mut rejected = rejected;
            for file in files {
                if !stored.contains(&file) && stored.len() < MAX_FILES {
                    stored.push(file);
                } else if stored.len() == MAX_FILES {
                    rejected = true;
                }
            }
            if rejected {
                window.notice =
                    "添付できるのは UTF-8 のテキストファイル 3 件までです（1 件 3 KB 以下）。"
                        .into();
            }
            cx.notify();
        });
    })
    .detach();
}

fn read(path: &std::path::Path) -> anyhow::Result<Attachment> {
    let metadata = path.symlink_metadata()?;
    anyhow::ensure!(
        metadata.is_file() && metadata.len() <= MAX_FILE_BYTES,
        "unsupported attachment"
    );
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)?;
    anyhow::ensure!(
        text.len() as u64 <= MAX_FILE_BYTES && !text.contains('\0'),
        "unsupported attachment"
    );
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file")
        .chars()
        .filter(|ch| !ch.is_control())
        .take(120)
        .collect();
    Ok(Attachment { name, text })
}

pub(super) fn for_companion(window: &Window) -> &[Attachment] {
    window
        .attachments
        .get(&window.companion)
        .map_or(&[], Vec::as_slice)
}

pub(super) fn merge(message: &str, files: &[Attachment]) -> String {
    use std::fmt::Write as _;

    let mut text = message.to_owned();
    for file in files {
        let fence = "`".repeat(
            file.text
                .split(|ch| ch != '`')
                .map(str::len)
                .max()
                .unwrap_or(0)
                .saturating_add(1)
                .max(3),
        );
        let _written = write!(
            text,
            "\n\n添付ファイル《{}》\n{fence}\n{}\n{fence}",
            file.name, file.text
        );
    }
    text
}

pub(super) fn chips(window: &Window, theme: &Theme, cx: &Context<Window>) -> Option<gpui::Div> {
    let files = for_companion(window);
    if files.is_empty() {
        return None;
    }
    let disabled = window.draft.as_ref().is_some_and(|draft| draft.sending);
    Some(
        div()
            .flex()
            .gap(px(5.))
            .children(files.iter().enumerate().map(|(index, file)| {
                let file = file.clone();
                let pod = cx.entity();
                let id = window.companion.clone();
                let name = file.name.clone();
                div()
                    .id(gpui::SharedString::from(format!("attachment-{index}")))
                    .max_w(px(128.))
                    .truncate()
                    .px(px(8.))
                    .py(px(2.))
                    .rounded_full()
                    .bg(theme.bg_surface)
                    .text_color(theme.ink)
                    .text_xs()
                    .when(!disabled, |chip| {
                        chip.cursor_pointer().on_click(move |_, _, cx| {
                            pod.update(cx, |window, cx| {
                                if let Some(files) = window.attachments.get_mut(&id) {
                                    files.retain(|item| item != &file);
                                }
                                cx.notify();
                            });
                        })
                    })
                    .child(format!("{name} ×"))
            })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attachment_cannot_close_its_own_code_fence() {
        let merged = merge(
            "確認して",
            &[Attachment {
                name: "a.md".into(),
                text: "```\n内容\n```".into(),
            }],
        );
        assert_eq!(
            merged,
            "確認して\n\n添付ファイル《a.md》\n````\n```\n内容\n```\n````"
        );
    }
}
