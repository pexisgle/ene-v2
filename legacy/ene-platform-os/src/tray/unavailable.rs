//! A system whose tray ene does not know.

use super::Menu;

#[derive(Debug)]
pub struct Tray(());

pub(super) fn launch<T>(_: Menu<T>) -> Tray {
    Tray(())
}
