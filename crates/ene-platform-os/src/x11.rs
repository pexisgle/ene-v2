//! What the X server says about its screen and the person at it.
//!
//! One connection serves the whole process, so a question costs no connect and
//! no authentication.

use anyhow::{Context as _, Result, ensure};
use std::{sync::OnceLock, time::Duration};
use x11rb::{
    connection::Connection as _,
    protocol::{
        screensaver::{self, ConnectionExt as _},
        xproto::Screen,
    },
    rust_connection::RustConnection,
};

/// The X server, and the screen of it this session is on.
pub(crate) struct Display {
    pub(crate) connection: RustConnection,
    screen: usize,
}

pub(crate) fn display() -> Result<&'static Display> {
    static DISPLAY: OnceLock<Option<Display>> = OnceLock::new();
    DISPLAY
        .get_or_init(|| {
            let (connection, screen) = x11rb::connect(None).ok()?;
            Some(Display { connection, screen })
        })
        .as_ref()
        .context("no X server answers")
}

impl Display {
    pub(crate) fn screen(&self) -> Result<&Screen> {
        let screens = &self.connection.setup().roots;
        screens.get(self.screen).context("the X screen is missing")
    }

    /// How long the person has been away, or an error while the screen is locked
    /// or blank.
    pub(crate) fn idle(&self) -> Result<Duration> {
        let root = self.screen()?.root;
        let info = self.connection.screensaver_query_info(root)?.reply()?;
        ensure!(!blanked(info.state), "the screen is locked or blank");
        Ok(Duration::from_millis(u64::from(info.ms_since_user_input)))
    }
}

/// Whether the X server is blanking or locking the screen.
///
/// `Disabled` is not a lock: it says the server stopped managing the screensaver
/// because the session owner does, which is the normal case under a
/// systemd-managed desktop that locks through its own lock surface.
fn blanked(state: u8) -> bool {
    state == u8::from(screensaver::State::ON) || state == u8::from(screensaver::State::CYCLE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_active_screensaver_counts_as_locked() {
        assert!(!blanked(u8::from(screensaver::State::OFF)));
        assert!(!blanked(u8::from(screensaver::State::DISABLED)));
        assert!(blanked(u8::from(screensaver::State::ON)));
        assert!(blanked(u8::from(screensaver::State::CYCLE)));
    }
}
