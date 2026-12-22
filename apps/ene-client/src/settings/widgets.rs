//! Window chrome and row furniture shared by every `設定 — ene` chapter.
//!
//! The studio keeps one visual vocabulary: a 38px Strawberry-Milk titlebar, a
//! 164px milk sidebar with berry pills, cards with a single hairline border,
//! and inline expansion fences so a row's editor never floats away from it.

pub(super) use crate::ui::widgets::{deferred, disclosure_row};
use crate::ui::{
    icons::{Icon, icon},
    theme::Theme,
    widgets::{
        ButtonStyle, CircleButtonStyle, Tone, circle_icon_button, pill_button, window_drag_area,
    },
};
use crate::window::Window as AppWindow;
use gpui::base::StyledExt as _;
use gpui::{
    AnyElement, App, Context, ElementId, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};

use super::Chapter;
use gpui::component::{Sizable as _, alert::Alert};

pub(super) fn field_error(message: &'static str) -> Alert {
    let theme = Theme::strawberry_milk();
    Alert::error("field-error", message)
        .small()
        .bg(theme.danger_soft)
        .text_color(theme.danger_fg)
        .border_color(theme.danger.alpha(0.35))
}

/// A list of independent choices with native checkbox keyboard behaviour.
///
/// The list grows to fit every entry instead of scrolling inside a fixed
/// height: the settings page itself scrolls, so no entry hides behind an inner
/// scrollbar that is easy to miss.
pub(super) fn checklist(id: &'static str) -> impl gpui::ParentElement + IntoElement {
    div().w_full().v_flex().gap(px(2.)).id(id)
}

pub(super) fn checkbox(
    id: String,
    label: String,
    checked: bool,
    select: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    gpui::component::checkbox::Checkbox::new(id)
        .label(label)
        .checked(checked)
        .w_full()
        .flex_none()
        .py(px(5.))
        .on_click(move |_, window, cx| select(window, cx))
}

/// One card: surface fill, hairline border and the surface radius.
pub(super) fn card(theme: &Theme) -> gpui::Div {
    div()
        .w_full()
        .bg(theme.bg_surface)
        .border_1()
        .border_color(theme.border)
        .rounded(px(14.))
        .v_flex()
}

/// Small muted text under a title or a control.
pub(super) fn muted(text: impl Into<SharedString>, theme: &Theme) -> gpui::Div {
    div()
        .w_full()
        .text_xs()
        .text_color(theme.ink_muted)
        .child(text.into())
}

/// The small bold caption over a control.
pub(super) fn caption(text: impl Into<SharedString>, theme: &Theme) -> gpui::Div {
    div()
        .text_xs()
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(theme.ink_muted)
        .child(text.into())
}

/// The bold title of a card, a row or a section.
pub(super) fn title(text: impl Into<SharedString>, theme: &Theme) -> gpui::Div {
    div()
        .text_sm()
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(theme.ink)
        .child(text.into())
}

/// A row with a label on the left and one control on the right.
pub(super) fn row(left: impl IntoElement, right: impl IntoElement) -> gpui::Div {
    div()
        .w_full()
        .h_flex()
        .justify_between()
        .gap(px(10.))
        .child(left)
        .child(right)
}

/// [`row`] fenced off from the row above by a hairline.
pub(super) fn fenced_row(
    left: impl IntoElement,
    right: impl IntoElement,
    theme: &Theme,
) -> gpui::Div {
    row(left, right)
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(12.))
}

/// Chapter title and one-line explanation at the top of a chapter body.
pub(super) fn chapter_header(
    heading: &'static str,
    subtitle: &'static str,
    theme: &Theme,
) -> gpui::Div {
    div()
        .w_full()
        .v_flex()
        .gap(px(4.))
        .child(title(heading, theme).text_size(px(22.)))
        .child(div().text_xs().text_color(theme.ink_muted).child(subtitle))
}

/// Section heading above a card, optionally with trailing controls.
pub(super) fn section_heading(
    heading: &'static str,
    trailing: Option<AnyElement>,
    theme: &Theme,
) -> gpui::Div {
    div()
        .w_full()
        .h_flex()
        .justify_between()
        .gap(px(10.))
        .child(title(heading, theme).text_size(px(16.)))
        .when_some(trailing, gpui::ParentElement::child)
}

/// Labelled form field: a muted bold caption over the control.
pub(crate) fn labeled_field(
    label: impl Into<gpui::SharedString>,
    field: impl IntoElement,
    theme: &Theme,
) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .v_flex()
        .gap(px(4.))
        .child(caption(label, theme))
        .child(field)
        .into_any_element()
}

/// A settings row: title, optional status pill and one trailing control.
pub(super) fn row_frame(
    top_border: bool,
    heading: &'static str,
    status: Option<AnyElement>,
    control: AnyElement,
    theme: &Theme,
) -> AnyElement {
    row(
        div()
            .h_flex()
            .gap(px(10.))
            .child(title(heading, theme))
            .when_some(status, gpui::ParentElement::child),
        control,
    )
    .when(top_border, |this| {
        this.border_t_1().border_color(theme.border)
    })
    .px(px(16.))
    .py(px(14.))
    .into_any_element()
}

