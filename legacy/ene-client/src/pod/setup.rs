//! What is missing before a companion can talk, and where to set it up.

use crate::{settings, ui::icons::Icon};
use gpui::{
    AnyElement, App, IntoElement as _, ParentElement as _, Styled as _,
    base::StyledExt as _,
    component::{ActiveTheme as _, Sizable as _, button::Button},
    div,
};
use settings::Page;

/// Shown while the host does not answer.
pub(super) fn unreachable(ever_connected: bool, cx: &App) -> AnyElement {
    let (title, detail) = if ever_connected {
        (
            "ホストとの接続が切れました",
            "ホストの起動と接続先を確認してください。自動で再接続します。",
        )
    } else {
        (
            "ホストへ接続しています",
            "ホストが応答すると、自動で会話画面に切り替わります。",
        )
    };
    missing(title, detail, &[("ホスト接続を開く", Page::Host)], cx)
}

/// Shown for a companion without a model to talk with.
pub(super) fn speechless(cx: &App) -> AnyElement {
    missing(
        "対話モデルを選んでください",
        "この PC で動くモデルをダウンロードするか、モデルの提供元を登録して選びます。会話の内容は、選んだモデルの提供元に送られます。作業や記憶の整理も、別に決めるまで同じモデルが担当します。",
        &[
            ("モデルを選ぶ", Page::Models),
            ("提供元を登録", Page::Providers),
        ],
        cx,
    )
}

/// What is missing, and the pages of the settings where it is put right.
fn missing(
    title: &'static str,
    detail: &'static str,
    pages: &[(&'static str, Page)],
    cx: &App,
) -> AnyElement {
    let open = pages.iter().map(|&(label, page)| {
        Button::new(label)
            .small()
            .icon(Icon::Settings)
            .label(label)
            .on_click(move |_, _, cx| settings::open(page, cx))
    });
    div()
        .v_flex()
        .gap_2()
        .child(div().text_sm().font_bold().child(title))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(detail),
        )
        .child(div().h_flex().gap_2().children(open))
        .into_any_element()
}
