//! Searchable dropdown picker for LLM models, VOICEVOX speakers and TTS voices.
//!
//! The trigger mirrors the selected label; opening it reveals a filter input and
//! a compact scrollable list capped at 220px, so a hundred speakers no longer
//! turn the chapter into a wall of chips.

use crate::ui::{
    icons::{Icon, icon},
    theme::Theme,
};
use gpui::component::button::{Button, ButtonVariants as _};
use gpui::component::input::{Input, InputState};
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use std::rc::Rc;

/// Tallest list the panel ever draws.
const LIST_HEIGHT: f32 = 220.;

/// One selectable row: the value written back and the label the user reads.
#[derive(Clone)]
pub(in crate::settings) struct Choice {
    pub(in crate::settings) value: String,
    pub(in crate::settings) label: String,
    pub(in crate::settings) detail: Option<String>,
}

impl Choice {
    pub(in crate::settings) fn plain(value: String) -> Self {
        Self {
            label: value.clone(),
            value,
            detail: None,
        }
    }

    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || self.label.to_lowercase().contains(query)
            || self.value.to_lowercase().contains(query)
            || self
                .detail
                .as_deref()
                .is_some_and(|detail| detail.to_lowercase().contains(query))
    }
}

/// Live filter state of one picker, owned by [`super::Settings`].
pub(in crate::settings) struct PickerState {
    filter: Entity<InputState>,
    placeholder: String,
}

impl PickerState {
    pub(in crate::settings) fn new<T: 'static>(
        window: &mut Window,
        cx: &mut Context<T>,
        placeholder: &str,
    ) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder.to_owned()));
        Self {
            filter,
            placeholder: placeholder.to_owned(),
        }
    }

    pub(in crate::settings) fn rebind<T: 'static>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<T>,
    ) {
        let placeholder = self.placeholder.clone();
        self.filter = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
    }

    pub(in crate::settings) fn clear<T: 'static>(&self, window: &mut Window, cx: &mut Context<T>) {
        self.filter
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    /// The lowercased filter text, used to prune the option list.
    pub(in crate::settings) fn query(&self, cx: &App) -> String {
        self.filter.read(cx).value().trim().to_lowercase()
    }
}

/// Everything one picker needs to draw itself.
pub(in crate::settings) struct PickerSpec<'a> {
    pub(in crate::settings) id: String,
    pub(in crate::settings) selected: &'a str,
    pub(in crate::settings) placeholder: &'static str,
    pub(in crate::settings) empty_label: &'static str,
    pub(in crate::settings) choices: &'a [Choice],
    pub(in crate::settings) query: &'a str,
    pub(in crate::settings) open: bool,
    pub(in crate::settings) enabled: bool,
}

/// Draws the trigger and, while open, the filter plus the option list.
pub(in crate::settings) fn picker<T, S>(
    spec: &PickerSpec<'_>,
    state: Option<&PickerState>,
    theme: &Theme,
    on_toggle: T,
    on_select: S,
) -> AnyElement
where
    T: Fn(&mut Window, &mut App) + 'static,
    S: Fn(String, &mut Window, &mut App) + 'static,
{
    let selected = spec.choices.iter().find(|row| row.value == spec.selected);
    let label = selected.map(|row| row.label.clone());
    let fg = if spec.enabled && label.is_some() {
        theme.ink
    } else {
        theme.ink_placeholder
    };
    let trigger = Button::new(SharedString::from(format!("{}-trigger", spec.id)))
        .ghost()
        .w_full()
        .min_w_0()
        .justify_between()
        .rounded(px(10.))
        .bg(if spec.enabled {
            theme.bg_input
        } else {
            theme.bg_blush
        })
        .border_1()
        .border_color(if spec.open {
            theme.accent
        } else {
            theme.border
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .text_color(fg)
                .truncate()
                .child(label.unwrap_or_else(|| spec.placeholder.to_owned())),
        )
        .child(icon(
            if spec.open {
                Icon::ChevronUp
            } else {
                Icon::ChevronDown
            },
            14.,
            theme.ink_muted,
        ));
    let trigger = if spec.enabled {
        trigger.on_click(move |_, window, cx| on_toggle(window, cx))
    } else {
        trigger
    };
    let menu = (spec.open && spec.enabled)
        .then(|| option_list(spec, state, theme, &Rc::new(on_select)))
        .into_iter();
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(trigger)
        .children(menu)
        .into_any_element()
}

fn option_list(
    spec: &PickerSpec<'_>,
    state: Option<&PickerState>,
    theme: &Theme,
    on_select: &Rc<impl Fn(String, &mut Window, &mut App) + 'static>,
) -> AnyElement {
    let rows: Vec<AnyElement> = spec
        .choices
        .iter()
        .filter(|row| row.matches(spec.query))
        .enumerate()
        .map(|(index, row)| choice_row(&spec.id, index, row, spec.selected, theme, on_select))
        .collect();
    let empty = rows.is_empty();
    let filter = state
        .filter(|_| spec.choices.len() > 8)
        .map(|state| Input::new(&state.filter).into_any_element());
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        .rounded(px(10.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.bg_surface)
        .p(px(6.))
        .when_some(filter, gpui::ParentElement::child)
        .child(
            div()
                .id(SharedString::from(format!("{}-options", spec.id)))
                .w_full()
                .max_h(px(LIST_HEIGHT))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .children(rows)
                .when(empty, |this| {
                    this.child(div().p(px(8.)).text_xs().text_color(theme.ink_muted).child(
                        if spec.query.is_empty() {
                            spec.empty_label
                        } else {
                            "該当する候補がありません"
                        },
                    ))
                }),
        )
        .into_any_element()
}

fn choice_row(
    id: &str,
    index: usize,
    row: &Choice,
    selected: &str,
    theme: &Theme,
    on_select: &Rc<impl Fn(String, &mut Window, &mut App) + 'static>,
) -> AnyElement {
    let active = row.value == selected;
    let pick = on_select.clone();
    let value = row.value.clone();
    div()
        .id(SharedString::from(format!("{id}-option-{index}")))
        .w_full()
        .px(px(8.))
        .py(px(6.))
        .rounded(px(8.))
        .cursor_pointer()
        .flex()
        .flex_col()
        .gap(px(2.))
        .bg(if active {
            theme.accent_soft
        } else {
            theme.bg_surface
        })
        .hover(|this| this.bg(theme.bg_blush))
        .on_click(move |_, window, cx| pick(value.clone(), window, cx))
        .child(
            div()
                .text_xs()
                .text_color(if active {
                    theme.accent_soft_fg
                } else {
                    theme.ink
                })
                .truncate()
                .child(row.label.clone()),
        )
        .when_some(row.detail.clone(), |this, detail| {
            this.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.ink_muted)
                    .truncate()
                    .child(detail),
            )
        })
        .into_any_element()
}
