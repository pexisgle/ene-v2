//! What the properties of X11 windows say, as every window manager that speaks
//! the freedesktop.org hints sets them.

use crate::{
    observation::{Observation, Window},
    x11::{Display, display},
};
use anyhow::Result;
use x11rb::protocol::xproto::{self, AtomEnum, ConnectionExt as _, GetPropertyReply, Window as Id};

/// How much of a property is read, in units of four bytes.
const LENGTH: u32 = 1024;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_SUPPORTED,
        _NET_ACTIVE_WINDOW,
        _NET_WM_NAME,
        UTF8_STRING,
    }
}

pub struct Properties {
    display: &'static Display,
    root: Id,
    atoms: Atoms,
}

impl std::fmt::Debug for Properties {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Properties").finish_non_exhaustive()
    }
}

impl Properties {
    /// Opens the display, when its window manager says which window is active.
    pub(super) fn connect() -> Option<Self> {
        let display = display().ok()?;
        let properties = Self {
            display,
            root: display.screen().ok()?.root,
            atoms: Atoms::new(&display.connection).ok()?.reply().ok()?,
        };
        let atoms = &properties.atoms;
        let supported = properties
            .get(properties.root, atoms._NET_SUPPORTED, AtomEnum::ATOM)
            .ok()?;
        let mut hints = supported.value32()?;
        hints
            .any(|hint| hint == atoms._NET_ACTIVE_WINDOW)
            .then_some(properties)
    }

    pub(super) fn observe(&self) -> Observation {
        self.display.idle().map_or_default(|idle| Observation {
            window: self.in_front().ok().flatten(),
            idle_seconds: Some(idle.as_secs()),
        })
    }

    fn get(
        &self,
        window: Id,
        property: impl Into<xproto::Atom>,
        kind: impl Into<xproto::Atom>,
    ) -> Result<GetPropertyReply> {
        let connection = &self.display.connection;
        let asked = connection.get_property(false, window, property, kind, 0, LENGTH)?;
        Ok(asked.reply()?)
    }

    fn in_front(&self) -> Result<Option<Window>> {
        let active = self.get(self.root, self.atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW)?;
        let active = active.value32().and_then(|mut ids| ids.next());
        let Some(window) = active.filter(|id| *id != x11rb::NONE) else {
            return Ok(None);
        };
        let class = self.get(window, AtomEnum::WM_CLASS, AtomEnum::STRING)?;
        let class = String::from_utf8_lossy(&class.value);
        Ok(Window::described(self.title(window)?, application(&class)))
    }

    /// The title in UTF-8, or the older one in Latin-1.
    fn title(&self, window: Id) -> Result<String> {
        let title = self.get(window, self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING)?;
        if !title.value.is_empty() {
            let title = String::from_utf8_lossy(&title.value);
            return Ok(title.trim_end_matches('\0').to_owned());
        }
        let title = self.get(window, AtomEnum::WM_NAME, AtomEnum::STRING)?;
        Ok(title.value.into_iter().map(char::from).collect())
    }
}

/// The class of a window, or else its instance: `WM_CLASS` holds the instance
/// and then the class, each ended by a zero byte.
fn application(names: &str) -> String {
    let (instance, class) = names.split_once('\0').unwrap_or((names, ""));
    let class = class.trim_end_matches('\0');
    if class.is_empty() { instance } else { class }.to_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_application_is_called_by_its_class_or_else_its_instance() {
        for (names, application) in [
            ("kitty\0kitty\0", "kitty"),
            ("navigator\0firefox\0", "firefox"),
            ("only-instance\0\0", "only-instance"),
            ("", ""),
        ] {
            assert_eq!(super::application(names), application);
        }
    }
}
