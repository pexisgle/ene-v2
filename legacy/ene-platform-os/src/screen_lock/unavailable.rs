//! A system that does not tell whether its screen is locked.

/// A lock that never opens.
#[derive(Debug)]
pub enum ScreenLock {}

impl ScreenLock {
    #[expect(clippy::unused_async, reason = "Linux waits for its services here")]
    pub async fn open() -> Option<Self> {
        None
    }

    #[expect(clippy::unused_async, reason = "Linux waits for its services here")]
    pub async fn active(&self) -> Option<bool> {
        match *self {}
    }
}
