//! The one text control a settings form binds: single-line or multi-line.
//!
//! Forms are a flat list of [`FieldInput`]s in the order their specs were given,
//! so `save` reads them back by index.

use crate::window::Window;
use gpui::component::input::{Input, InputState, Textarea, TextareaState};
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, SharedString, Window as GpuiWindow,
};

pub(super) fn line_input(
    window: &mut GpuiWindow,
    cx: &mut Context<Window>,
    label: &'static str,
    value: impl Into<SharedString>,
    masked: bool,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(label)
            .default_value(value)
            .masked(masked)
    })
}

pub(super) fn multiline_input(
    window: &mut GpuiWindow,
    cx: &mut Context<Window>,
    label: &'static str,
    value: impl Into<SharedString>,
    rows: usize,
) -> Entity<TextareaState> {
    cx.new(|cx| {
        TextareaState::new(window, cx)
            .placeholder(label)
            .rows(rows)
            .default_value(value)
    })
}

pub(super) enum FieldInput {
    Line(Entity<InputState>),
    Multi(Entity<TextareaState>),
}

impl FieldInput {
    /// The trimmed value, which is what every host mutation sends.
    pub(super) fn text(&self, cx: &App) -> String {
        match self {
            Self::Line(input) => input.read(cx).value().trim().to_owned(),
            Self::Multi(area) => area.read(cx).value().trim().to_owned(),
        }
    }

    /// The unmasked value, for the one field that carries an API key.
    pub(super) fn unmask(&self, cx: &App) -> String {
        match self {
            Self::Line(input) => input.read(cx).unmask_value().to_string(),
            Self::Multi(area) => area.read(cx).value().to_string(),
        }
    }

    pub(super) fn set(&self, text: String, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        match self {
            Self::Line(input) => input.update(cx, |input, cx| input.set_value(text, window, cx)),
            Self::Multi(area) => area.update(cx, |area, cx| area.set_value(text, window, cx)),
        }
    }

    pub(super) fn render(&self) -> gpui::AnyElement {
        match self {
            Self::Line(input) => Input::new(input).into_any_element(),
            Self::Multi(area) => Textarea::new(area).into_any_element(),
        }
    }
}

/// What a form asks for before its inputs exist.
pub(super) struct FieldSpec {
    pub(super) label: &'static str,
    pub(super) value: String,
    pub(super) rows: usize,
    pub(super) masked: bool,
}

impl FieldSpec {
    pub(super) fn line(label: &'static str, value: String) -> Self {
        Self {
            label,
            value,
            rows: 1,
            masked: false,
        }
    }

    pub(super) fn masked(label: &'static str, value: String) -> Self {
        Self {
            masked: true,
            ..Self::line(label, value)
        }
    }

    pub(super) fn multi(label: &'static str, value: String, rows: usize) -> Self {
        Self {
            rows,
            ..Self::line(label, value)
        }
    }
}
