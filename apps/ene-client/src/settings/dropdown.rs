//! Model and speaker choices displayed by the settings forms.
use gpui::base::StyledExt as _;
use gpui::component::{
    IndexPath,
    select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState},
};
use gpui::{
    App, IntoElement, ParentElement as _, RenderOnce, SharedString, Styled as _, Window, div, px,
};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};

#[derive(Clone, Hash)]
pub(super) struct Choice {
    pub(super) value: String,
    pub(super) label: String,
    pub(super) detail: Option<String>,
}

impl Choice {
    pub(super) fn plain(value: String) -> Self {
        Self {
            label: value.clone(),
            value,
            detail: None,
        }
    }
}

impl SelectItem for Choice {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone().into()
    }
    fn value(&self) -> &String {
        &self.value
    }

    fn matches(&self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        [&self.label, &self.value]
            .into_iter()
            .chain(&self.detail)
            .any(|field| field.to_lowercase().contains(&query))
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div()
            .v_flex()
            .child(self.title())
            .children(self.detail.clone().map(|text| div().text_xs().child(text)))
    }
}

#[derive(IntoElement)]
pub(super) struct Picker<F: Fn(String, &mut Window, &mut App) + 'static> {
    pub(super) id: &'static str,
    pub(super) selected: String,
    pub(super) placeholder: &'static str,
    pub(super) choices: Vec<Choice>,
    pub(super) on_select: F,
}

impl<F: Fn(String, &mut Window, &mut App) + 'static> RenderOnce for Picker<F> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut hash = DefaultHasher::new();
        self.choices.hash(&mut hash);
        let key = format!("{}-{:x}", self.id, hash.finish());
        let index = self
            .choices
            .iter()
            .position(|item| item.value == self.selected)
            .map(IndexPath::new);
        let searchable = self.choices.len() > 8;
        let state = window.use_keyed_state(key, cx, |window, cx| {
            SelectState::new(SearchableVec::new(self.choices), index, window, cx)
                .searchable(searchable)
        });
        let selected = state.read(cx).selected_value();
        if selected.map(String::as_str) != index.map(|_| self.selected.as_str()) {
            state.update(cx, |state, cx| {
                state.set_selected_value(&self.selected, window, cx)
            });
        }
        window.use_keyed_state(("picker-confirm", state.entity_id()), cx, |window, cx| {
            window.subscribe(&state, cx, move |_, event, window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    (self.on_select)(value.clone(), window, cx);
                }
            })
        });
        Select::new(&state)
            .id(self.id)
            .w_full()
            .menu_max_h(px(220.))
            .accessibility_label(self.placeholder)
            .placeholder(if self.selected.is_empty() {
                self.placeholder.into()
            } else {
                self.selected
            })
            .highlight_matches(false)
            .search_placeholder("絞り込み…")
            .empty(|_, _| div().p(px(8.)).text_xs().child("該当する候補がありません"))
    }
}
