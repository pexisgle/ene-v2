//! A system whose screen ene cannot read.

use super::{Bounds, Front, RgbImage};
use anyhow::{Result, bail};

pub fn available() -> bool {
    false
}

pub(super) fn front() -> Result<Front> {
    bail!("no picture of the screen can be taken here")
}

pub(super) fn capture(_: Bounds) -> Result<RgbImage> {
    bail!("no picture of the screen can be taken here")
}
