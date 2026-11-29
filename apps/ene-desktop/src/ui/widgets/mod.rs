//! Reusable Strawberry Milk Capsule controls: pill buttons, orbs, switches,
//! tags and window drag handles.
//!
//! Every tone is defined here once so a `Tone::Danger` denial and a
//! `Tone::Primary` approval can never drift into looking alike.

mod buttons;
mod pills;

pub(crate) use buttons::{
    ButtonStyle, CircleButtonStyle, Tone, circle_icon_button, floating_orb_button, pill_button,
    toggle_switch,
};
pub(crate) use pills::{kind_pill, status_pill, window_drag_area};
