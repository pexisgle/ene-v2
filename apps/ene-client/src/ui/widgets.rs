//! Reusable Strawberry Milk Capsule controls: pill buttons, orbs, switches,
//! status tags and window drag handles.
//!
//! Every tone is defined here once so a `Tone::Danger` denial and a
//! `Tone::Primary` approval can never drift into looking alike.

use crate::ui::icons::{Icon, icon};
use crate::ui::theme::Theme;
use crate::window::Window as AppWindow;
use gpui::component::Disableable as _;
use gpui::component::Sizable as _;
use gpui::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui::component::input::InputState;
use gpui::component::switch::Switch;
use gpui::component::tag::Tag;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, ElementId, Entity, Hsla, IntoElement, RenderOnce, SharedString,
    Window, div, px,
};
#[cfg(not(windows))]
use gpui::{MouseButton, MouseDownEvent};

/// Semantic tone for capsule buttons and status tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Primary,
    Soft,
    Mint,
    Ghost,
    Danger,
}

impl Tone {
    /// Fill, ink and optional border for this tone.
    ///
    /// `Danger` stays a soft pastel wash (`#ffe9ee` fill, `#9e1c3e` ink,
    /// translucent rose border) so a denial reads as a quiet refusal next to the
    /// solid berry approval button instead of as a second primary action.
    fn colors(self, enabled: bool, theme: &Theme) -> (Hsla, Hsla, Option<Hsla>) {
        if !enabled {
            return (theme.bg_blush, theme.ink_placeholder, Some(theme.border));
        }
        match self {
            Self::Primary => (theme.accent, theme.accent_fg, None),
            Self::Soft => (theme.accent_soft, theme.accent_soft_fg, Some(theme.border)),
            Self::Mint => (theme.mint_soft, theme.mint_fg, None),
            Self::Ghost => (theme.bg_surface, theme.ink_muted, Some(theme.border)),
            Self::Danger => (
                theme.danger_soft,
                theme.danger_fg,
                Some(theme.danger.alpha(0.35)),
            ),
        }
    }

    fn hover(self, bg: Hsla, theme: &Theme) -> Hsla {
        match self {
            Self::Primary => theme.accent_hover,
            Self::Ghost => theme.bg_blush,
            _ => bg.alpha(0.84),
        }
    }
}

/// Visual state and optional leading icon for [`pill_button`].
#[derive(Clone, Debug)]
pub(crate) struct ButtonStyle {
    focus: Option<gpui::FocusHandle>,
    leading: Option<Icon>,
    tone: Tone,
    enabled: bool,
}

impl ButtonStyle {
    pub(crate) const fn new(tone: Tone) -> Self {
        Self {
            focus: None,
            leading: None,
            tone,
            enabled: true,
        }
    }

    pub(crate) fn track_focus(mut self, focus: &gpui::FocusHandle) -> Self {
        self.focus = Some(focus.clone());
        self
    }

    pub(crate) const fn icon(mut self, leading: Icon) -> Self {
        self.leading = Some(leading);
        self
    }

    pub(crate) const fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

impl From<Tone> for ButtonStyle {
    fn from(tone: Tone) -> Self {
        Self::new(tone)
    }
}

/// Tactile capsule button with an optional leading SVG icon.
pub(crate) fn pill_button<F>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    style: impl Into<ButtonStyle>,
    theme: &Theme,
    on_press: F,
) -> AnyElement
where
    F: Fn(&mut Window, &mut App) + 'static,
{
    let style = style.into();
    let label = label.into();
    let (bg, fg, border) = style.tone.colors(style.enabled, theme);
    ThemedButton {
        button: Button::new(id)
            .rounded(px(999.))
            .h_auto()
            .px(px(14.))
            .py(px(6.))
            .text_xs()
            .font_weight(gpui::FontWeight::BOLD)
            .gap(px(6.))
            .accessibility_label(label.clone())
            .when_some(style.focus.as_ref(), |button, focus| {
                button.track_focus(focus)
            })
            .when_some(style.leading, |button, kind| {
                button.child(icon(kind, 13., fg))
            })
            .child(label)
            .disabled(!style.enabled)
            .on_click(move |_, window, cx| on_press(window, cx)),
        bg,
        fg,
        border,
        hover: style.tone.hover(bg, theme),
        shadow: Vec::new(),
    }
    .into_any_element()
}

