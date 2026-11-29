//! Window chrome and row furniture shared by every `設定 — ene` chapter.
//!
//! The studio keeps one visual vocabulary: a 38px Strawberry-Milk titlebar, a
//! 196px milk sidebar with berry pills, cards with a single hairline border,
//! and inline expansion fences so a row's editor never floats away from it.

use crate::ui::{
    icons::{Icon, icon},
    theme::Theme,
    widgets::{
        ButtonStyle, CircleButtonStyle, Tone, circle_icon_button, pill_button, window_drag_area,
    },
};
use crate::window::Window as AppWindow;
use gpui::component::button::ButtonVariants as _;
use gpui::{
    AnyElement, App, Context, ElementId, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};

/// One berry pill in the chapter rail.
pub(super) struct ChapterItem {
    pub(super) id: &'static str,
    pub(super) label: &'static str,
    pub(super) icon: Icon,
}

/// One card: surface fill, hairline border and the surface radius.
pub(super) fn card(theme: &Theme) -> gpui::Div {
    div()
        .w_full()
        .bg(theme.bg_surface)
        .border_1()
        .border_color(theme.border)
        .rounded(px(14.))
        .flex()
        .flex_col()
}

/// Chapter title and one-line explanation at the top of a chapter body.
pub(super) fn chapter_header(
    title: &'static str,
    subtitle: &'static str,
    theme: &Theme,
) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .text_size(px(22.))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink)
                .child(title),
        )
        .child(div().text_xs().text_color(theme.ink_muted).child(subtitle))
}

/// Section heading above a card, optionally with trailing controls.
pub(super) fn section_heading(
    title: &'static str,
    trailing: Option<AnyElement>,
    theme: &Theme,
) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .child(
            div()
                .text_size(px(16.))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink)
                .child(title),
        )
        .when_some(trailing, gpui::ParentElement::child)
}

/// Labelled form field: a muted bold caption over the control.
pub(super) fn labeled_field(
    label: &'static str,
    field: impl IntoElement,
    theme: &Theme,
) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.ink_muted)
                .child(label),
        )
        .child(field)
        .into_any_element()
}

/// A settings row: title, optional status pill and one trailing control.
pub(super) fn row_frame(
    top_border: bool,
    title: &'static str,
    status: Option<AnyElement>,
    control: AnyElement,
    theme: &Theme,
) -> AnyElement {
    div()
        .w_full()
        .when(top_border, |this| {
            this.border_t_1().border_color(theme.border)
        })
        .px(px(16.))
        .py(px(14.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(theme.ink)
                        .child(title),
                )
                .when_some(status, gpui::ParentElement::child),
        )
        .child(control)
        .into_any_element()
}

/// Progressive-disclosure line with an SVG chevron.
pub(super) fn disclosure_row<F>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    open: bool,
    theme: &Theme,
    on_toggle: F,
) -> AnyElement
where
    F: Fn(&mut Window, &mut App) + 'static,
{
    let chevron = if open {
        Icon::ChevronDown
    } else {
        Icon::ChevronRight
    };
    let label = label.into();
    gpui::component::button::Button::new(id)
        .text()
        .h_auto()
        .px_0()
        .py(px(6.))
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.ink_muted)
        .accessibility_label(label.clone())
        .on_click(move |_, window, cx| on_toggle(window, cx))
        .child(icon(chevron, 14., theme.ink_muted))
        .child(label)
        .into_any_element()
}

/// A masked field with the eye toggle the design system pairs it with.
///
/// The button swaps between [`Icon::Eye`] and [`Icon::EyeOff`], so the state is
/// readable without relying on the dots alone.
pub(super) fn secret_field(
    id: impl Into<ElementId>,
    label: &'static str,
    control: AnyElement,
    revealed: bool,
    theme: &Theme,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let eye = if revealed { Icon::EyeOff } else { Icon::Eye };
    labeled_field(
        label,
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .child(div().flex_1().min_w_0().child(control))
            .child(circle_icon_button(
                id,
                CircleButtonStyle::new(eye, 28., 14.),
                theme,
                on_toggle,
            )),
        theme,
    )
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
        .flex()
        .flex_col()
        .gap(px(10.))
}

/// The hairline fence that expands a row's editor directly beneath it.
pub(super) fn expansion_fence(theme: &Theme, editor: AnyElement) -> AnyElement {
    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border)
        .p(px(16.))
        .flex()
        .flex_col()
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
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            window_drag_area(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.)),
                true,
            )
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
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(circle_icon_button(
                    "studio-win-min",
                    CircleButtonStyle::new(Icon::Minimize, 24., 12.),
                    theme,
                    |window, _| window.minimize_window(),
                ))
                .child(circle_icon_button(
                    "studio-win-max",
                    CircleButtonStyle::new(Icon::Maximize, 24., 12.),
                    theme,
                    |window, _| window.zoom_window(),
                ))
                .child(circle_icon_button(
                    "studio-win-close",
                    CircleButtonStyle::new(Icon::Close, 24., 12.).tone(Tone::Danger),
                    theme,
                    |window, _| window.remove_window(),
                )),
        )
        .into_any_element()
}

/// The 196px `#fadce6` rail of berry pills.
pub(super) fn sidebar(
    items: &[ChapterItem],
    active: &'static str,
    theme: &Theme,
    on_pick: impl Fn(&'static str) -> Box<dyn Fn(&mut Window, &mut App) + 'static>,
) -> AnyElement {
    let pills = items.iter().map(|item| {
        let selected = item.id == active;
        let press = on_pick(item.id);
        div()
            .id(SharedString::from(format!("chapter-{}", item.id)))
            .w_full()
            .px(px(14.))
            .py(px(9.))
            .rounded_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.))
            .cursor_pointer()
            .bg(if selected {
                theme.accent
            } else {
                gpui::transparent_black()
            })
            .when(!selected, |this| {
                this.hover(|this| this.bg(theme.bg_surface))
            })
            .on_click(move |_, window, cx| press(window, cx))
            .child(icon(
                item.icon,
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
                    .child(item.label),
            )
            .into_any_element()
    });
    div()
        .flex_none()
        .w(px(196.))
        .h_full()
        .bg(theme.bg_milk)
        .border_r_1()
        .border_color(theme.border_title)
        .p(px(12.))
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .px(px(12.))
                .pt(px(4.))
                .pb(px(10.))
                .text_xs()
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme.accent_soft_fg)
                .child("ene 設定"),
        )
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

/// Turns an entity mutation into a plain element-level callback without
/// touching the entity while it renders.
pub(super) fn deferred<F>(
    cx: &Context<AppWindow>,
    run: F,
) -> impl Fn(&mut Window, &mut App) + 'static
where
    F: Fn(&mut AppWindow, &mut Window, &mut Context<AppWindow>) + 'static,
{
    let listener = cx.listener(
        move |window: &mut AppWindow, _: &(), gpui: &mut Window, cx: &mut Context<AppWindow>| {
            run(window, gpui, cx);
        },
    );
    move |gpui: &mut Window, cx: &mut App| listener(&(), gpui, cx)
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
