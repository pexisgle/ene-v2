//! The desktop's link to the host.
//!
//! [`Network::run`] keeps one connection alive. `home` finds the host and starts
//! the local one, `session` serves one connection, and `clients` is what the rest
//! of the desktop asks the host through while it lasts.

mod clients;
mod home;
mod observation;
mod operations;
mod refusal;
mod session;
mod tools;
mod voice;

use crate::{
    overlay::{Avatars, Touch},
    preferences::PreferenceFile,
    screen::ScreenState,
    sound::{Speaker, VoiceEvent, VoiceStatus},
};
use anyhow::Result;
pub(crate) use clients::Clients;
#[cfg(test)]
pub(crate) use clients::testing;
use ene_rpc as w;
pub(crate) use home::{Home, Remote};
pub(crate) use operations::{Operations, Output};
pub(crate) use refusal::{Said, explain, explained};
pub(crate) use session::living_on;
use std::{convert::Infallible, time::Duration};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
pub(crate) use tools::Tools;

/// The first wait before another attempt to reach the host, and the longest.
pub(crate) const FIRST_RETRY: Duration = Duration::from_millis(500);
const LONGEST_RETRY: Duration = Duration::from_secs(8);

pub(crate) fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// What one desktop brings to its host.
pub(crate) struct Network {
    pub home: Home,
    /// Who this device is, and what it declared last.
    pub device: w::DeviceHello,
    pub tools: Tools,
    pub avatars: Avatars,
    pub preferences: PreferenceFile,
    pub speaker: Speaker,
    /// What the pointer did to a character.
    pub touches: broadcast::Sender<Touch>,
    pub screen: ScreenState,
    /// Where each companion is now.
    pub activations: watch::Sender<Vec<w::Activation>>,
    pub operations: Operations,
    /// The host's services, while it is connected.
    pub link: watch::Sender<Option<Clients>>,
    pub updates: mpsc::Sender<Update>,
    /// How long to wait before the next attempt.
    pub retry: Duration,
}

/// What the windows hear, in the order it happened.
pub(crate) enum Update {
    /// The host answers, and what it says follows.
    Connected {
        clients: Box<Clients>,
        /// Whether this desktop can tell which window is in front.
        sees: bool,
    },
    Event(w::Event),
    Disconnected,
    /// Something this desktop could not do.
    Notice(String),
}

impl Network {
    /// Keeps a connection to the host alive until `stop`. A failed attempt is
    /// retried ever more slowly, and a local host that stopped is started again.
    pub(crate) async fn run(
        mut self,
        voice: mpsc::UnboundedReceiver<VoiceEvent>,
        heard: watch::Sender<VoiceStatus>,
        stop: CancellationToken,
    ) {
        let worker = voice::Worker::new(
            self.link.subscribe(),
            self.activations.subscribe(),
            self.device.id.clone(),
            self.speaker.clone(),
            self.updates.clone(),
            heard,
        );
        tokio::select! {
            biased;
            () = stop.cancelled() => {}
            _ = async { tokio::join!(worker.run(voice), self.serve()) } => {}
        }
        let stays = !self.preferences.get().stop_host_on_exit;
        self.home.shutdown(stays).await;
    }

    /// Returns once the windows are gone.
    async fn serve(&mut self) {
        loop {
            let mut moved = self.home.remote.watch();
            // The errors name the endpoint and the transport, never the bearer
            // token, which only travels in a request header.
            let Err(error) = self.connection().await;
            tracing::debug!(%error, "not connected to the host");
            self.home.keep_running(&self.device.id);
            if self.updates.send(Update::Disconnected).await.is_err() {
                return;
            }
            let retry = self.retry;
            self.retry = (retry * 2).min(LONGEST_RETRY);
            tokio::select! {
                () = tokio::time::sleep(retry) => {}
                _ = moved.changed() => {}
            }
        }
    }

    /// Serves one connection until it ends, and lets go of what came with it.
    async fn connection(&mut self) -> Result<Infallible> {
        let clients = self.home.clients()?;
        let Err(error) = Box::pin(self.session(clients)).await;
        tracing::warn!(%error, "host session ended; reconnecting");
        self.link.send_replace(None);
        self.activations.send_replace(Vec::new());
        self.speaker.interrupt();
        Err(error)
    }
}