/// Progressive-disclosure line with an SVG chevron.
pub(crate) fn disclosure_row<F>(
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
    Button::new(id)
        .text()
        .h_auto()
        .px_0()
        .py(px(6.))
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.ink_muted)
        .aria_expanded(open)
        .accessibility_label(label.clone())
        .on_click(move |_, window, cx| on_toggle(window, cx))
        .child(icon(chevron, 14., theme.ink_muted))
        .child(label)
        .into_any_element()
}

/// Detached circular orb used next to the floating capsule dock.
pub(crate) fn menu_orb(active: bool, theme: &Theme) -> AnyElement {
    let (bg, fg, border) = if active {
        (theme.accent, theme.accent_fg, theme.accent)
    } else {
        (theme.bg_surface, theme.ink_muted, theme.border_float)
    };
    let hover = if active {
        theme.accent_hover
    } else {
        theme.bg_blush
    };
    ThemedButton {
        button: Button::new("pod-menu")
            .size(px(40.))
            .rounded(px(20.))
            .p_0()
            .aria_expanded(active)
            .accessibility_label("対話メニュー")
            .tooltip("対話メニュー")
            .child(icon(Icon::Ellipsis, 16., fg)),
        bg,
        fg,
        border: Some(border),
        hover,
        shadow: theme.float_shadow(),
    }
    .into_any_element()
}

/// Configuration for [`circle_icon_button`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CircleButtonStyle {
    icon: Icon,
    label: &'static str,
    button_size: f32,
    icon_size: f32,
    tone: Tone,
    enabled: bool,
}

impl CircleButtonStyle {
    pub(crate) const fn new(
        icon: Icon,
        label: &'static str,
        button_size: f32,
        icon_size: f32,
    ) -> Self {
        Self {
            icon,
            label,
            button_size,
            icon_size,
            tone: Tone::Ghost,
            enabled: true,
        }
    }

    pub(crate) const fn tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }

    pub(crate) const fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// Compact circular icon button inside a capsule or a row.
pub(crate) fn circle_icon_button<F>(
    id: impl Into<ElementId>,
    style: CircleButtonStyle,
    theme: &Theme,
    on_press: F,
) -> AnyElement
where
    F: Fn(&mut Window, &mut App) + 'static,
{
    let (bg, fg, border) = style.tone.colors(style.enabled, theme);
    ThemedButton {
        button: Button::new(id)
            .size(px(style.button_size))
            .accessibility_label(style.label)
            .tooltip(style.label)
            .disabled(!style.enabled)
            .rounded(px(style.button_size / 2.))
            .p_0()
            .child(icon(style.icon, style.icon_size, fg))
            .on_click(move |_, window, cx| on_press(window, cx)),
        bg,
        fg,
        border,
        hover: style.tone.hover(bg, theme),
        shadow: Vec::new(),
    }
    .into_any_element()
}

/// Plump animated capsule switch painted in the mint accent.
///
/// The peel-and-settle animation belongs to the component, so toggles look
/// alive everywhere they replace the old `有効` / `無効` buttons.
pub(crate) fn toggle_switch<F>(
    id: impl Into<ElementId>,
    checked: bool,
    enabled: bool,
    theme: &Theme,
    on_toggle: F,
) -> AnyElement
where
    F: Fn(&mut Window, &mut App) + 'static,
{
    Switch::new(id)
        .large()
        .color(theme.mint)
        .checked(checked)
        .disabled(!enabled)
        .on_change(move |_, window, cx| on_toggle(window, cx))
        .into_any_element()
}

/// Semantic state a [`status_pill`] reports.
///
/// A pill that reports state picks a tone, so the pastel vocabulary stays in
/// one place; only badges with their own palette call `status_pill` directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusTone {
    /// Working, connected or otherwise fine.
    Ok,
    /// Waiting for the user or for a fetch that has not landed.
    Neutral,
    /// Present but incomplete, e.g. no candidate to connect to.
    Warn,
    /// Failed, e.g. a device or authentication error.
    Danger,
    /// Inactive, with a muted live dot.
    Idle,
}

