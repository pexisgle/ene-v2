//! The window in front of a Linux desktop, which Wayland and X11 tell each in
//! their own way.

mod wayland;
mod x11;

use super::Observation;

#[derive(Debug)]
pub enum Observer {
    Wayland(Box<wayland::Toplevels>),
    X11(x11::Properties),
}

impl Observer {
    /// Opens what the session speaks. A Wayland compositor may not tell, and
    /// XWayland would tell of its own windows only, so it is no fallback.
    pub fn open() -> Option<Self> {
        if crate::wayland_session() {
            Some(Self::Wayland(Box::new(wayland::Toplevels::connect()?)))
        } else {
            Some(Self::X11(x11::Properties::connect()?))
        }
    }

    pub fn observe(&mut self) -> Observation {
        match self {
            Self::Wayland(toplevels) => toplevels.observe(),
            Self::X11(properties) => properties.observe(),
        }
    }

    /// Whether an application covers a whole monitor.
    pub fn covered(&mut self) -> bool {
        match self {
            Self::Wayland(toplevels) => toplevels.covered(),
            // No character is shown on X11.
            Self::X11(_) => false,
        }
    }
}
