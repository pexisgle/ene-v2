//! The desktop's event loop: what its windows share, the pod it opens and the
//! tray that moves it.

use crate::{
    host::Host,
    network::{Remote, Update},
    overlay::Overlay,
    plugins::{Awaited, Plugins},
    pod,
    preferences::PreferenceFile,
    settings, sound, ui,
};
use ene_vrm_wgpu::Place;
use gpui::{App, AppContext as _, Entity, Global};
use std::path::PathBuf;
use tokio::sync::mpsc;

/// What every window of this desktop shares: one owner for each piece of its
/// state, which the windows read and change where it lives.
pub(crate) struct Desk {
    pub host: Entity<Host>,
    pub ears: sound::Ears,
    pub preferences: PreferenceFile,
    pub plugins: Plugins,
    pub speaker: sound::Speaker,
    pub overlay: Overlay,
    /// The remote host to use instead of the one on this machine.
    pub remote: Remote,
    /// Whether this desktop runs a host of its own.
    pub managed: bool,
    /// The settings window, from when it is asked for until it closes.
    pub settings: Option<settings::Open>,
}

impl Global for Desk {}

impl Desk {
    pub(crate) fn of(cx: &App) -> &Self {
        cx.global()
    }
}

/// Something the desktop was asked to do, from the pod, the tray or an avatar.
#[derive(Clone, Debug)]
pub(crate) enum Action {
    Chat,
    /// Opens the conversation with this companion.
    Select(String),
    /// Opens the menu of this companion.
    Menu(String),
    /// Attaches files that were dropped on a companion's avatar.
    Attach {
        character: String,
        paths: Vec<PathBuf>,
    },
    /// Remembers where a companion's avatar was put.
    Moved {
        character: String,
        place: Place,
    },
    AvatarUnavailable(String),
    OverlayUnavailable,
    /// Draws the companion of the conversation this large, in percent.
    Resize(f32),
    /// Puts its avatar back where it was at first.
    Center,
    ToggleHistory,
    ToggleAutoMic,
    ToggleMicMute,
    ToggleSpeaker,
    Settings,
    Hide,
    Quit,
}

/// The tray's menu. A click on the icon itself picks the first item.
pub(crate) static TRAY: [(&str, Action); 7] = [
    ("会話を開く", Action::Chat),
    ("設定を開く", Action::Settings),
    ("会話を隠す", Action::Hide),
    ("マイクの自動検出を切り替える", Action::ToggleAutoMic),
    ("読み上げを切り替える", Action::ToggleSpeaker),
    ("アバターの位置を戻す", Action::Center),
    ("ene を終了", Action::Quit),
];

/// What the event loop hears, and how it starts.
pub(crate) struct Start {
    /// Who this device is to the host.
    pub device: String,
    pub awaiting: Awaited,
    pub updates: mpsc::Receiver<Update>,
    pub actions: mpsc::UnboundedReceiver<Action>,
    pub open_settings: bool,
}

/// Runs the windows, which share what `desk` makes, until the person quits.
pub(crate) fn open(start: Start, desk: impl FnOnce(Entity<Host>) -> Desk + 'static) {
    gpui::application()
        .with_assets(ui::icons::EmbeddedAssets)
        .run(move |cx| {
            let host = cx.new(|_| Host::new(start.device));
            cx.set_global(desk(host.clone()));
            listen(host, start.updates, cx);
            let ready = ui::init(cx);
            cx.spawn(async move |cx| {
                let ran = async {
                    ready?;
                    pod::run(start.awaiting, start.actions, cx).await
                };
                if let Err(error) = ran.await {
                    tracing::error!(%error, "desktop window could not be opened");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
            if start.open_settings {
                settings::open(settings::Page::Companions, cx);
            }
            cx.activate(true);
            cx.on_window_closed(|cx, closed| {
                let settings = &mut cx.global_mut::<Desk>().settings;
                settings.take_if(|open| open.window().is_some_and(|it| it.window_id() == closed));
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        });
}

/// Passes on what the connection reports, in the order it happened.
fn listen(host: Entity<Host>, mut updates: mpsc::Receiver<Update>, cx: &App) {
    cx.spawn(async move |cx| {
        while let Some(update) = updates.recv().await {
            host.update(cx, |host, cx| host.apply(update, cx));
        }
    })
    .detach();
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A desktop on its own: no host, no sound and no plugins. It keeps its
    /// files in `folder`.
    pub(crate) fn desk(overlay: Overlay, folder: &std::path::Path, cx: &mut App) -> Entity<Host> {
        let preferences = PreferenceFile::open(&folder.join("desktop.json")).unwrap();
        let ears = sound::Ears::deaf();
        let host = cx.new(|_| Host::new("desk".into()));
        let desk = Desk {
            host: host.clone(),
            speaker: sound::Speaker::new(ears.clone()),
            ears,
            preferences,
            plugins: crate::plugins::testing::none(),
            overlay,
            remote: Remote::open(folder.join("remote")),
            managed: false,
            settings: None,
        };
        cx.set_global(desk);
        host
    }
}