/// The inset strip that opens under a card header without adding a second
/// bordered box.
pub(super) fn inset_section(theme: &Theme) -> gpui::Div {
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .px(px(16.))
        .py(px(14.))
        .v_flex()
        .gap(px(10.))
}

/// The hairline fence that expands a row's editor directly beneath it.
pub(super) fn expansion_fence(theme: &Theme, editor: AnyElement) -> AnyElement {
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .p(px(16.))
        .v_flex()
        .gap(px(12.))
        .child(editor)
        .into_any_element()
}

/// The 38px Strawberry-Milk titlebar with circular window controls.
pub(super) fn titlebar(theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .w_full()
        .h(px(38.))
        .bg(theme.bg_milk)
        .border_b_1()
        .border_color(theme.border_title)
        .px(px(14.))
        .h_flex()
        .justify_between()
        .gap(px(8.))
        .child(
            window_drag_area(div().flex_1().h_full().h_flex().gap(px(8.)), true)
                .child(icon(Icon::Sparkles, 14., theme.accent))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink)
                        .child("設定 — ene"),
                ),
        )
        .child(
            div()
                .flex_none()
                .h_flex()
                .gap(px(6.))
                .child(circle_icon_button(
                    "studio-win-min",
                    CircleButtonStyle::new(Icon::Minus, "最小化", 24., 12.),
                    theme,
                    |window, _| window.minimize_window(),
                ))
                .child(circle_icon_button(
                    "studio-win-max",
                    CircleButtonStyle::new(Icon::Square, "最大化／元に戻す", 24., 12.),
                    theme,
                    |window, _| window.zoom_window(),
                ))
                .child(circle_icon_button(
                    "studio-win-close",
                    CircleButtonStyle::new(Icon::Close, "設定を閉じる", 24., 12.)
                        .tone(Tone::Danger),
                    theme,
                    |window, _| window.remove_window(),
                )),
        )
        .into_any_element()
}

/// The 164px `#fadce6` rail of berry pills.
pub(super) fn sidebar(
    active: Chapter,
    theme: &Theme,
    on_pick: impl Fn(Chapter) -> Box<dyn Fn(&mut Window, &mut App) + 'static>,
) -> AnyElement {
    let pills = Chapter::ALL.into_iter().map(|chapter| {
        let selected = chapter == active;
        let press = on_pick(chapter);
        gpui::base::Button::new(SharedString::from(format!("chapter-{}", chapter.key())))
            .accessibility_label(chapter.label())
            .selected(selected)
            .w_full()
            .px(px(14.))
            .py(px(9.))
            .rounded_full()
            .border_1()
            .border_color(gpui::transparent_black())
            .focus_visible(|style| style.border_color(theme.ink))
            .h_flex()
            .justify_start()
            .gap(px(10.))
            .bg(if selected {
                theme.accent
            } else {
                gpui::transparent_black()
            })
            .when(!selected, |this| {
                this.cursor_pointer()
                    .hover(|this| this.bg(theme.bg_surface))
                    .on_click(move |_, window, cx| press(window, cx))
            })
            .child(icon(
                chapter.icon(),
                15.,
                if selected {
                    theme.accent_fg
                } else {
                    theme.ink_muted
                },
            ))
            .child(
                div()
                    .text_sm()
                    .font_weight(if selected {
                        gpui::FontWeight::BOLD
                    } else {
                        gpui::FontWeight::MEDIUM
                    })
                    .text_color(if selected { theme.accent_fg } else { theme.ink })
                    .child(chapter.label()),
            )
            .into_any_element()
    });
    div()
        .flex_none()
        .w(px(164.))
        .h_full()
        .bg(theme.bg_milk)
        .border_r_1()
        .border_color(theme.border_title)
        .p(px(12.))
        .v_flex()
        .gap(px(4.))
        .children(pills)
        .into_any_element()
}

/// A capsule button whose handler receives the pod entity, the studio window
/// and the app context, so it can both mutate settings and act on the window.
///
/// `style` carries the tone, the optional leading icon and the enabled state, so
/// the call site reads as one value; a bare [`Tone`] converts into its default
/// styling because `true` is the enabled default and no icon means none.
pub(super) fn action_button<F>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    style: impl Into<ButtonStyle>,
    cx: &Context<AppWindow>,
    press: F,
) -> AnyElement
where
    F: Fn(&mut AppWindow, &mut Window, &mut Context<AppWindow>) + 'static,
{
    pill_button(
        id,
        label,
        style.into(),
        &Theme::strawberry_milk(),
        deferred(cx, press),
    )
}

/// The same as [`deferred`] with one borrowed value handed to the handler.
pub(super) fn deferred_value<V, F>(
    cx: &Context<AppWindow>,
    run: F,
) -> impl Fn(V, &mut Window, &mut App) + 'static
where
    V: 'static,
    F: Fn(&mut AppWindow, &V, &mut Window, &mut Context<AppWindow>) + 'static,
{
    let listener = cx.listener(
        move |window: &mut AppWindow, value: &V, gpui: &mut Window, cx: &mut Context<AppWindow>| {
            run(window, value, gpui, cx);
        },
    );
    move |value: V, gpui: &mut Window, cx: &mut App| listener(&value, gpui, cx)
}
