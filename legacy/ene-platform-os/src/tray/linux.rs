//! The tray of the desktops that speak `StatusNotifierItem`.

use super::{Menu, RETRY_INTERVAL, icon_rgba};
use ksni::TrayMethods as _;
use tokio_util::sync::{CancellationToken, DropGuard};

/// Owns the tray: dropping it removes the icon.
#[derive(Debug)]
pub struct Tray(#[expect(dead_code, reason = "dropping it is what counts")] DropGuard);

pub(super) fn launch<T: Clone + Send + Sync + 'static>(menu: Menu<T>) -> Tray {
    let stop = CancellationToken::new();
    tokio::spawn(keep(menu, stop.clone()));
    Tray(stop.drop_guard())
}

/// Keeps the icon in the tray until `stop`, offering it again while the desktop
/// does not take it.
async fn keep<T: Clone + Send + Sync + 'static>(menu: Menu<T>, stop: CancellationToken) {
    let icon = loop {
        match menu.clone().spawn().await {
            Ok(icon) => break icon,
            Err(error) => tracing::debug!(%error, "the tray took no icon yet"),
        }
        let retry = tokio::time::sleep(RETRY_INTERVAL);
        if stop.run_until_cancelled(retry).await.is_none() {
            return;
        }
    };
    stop.cancelled().await;
    icon.shutdown().await;
}

impl<T: Clone + Send + Sync + 'static> ksni::Tray for Menu<T> {
    fn id(&self) -> String {
        "ene".into()
    }

    fn title(&self) -> String {
        "ene".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let mut argb = icon_rgba();
        for pixel in argb.as_chunks_mut::<4>().0 {
            pixel.rotate_right(1);
        }
        vec![ksni::Icon {
            width: 32,
            height: 32,
            data: argb,
        }]
    }

    fn activate(&mut self, _: i32, _: i32) {
        self.pick(0);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        self.items
            .iter()
            .enumerate()
            .map(|(index, (label, _))| {
                ksni::menu::StandardItem {
                    label: (*label).into(),
                    activate: Box::new(move |menu: &mut Self| menu.pick(index)),
                    ..Default::default()
                }
                .into()
            })
            .collect()
    }
}