impl StatusTone {
    /// Live dot, fill and ink for this tone.
    fn colors(self, theme: &Theme) -> (Option<Hsla>, Hsla, Hsla) {
        match self {
            Self::Ok => (Some(theme.mint), theme.mint_soft, theme.mint_fg),
            Self::Neutral => (None, theme.bg_blush, theme.ink_muted),
            Self::Warn => (Some(theme.amber), theme.amber_soft, theme.amber_fg),
            Self::Danger => (Some(theme.danger), theme.danger_soft, theme.danger_fg),
            Self::Idle => (Some(theme.ink_placeholder), theme.bg_blush, theme.ink_muted),
        }
    }

    /// The status pill for this tone.
    pub(crate) fn pill(self, label: impl Into<SharedString>, theme: &Theme) -> AnyElement {
        let (dot, bg, fg) = self.colors(theme);
        status_pill(label, dot, bg, fg)
    }
}

/// Status pill with an optional live dot indicator.
pub(crate) fn status_pill(
    label: impl Into<SharedString>,
    dot: Option<Hsla>,
    bg: Hsla,
    fg: Hsla,
) -> AnyElement {
    Tag::custom(bg, fg, gpui::transparent_black())
        .rounded_full()
        .flex_none()
        .gap(px(5.))
        .font_weight(gpui::FontWeight::BOLD)
        .when_some(dot, |tag, color| {
            tag.child(div().size(px(6.)).rounded_full().bg(color))
        })
        .child(label.into())
        .into_any_element()
}

/// Marks a container as a draggable window handle across platforms.
///
/// Windows uses `WindowControlArea::Drag` in `WM_NCHITTEST`, while the Wayland
/// and X11 backends leave `on_hit_test_window_control` empty and expect an
/// explicit `window.start_window_move()` on left mouse-down. A double click on
/// the handle zooms when `double_click_zoom` is set.
pub(crate) fn window_drag_area(div: gpui::Div, double_click_zoom: bool) -> gpui::Div {
    let div = div.window_control_area(gpui::WindowControlArea::Drag);
    #[cfg(not(windows))]
    let div = div.on_mouse_down(
        MouseButton::Left,
        move |event: &MouseDownEvent, window: &mut Window, _cx: &mut gpui::App| {
            if double_click_zoom && event.click_count == 2 {
                window.zoom_window();
            } else {
                window.start_window_move();
            }
        },
    );
    #[cfg(windows)]
    let _discarded = double_click_zoom;
    div
}

/// Turns an entity mutation into a plain element-level callback without
/// touching the entity while it renders.
pub(crate) fn deferred<F>(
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

/// Reads a masked input, hands its plain text back once, and clears the field
/// so a credential never survives the press that consumed it.
pub(crate) fn take_secret(
    secret: &Entity<InputState>,
    window: &mut Window,
    cx: &mut App,
) -> Option<String> {
    let value = secret.read(cx).unmask_value().to_string();
    if value.is_empty() {
        return None;
    }
    secret.update(cx, |input, cx| input.set_value("", window, cx));
    Some(value)
}

#[derive(IntoElement)]
struct ThemedButton {
    button: Button,
    bg: Hsla,
    fg: Hsla,
    hover: Hsla,
    border: Option<Hsla>,
    shadow: Vec<gpui::BoxShadow>,
}

impl RenderOnce for ThemedButton {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        self.button
            .custom(
                ButtonCustomVariant::new(cx)
                    .color(self.bg)
                    .foreground(self.fg)
                    .hover(self.hover)
                    .active(self.hover.alpha(0.88)),
            )
            .bg(self.bg)
            .text_color(self.fg)
            .when_some(self.border, |button, color| {
                button.border_1().border_color(color)
            })
            .when(!self.shadow.is_empty(), |button| button.shadow(self.shadow))
    }
}
