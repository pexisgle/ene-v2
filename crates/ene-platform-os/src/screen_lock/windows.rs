//! Windows shows its lock screen on a desktop of its own, which no application
//! may open. It asks for an administrator's consent on one too.

use crate::windows::unlocked;

#[derive(Debug)]
pub struct ScreenLock(());

impl ScreenLock {
    #[expect(clippy::unused_async, reason = "Linux waits for its services here")]
    pub async fn open() -> Option<Self> {
        Some(Self(()))
    }

    /// Whether the screen is locked now.
    #[expect(clippy::unused_async, reason = "Linux waits for its services here")]
    pub async fn active(&self) -> Option<bool> {
        Some(unlocked().is_err())
    }
}
