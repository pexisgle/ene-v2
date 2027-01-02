//! How every window of this desktop looks.

pub(crate) mod dropdown;
pub(crate) mod icons;

use anyhow::Result;
pub(crate) use gpui::component::tag::TagVariant;
use gpui::{
    App, IntoElement, ParentElement as _, SharedString, Styled as _, Window,
    component::{
        button::{Button, ButtonVariants as _},
        tag::Tag,
        theme::Theme,
    },
};
use icons::Icon;

/// Dresses the components in ene's own colours and words.
pub(crate) fn init(cx: &mut App) -> Result<()> {
    gpui::init(cx);
    gpui::component::set_locale("ja");
    let theme = serde_json::from_str(include_str!("ui/theme.json"))?;
    Theme::update(cx, |current| current.apply_config(&std::rc::Rc::new(theme)));
    Ok(())
}

/// How something stands, in a word.
pub(crate) fn pill(tone: TagVariant, word: impl IntoElement) -> Tag {
    let tag = Tag::new().with_variant(tone).outline();
    tag.rounded_full().flex_none().child(word)
}

/// A button that opens a menu. The menu opens by the press itself, and assistive
/// tools press only what takes clicks.
pub(crate) fn opener(id: impl Into<SharedString>) -> Button {
    Button::new(id.into()).ghost().on_click(|_, _, _| {})
}

/// The title of something that opens when it is pressed, and whether it is open.
/// It starts closed, and stays as it was left for as long as it is drawn.
pub(crate) fn folded(
    id: impl Into<SharedString>,
    title: &'static str,
    window: &mut Window,
    cx: &mut App,
) -> (Button, bool) {
    let id = id.into();
    let state = window.use_keyed_state(id.clone(), cx, |_, _| false);
    let open = *state.read(cx);
    let arrow = if open {
        Icon::ChevronDown
    } else {
        Icon::ChevronRight
    };
    let title = Button::new(id)
        .icon(arrow)
        .label(title)
        .aria_expanded(open)
        .on_click(move |_, _, cx| {
            state.update(cx, |open, cx| {
                *open = !*open;
                cx.notify();
            });
        });
    (title, open)
}
