//! One connection to the host: what this device declares, hears and is told to
//! do, until the connection breaks.

use super::{
    Clients, Network, Update,
    observation::{self, Eyes, Rules},
    operations::{Outbox, message},
    voice,
};
use crate::state;
use anyhow::{Context as _, Result, bail};
use ene_rpc::{
    self as w, device_message::Payload as Device, event::Payload as Event,
    host_message::Payload as Host,
};
use std::convert::Infallible;
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time::Instant,
};

/// What lasts as long as one connection.
struct Session {
    outbox: Outbox,
    /// Whether this desktop can tell which window is in front.
    sees: bool,
    /// Whether the person granted this device's sense at the host.
    granted: bool,
    /// Whether the window in front may be reported now.
    open: watch::Sender<bool>,
    rules: watch::Sender<Rules>,
    /// Everything that runs beside the connection and ends with it.
    tasks: JoinSet<()>,
}

impl Network {
    /// Serves one connection until it breaks.
    pub(super) async fn session(&mut self, clients: Clients) -> Result<Infallible> {
        let sees = tokio::task::spawn_blocking(observation::supported).await?;
        self.declare(sees);
        let (mut send, mut receive) = clients.device.connect().await?.into_split();
        let (outbox, queued) = mpsc::unbounded_channel();
        let (unfinished, _attached) = self.operations.attach(outbox.clone());
        let hello = w::DeviceHello {
            unfinished,
            ..self.device.clone()
        };
        send.send(message(Device::Hello(Box::new(hello)))).await?;
        let mut events = clients.state.subscribe(w::Empty::default()).await?;
        let first = events.message::<w::Event>().await?;
        let first = first
            .context("host subscription closed")?
            .to_owned_message();
        if !matches!(first.payload, Some(Event::Snapshot(_))) {
            bail!("host did not send an initial snapshot");
        }

        self.link.send_replace(Some(clients.clone()));
        let connected = Update::Connected {
            clients: Box::new(clients.clone()),
            sees,
        };
        self.updates.send(connected).await?;
        let mut live = self.start(&clients, outbox, sees);
        live.tasks.spawn(write(send, queued));
        self.happened(first, &mut live).await?;
        self.retry = super::FIRST_RETRY;

        let mut body = self.tools.overlay.shown();
        let mut preferences = self.preferences.watch();
        let mut moved = self.home.remote.watch();
        let mut heard = Instant::now();
        loop {
            tokio::select! {
                Ok(()) = preferences.changed() => {
                    self.look(&live);
                    self.publish(&live);
                }
                Ok(()) = self.tools.plugins.changed() => self.publish(&live),
                Ok(()) = body.changed() => self.publish(&live),
                _ = moved.changed() => bail!("the host is another one now"),
                event = events.message::<w::Event>() => {
                    let event = event?.context("host subscription closed")?;
                    self.happened(event.to_owned_message(), &mut live).await?;
                }
                told = receive.message::<w::HostMessage>() => {
                    let told = told?.context("device connection closed")?;
                    heard = Instant::now();
                    self.told(told.to_owned_message(), &live);
                }
                () = tokio::time::sleep_until(heard + w::device::SILENCE) => bail!("the host went silent"),
                Some(_) = live.tasks.join_next() => {}
            }
        }
    }

    fn start(&self, clients: &Clients, outbox: Outbox, sees: bool) -> Session {
        let (open, opened) = watch::channel(false);
        let (rules, watched) = watch::channel(Rules::default());
        let device = self.device.id.clone();
        let mut tasks = JoinSet::new();
        tasks.spawn(voice::play(
            clients.voice.clone(),
            device.clone(),
            self.preferences.watch(),
            self.speaker.clone(),
            self.updates.clone(),
        ));
        tasks.spawn(observation::feel(
            outbox.clone(),
            device.clone(),
            self.activations.subscribe(),
            self.touches.subscribe(),
        ));
        let eyes = Eyes {
            outbox: outbox.clone(),
            device,
            open: opened,
            activations: self.activations.subscribe(),
            rules: watched,
            plugins: self.tools.plugins.clone(),
            screen: self.screen.clone(),
        };
        tasks.spawn(eyes.run());
        Session {
            outbox,
            sees,
            granted: false,
            open,
            rules,
            tasks,
        }
    }

    /// Brings what this device declares up to date and says whether it changed.
    ///
    /// The list is built again from its sources every time: each of them changes
    /// on its own, and nothing is added or removed in place.
    fn declare(&mut self, sees: bool) -> bool {
        let preferences = self.preferences.get();
        self.tools.follow(&preferences);
        let sense = (sees && preferences.eyes).then(observation::sense);
        drop(preferences);
        let (capabilities, left_out) = self.tools.capabilities(sense);
        let changed = self.device.capabilities != capabilities;
        self.device.capabilities = capabilities;
        if changed && !left_out.is_empty() {
            tracing::warn!(?left_out, "the host does not take these capabilities");
            let notice = format!(
                "プラグインのツール {} 件は、数が多すぎるか定義に問題があるため使えません。",
                left_out.len()
            );
            let _full = self.updates.try_send(Update::Notice(notice));
        }
        changed
    }

