//! The system tray icon and its menu.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(any(windows, target_os = "linux")))]
mod unavailable;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use self::linux as native;
#[cfg(not(any(windows, target_os = "linux")))]
use self::unavailable as native;
#[cfg(windows)]
use self::windows as native;

use tokio::sync::mpsc;

pub use native::Tray;

/// How often a tray that the desktop does not take yet is offered again.
#[cfg(any(windows, target_os = "linux"))]
const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// What the menu offers, and where a pick goes. A click on the icon itself
/// picks the first item.
#[derive(Clone, Debug)]
#[cfg_attr(not(any(windows, target_os = "linux")), expect(dead_code))]
struct Menu<T: 'static> {
    items: &'static [(&'static str, T)],
    picked: mpsc::UnboundedSender<T>,
}

#[cfg(any(windows, target_os = "linux"))]
impl<T: Clone> Menu<T> {
    fn pick(&self, index: usize) {
        if let Some((_, item)) = self.items.get(index) {
            let _closed = self.picked.send(item.clone());
        }
    }
}

/// Shows the icon with a menu of `items`, each a label and what picking it sends
/// to `picked`, until the tray is dropped. Needs a Tokio runtime.
pub fn start<T: Clone + Send + Sync + 'static>(
    items: &'static [(&'static str, T)],
    picked: mpsc::UnboundedSender<T>,
) -> Tray {
    native::launch(Menu { items, picked })
}

/// The icon as 32 rows of 32 RGBA pixels, where the system has none of its own.
#[cfg(any(windows, target_os = "linux"))]
fn icon_rgba() -> Vec<u8> {
    (0_i32..32)
        .flat_map(|y| {
            (0_i32..32).flat_map(move |x| {
                let r = (2 * x - 31).pow(2) + (2 * y - 31).pow(2);
                match r {
                    0..=120 => [255, 253, 253, 255],
                    121..=790 => [207, 46, 104, 255],
                    _ => [0, 0, 0, 0],
                }
            })
        })
        .collect()
}
