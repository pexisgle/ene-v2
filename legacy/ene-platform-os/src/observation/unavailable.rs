//! A system that does not tell which window is in front.

use super::Observation;

/// An observer that never opens.
#[derive(Debug)]
pub enum Observer {}

impl Observer {
    pub fn open() -> Option<Self> {
        None
    }

    pub fn observe(&mut self) -> Observation {
        match *self {}
    }

    pub fn covered(&mut self) -> bool {
        match *self {}
    }
}