    /// Tells the host what this device declares, when that changed.
    fn publish(&mut self, live: &Session) {
        if self.declare(live.sees) {
            let hello = Box::new(self.device.clone());
            let _closed = live.outbox.send(message(Device::Hello(hello)));
        }
    }

    /// Opens or closes the eyes, which takes the person's yes here and at the
    /// host.
    fn look(&self, live: &Session) {
        let open = self.preferences.get().eyes && live.granted;
        state::set(&live.open, open);
    }

    /// Follows what happened at the host, and shows it to the window.
    async fn happened(&mut self, event: w::Event, live: &mut Session) -> Result<()> {
        if let Some(Event::Snapshot(snapshot)) = &event.payload {
            state::set(&self.activations, snapshot.activations.clone());
            live.granted = senses(snapshot, &self.device.id);
            self.look(live);
            self.avatars
                .companions(living_on(snapshot, &self.device.id));
        }
        self.updates.send(Update::Event(event)).await?;
        Ok(())
    }

    /// Does what the host tells this device.
    fn told(&self, told: w::HostMessage, live: &Session) {
        match told.payload {
            Some(Host::Operation(operation)) => self.operations.offered(*operation),
            Some(Host::Start(id)) => {
                let immediate = |name: &str| {
                    let mut declared = self.device.capabilities.iter();
                    declared.any(|capability| capability.name == name && capability.immediate)
                };
                let Some((operation, cancel)) = self.operations.start(&id.id, immediate) else {
                    return;
                };
                let (operations, tools) = (self.operations.clone(), self.tools.clone());
                // It outlives a short drop of the connection, and its result
                // goes out on whichever one is current.
                tokio::spawn(async move {
                    let answer = cancel.run_until_cancelled(Box::pin(tools.run(&operation)));
                    if let Some(answer) = answer.await {
                        operations.finish(operation.id.clone(), answer);
                    }
                });
            }
            Some(Host::Cancel(id)) => self.operations.cancel(&id.id),
            Some(Host::Watch(rules)) => {
                live.rules.send_replace(Rules::parse(&rules));
            }
            Some(Host::Ping(_)) | None => {}
        }
    }
}

/// Sends what this device queued, and a ping between, until the connection
/// fails.
async fn write(
    mut send: connectrpc::client::BidiSendHalf<w::DeviceMessage>,
    mut queued: mpsc::UnboundedReceiver<w::DeviceMessage>,
) {
    let mut ping = tokio::time::interval(w::device::PING);
    loop {
        let next = tokio::select! {
            queued = queued.recv() => match queued {
                Some(queued) => queued,
                None => return,
            },
            _ = ping.tick() => message(Device::Ping(Box::default())),
        };
        if send.send(next).await.is_err() {
            return;
        }
    }
}

/// Whether the person granted a sense of `device`.
fn senses(snapshot: &w::Snapshot, device: &str) -> bool {
    let mut devices = snapshot.devices.iter();
    devices
        .find(|entry| entry.id == device)
        .is_some_and(|entry| {
            let mut declared = entry.capabilities.iter();
            declared.any(|entry| entry.granted && entry.capability.sense)
        })
}

/// The companions that are on `device`.
pub(crate) fn living_on<'a>(
    snapshot: &'a w::Snapshot,
    device: &'a str,
) -> impl Iterator<Item = &'a w::Companion> {
    let here = move |companion: &w::Companion| {
        let mut activations = snapshot.activations.iter();
        activations.any(|at| at.companion_id == companion.id && at.device_id == device)
    };
    snapshot
        .companions
        .iter()
        .filter(move |companion| here(companion))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sense is what a capability says it is, not what it is called.
    #[test]
    fn the_eyes_open_only_for_a_granted_sense_of_this_device() {
        let snapshot = |capability: w::Capability, granted| w::Snapshot {
            devices: vec![w::Device {
                id: "desk".into(),
                capabilities: vec![w::DeviceCapability {
                    capability: Some(capability).into(),
                    granted,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let sense = observation::sense();
        assert!(senses(&snapshot(sense.clone(), true), "desk"));
        assert!(!senses(&snapshot(sense.clone(), false), "desk"));
        assert!(!senses(&snapshot(sense.clone(), true), "another desk"));
        let ordinary = w::Capability {
            sense: false,
            ..sense
        };
        assert!(!senses(&snapshot(ordinary, true), "desk"));
    }

    /// A desktop draws who is on it, and neither who is on another device nor who
    /// was put away.
    #[test]
    fn a_desktop_shows_the_companions_that_are_on_it() {
        let companion = |id: &str| w::Companion {
            id: id.into(),
            ..Default::default()
        };
        let at = |companion: &str, device: &str| w::Activation {
            companion_id: companion.into(),
            device_id: device.into(),
            ..Default::default()
        };
        let snapshot = w::Snapshot {
            companions: ["ene", "mina", "rio", "new"].map(companion).into(),
            activations: vec![at("ene", "desk"), at("mina", "laptop"), at("rio", "")],
            ..Default::default()
        };
        let here: Vec<_> = living_on(&snapshot, "desk").map(|one| &one.id).collect();
        assert_eq!(here, ["ene"]);
    }
}
