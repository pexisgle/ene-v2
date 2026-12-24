//! Only Windows tells one application where the window of another one is.

use crate::Bounds;

/// A window that is never found.
#[derive(Clone, Copy, Debug)]
pub enum ForegroundWindow {}

impl ForegroundWindow {
    pub fn current() -> Option<Self> {
        None
    }

    pub fn bounds(self) -> Option<Bounds> {
        match self {}
    }
}
