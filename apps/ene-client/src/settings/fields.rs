//! The one text control a settings form binds: single-line or multi-line.
//!
//! Forms are a flat list of [`FieldInput`]s in the order their specs were given,
//! so `save` reads them back by index. The list is watched (see [`watch`]) so a
//! keystroke can redraw whatever the form derived from it, and a masked field
//! hands its text out only as a [`Secret`].

use crate::window::Window;
use gpui::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, SharedString, Subscription,
    Window as GpuiWindow,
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

/// An unsaved key belongs to the endpoint where it was typed.
pub(crate) struct ProviderInputs {
    pub endpoint: Entity<InputState>,
    pub secret: Entity<InputState>,
    edited: std::rc::Rc<std::cell::Cell<bool>>,
    _subscription: gpui::Subscription,
}

impl ProviderInputs {
    pub(crate) fn new(
        endpoint: (&'static str, impl Into<SharedString>),
        secret: (&'static str, impl Into<SharedString>),
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) -> Self {
        let endpoint = line_input(window, cx, endpoint.0, endpoint.1, false);
        let secret = line_input(window, cx, secret.0, secret.1, true);
        let edited = std::rc::Rc::new(std::cell::Cell::new(false));
        let changed = edited.clone();
        let draft = secret.clone();
        let subscription = cx.subscribe_in(
            &endpoint,
            window,
            move |_, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    changed.set(true);
                    draft.update(cx, |input, cx| input.set_value("", window, cx));
                    cx.notify();
                }
            },
        );
        Self {
            endpoint,
            secret,
            edited,
            _subscription: subscription,
        }
    }

    pub(crate) fn edited_endpoint(&self, cx: &App) -> Option<String> {
        self.edited
            .get()
            .then(|| self.endpoint.read(cx).value().trim().to_owned())
    }

    pub(crate) fn clear_key(&self, window: &mut GpuiWindow, cx: &mut Context<Window>) {
        self.secret
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    pub(crate) fn select(
        &self,
        endpoint: &str,
        changed_receiver: bool,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) {
        self.edited.set(false);
        if changed_receiver || self.endpoint.read(cx).value().as_str() != endpoint {
            self.clear_key(window, cx);
            self.endpoint.update(cx, |input, cx| {
                input.set_value(endpoint.to_owned(), window, cx)
            });
        }
    }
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

    /// The unmasked value, only for the single-line field a key is typed in.
    ///
    /// A multi-line field never carries a credential, so it has no secret to
    /// hand out and [`Secret`] can stay the only way out of a masked field.
    pub(super) fn secret(&self, cx: &App) -> Option<Secret> {
        match self {
            Self::Line(input) => Some(Secret(input.read(cx).unmask_value().to_string())),
            Self::Multi(_) => None,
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

/// Watches every input of the open form so a keystroke re-renders the studio.
///
/// The bodies that derive something from a field's text — the provider kind
/// block, the schema preview, the tool chips — read it again on every render.
/// Without a watcher the input repaints itself and leaves that derivation
/// showing the value the form opened with.
pub(super) fn watch(
    fields: &[(&'static str, FieldInput)],
    cx: &mut Context<Window>,
) -> Vec<Subscription> {
    fields
        .iter()
        .map(|(_, field)| match field {
            FieldInput::Line(input) => {
                cx.subscribe(input, |window, _, event, cx| edited(window, event, cx))
            }
            FieldInput::Multi(area) => {
                cx.subscribe(area, |window, _, event, cx| edited(window, event, cx))
            }
        })
        .collect()
}

fn edited(window: &mut Window, event: &InputEvent, cx: &mut Context<Window>) {
    if matches!(event, InputEvent::Change) {
        window.editor().form_error = None;
        cx.notify();
    }
}

/// An unsaved credential, read out of a masked field only.
///
/// The value is opaque on purpose: it has no `Debug`, `Display` or `Clone`, so a
/// secret cannot reach a log line, a label or a second owner by accident. The
/// input it came from is dropped when the form saves or closes.
pub(super) struct Secret(String);

impl Secret {
    /// True when nothing but whitespace was typed.
    pub(super) fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }

    /// Takes the credential for the one mutation that stores it.
    pub(super) fn into_inner(self) -> String {
        self.0
    }
}
