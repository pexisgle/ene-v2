mod observation;
pub use observation::{Observation, ObservedWindow, Window};
pub mod process;
#[cfg(target_os = "linux")]
pub mod screen_lock;

#[cfg(windows)]
#[path = "observe_windows.rs"]
mod sensor;
#[cfg(windows)]
pub use sensor::observe;

#[cfg(windows)]
pub mod perch;
#[cfg(windows)]
pub mod window;
#[cfg(windows)]
pub mod windows;
