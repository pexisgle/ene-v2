//! One host connection: the handles it borrows, the channels it owns, and the
//! loop that turns the host's event stream and this device's one connection
//! into updates.

use super::*;
use w::host_message::Payload as Host;

/// How often this device proves it is still there.
const PING: Duration = Duration::from_secs(10);
/// Silence from the host past this counts as a dropped connection, which is
/// what notices a connection left half open by a sleep.
const SILENCE: Duration = Duration::from_secs(25);

pub(super) struct Session<'a> {
    pub(super) clients: Clients,
    pub(super) state: &'a mut ConnectionState,
    pub(super) device: String,
    pub(super) speaking: watch::Sender<bool>,
    pub(super) eye_enabled: watch::Sender<bool>,
    pub(super) plugins_changed: watch::Sender<std::sync::Arc<[crate::plugins::ClientPlugin]>>,
    /// Whether this desktop can perceive a foreground window at all, which the
    /// declaration and every later recomputation of it depend on.
    pub(super) watch_available: bool,
    pub(super) scope: CancellationToken,
    pub(super) workers: tokio::task::JoinSet<()>,
    outbox: mpsc::UnboundedSender<w::DeviceMessage>,
}

impl Network {
    /// Says hello on this device's connection, attaches the session, then
    /// pumps host traffic until the connection closes.
    ///
    /// Returns `Ok` when the connection ended because this desktop closed it,
    /// which is what stops [`Network::run`] from retrying.
    pub(super) async fn connected(
        &mut self,
        clients: Clients,
        state: &mut ConnectionState,
    ) -> Result<()> {
        let mut avatar_status = self.renderer.as_ref().map(Renderer::status);
        let watch_available = self.watch_supported().await?;
        state
            .updates
            .send(Update::WatchAvailable(watch_available))
            .await?;
        self.declare_access(watch_available);
        let (mut send, mut receive) = clients.device.connect().await?.into_split();
        let (outbox, queued) = mpsc::unbounded_channel();
        let operations = state.operations.clone();
        let _detach = scopeguard(|| operations.detach());
        self.hello(&mut send, &state.operations, outbox.clone())
            .await?;
        tokio::spawn(write(send, queued));
        let mut stream = clients.state.subscribe(w::Empty::default()).await?;
        let first = stream
            .message::<w::Event>()
            .await?
            .context("host subscription closed")?
            .to_owned_message();
        let Some(Payload::Snapshot(snapshot)) = first.payload.as_ref() else {
            anyhow::bail!("host did not send an initial snapshot");
        };
        let mut live = self.attach(clients, state, outbox, snapshot, watch_available);
        let _close = live.scope.clone().drop_guard();
        live.sync_avatar(snapshot);
        live.state.updates.send(Update::Connection(true)).await?;
        live.state.updates.send(Update::Event(first)).await?;
        let mut heard = tokio::time::Instant::now();
        loop {
            tokio::select! {
                () = live.scope.cancelled() => return Ok(()),
                changed = self.access.changed() => {
                    if changed.is_err() { return Ok(()); }
                    self.update_access(&mut live);
                }
                req = live.state.requests.recv() => {
                    let Some(req) = req else { return Ok(()) };
                    super::requests::request(self, req, &mut live).await?;
                }
                event = stream.message::<w::Event>() => {
                    let event = event?.context("host subscription closed")?.to_owned_message();
                    live.subscribed(event).await?;
                }
                () = tokio::time::sleep_until(heard + SILENCE) => anyhow::bail!("the host went silent"),
                message = receive.message::<w::HostMessage>() => {
                    let message = message?.context("device connection closed")?.to_owned_message();
                    heard = tokio::time::Instant::now();
                    self.hear(message, &live);
                }
                () = renderer_changed(&mut avatar_status) => {
                    if self.refresh_capabilities(watch_available).changed {
                        live.publish_device(&self.device);
                    }
                }
                _ = live.workers.join_next(), if !live.workers.is_empty() => {}
            }
        }
    }

    /// Opens this device's side of a new connection with what it still owns.
    async fn hello(
        &self,
        send: &mut connectrpc::client::BidiSendHalf<w::DeviceMessage>,
        operations: &operations::Store,
        outbox: mpsc::UnboundedSender<w::DeviceMessage>,
    ) -> Result<()> {
        let hello = w::DeviceHello {
            unfinished: operations.attach(outbox),
            ..self.device.clone()
        };
        let hello = w::device_message::Payload::Hello(Box::new(hello));
        send.send(operations::message(hello)).await?;
        Ok(())
    }

    /// Whether this desktop can perceive a foreground window, which is what the
    /// eyes need before they are worth declaring.
    async fn watch_supported(&self) -> Result<bool> {
        Ok(tokio::task::spawn_blocking(watch_supported).await?)
    }
    fn hear(&self, message: w::HostMessage, live: &Session<'_>) {
        let operations = &live.state.operations;
        match message.payload {
            Some(Host::Operation(operation)) => operations.offered(*operation),
            Some(Host::Start(id)) => {
                let immediate = |capability: &str| {
                    self.device
                        .capabilities
                        .iter()
                        .any(|declared| declared.name == capability && declared.immediate)
                };
                if let Some((operation, cancel)) = operations.start(&id.id, immediate) {
                    self.operate(operation, cancel, live);
                }
            }
            Some(Host::Cancel(id)) => operations.cancel(&id.id),
            Some(Host::Watch(rules)) => *self.watch.lock() = observation::Watches::parse(&rules),
            Some(Host::Ping(_)) | None => {}
        }
    }

    /// What this device declares now, and the sense going with the eyes.
    fn declare_access(&mut self, watch_available: bool) -> Declared {
        let eyes = self.access.borrow_and_update().eyes;
        let declared = self.refresh_capabilities(watch_available);
        if !eyes {
            self.watch.lock().clear();
        }
        declared
    }

    /// Applies a local access change without waiting for the host round-trip.
    fn update_access(&mut self, live: &mut Session<'_>) {
        self.declare_access(live.watch_available);
        if !declares_eyes(&self.device) {
            live.eye_enabled.send_replace(false);
        }
        live.publish_device(&self.device);
    }

    fn attach<'s>(
        &self,
        clients: Clients,
        state: &'s mut ConnectionState,
        outbox: mpsc::UnboundedSender<w::DeviceMessage>,
        snapshot: &w::Snapshot,
        watch_available: bool,
    ) -> Session<'s> {
        state.activation.send_replace(snapshot.activations.clone());
        let device = self.device.id.clone();
        let scope = self.stop.child_token();
        let (speaking, _) = watch::channel(self.speaker);
        let (eye_enabled, eye_state) = watch::channel(eyes_granted(snapshot, &device));
        let (plugins_changed, plugins) = watch::channel(self.plugins.clone());
        let mut workers = tokio::task::JoinSet::new();
        workers.spawn(audio_worker(
            clients.clone(),
            device.clone(),
            speaking.subscribe(),
            self.playback.clone(),
            scope.clone(),
        ));
        workers.spawn(observe_enabled(
            outbox.clone(),
            device.clone(),
            observation::Sources {
                active: state.activation.subscribe(),
                enabled: eye_state,
                access: self.access.clone(),
                touches: self.perception.subscribe(),
                plugins,
                watch: self.watch.clone(),
                #[cfg(target_os = "linux")]
                screen_lock: self.screen_lock.clone(),
            },
            scope.clone(),
        ));
        Session {
            clients,
            state,
            device,
            speaking,
            eye_enabled,
            plugins_changed,
            watch_available,
            scope,
            workers,
            outbox,
        }
    }

    /// Runs one started operation on behalf of this device.
    ///
    /// It runs on its own task: a running operation outlives a short drop of
    /// the connection, and its result goes out on whichever one is current.
    fn operate(
        &self,
        operation: w::DeviceOperation,
        cancel: CancellationToken,
        live: &Session<'_>,
    ) {
        let operations = live.state.operations.clone();
        let slot = operations.slots.clone().try_acquire_owned();
        let executor = operations::Executor::from(self);
        tokio::spawn(async move {
            let run = async {
                if slot.is_err() {
                    return device_result(operation, Err(anyhow::anyhow!("device is busy")));
                }
                executor.execute(operation).await
            };
            tokio::select! {
                () = cancel.cancelled() => {}
                result = run => operations.finish(result),
            }
        });
    }

    /// What this device declares, recomputed whole from its sources: what it
    /// perceives by itself, the tools of the work folder, what the body offers,
    /// then what each plugin offers. Every one of them changes on its own, so
    /// nothing is added or removed in place: the list is built again and only a
    /// difference reaches the host.
    pub(super) fn refresh_capabilities(&mut self, watch_available: bool) -> Declared {
        let eyes = self.access.borrow().eyes;
        let mut capabilities = Vec::new();
        if eyes && watch_available {
            capabilities.push(sense_capability());
        }
        if let Some(workspace) = &self.workspace {
            capabilities.extend(workspace.specs());
        }
        let status = self.renderer.as_ref().map(Renderer::status);
        if let Some(watcher) = status {
            let status = watcher.borrow();
            if status.available() {
                capabilities.extend(crate::body::capabilities(&self.assets, &status));
            }
        }
        let plugins = self
            .plugins
            .iter()
            .flat_map(crate::plugins::ClientPlugin::capabilities);
        let (capabilities, left_out) = declared(capabilities, plugins);
        if left_out {
            tracing::warn!(
                limit = MAX_DECLARED,
                "the plugins offer more capabilities than one device may declare"
            );
        }
        if capabilities == self.device.capabilities {
            return Declared {
                changed: false,
                left_out,
            };
        }
        self.device.capabilities = capabilities;
        Declared {
            changed: true,
            left_out,
        }
    }
}

/// What asking the body and the plugins for their capabilities did.
pub(super) struct Declared {
    /// This device declares something else now, so the host has to hear it.
    pub(super) changed: bool,
    /// The plugins offered more tools than one device may declare, and the
    /// rest were left out rather than costing it the body and the folder.
    pub(super) left_out: bool,
}

/// The most capabilities one device may declare. The host refuses a longer
/// declaration whole (`apps/ene-host/src/device/grants.rs`), which would take
/// the body, the eyes and the work folder down with the plugin that overflowed,
/// so the plugin tools are the ones that give way.
pub(super) const MAX_DECLARED: usize = 128;

/// What this device declares: what it perceives, the tools of the open work
/// folder, what the body offers, then what each plugin offers. Plugins past
/// [`MAX_DECLARED`] are left out, which the caller reports.
fn declared(
    mut capabilities: Vec<w::Capability>,
    plugins: impl Iterator<Item = w::Capability>,
) -> (Vec<w::Capability>, bool) {
    let mut left_out = false;
    for capability in plugins {
        if capabilities.len() >= MAX_DECLARED {
            left_out = true;
            continue;
        }
        capabilities.push(capability);
    }
    (capabilities, left_out)
}

/// Sends what this device queued, and a ping between, until the session
/// lets go of its queue or the connection fails.
async fn write(
    mut send: connectrpc::client::BidiSendHalf<w::DeviceMessage>,
    mut queued: mpsc::UnboundedReceiver<w::DeviceMessage>,
) {
    let mut ping = tokio::time::interval(PING);
    loop {
        let message = tokio::select! {
            message = queued.recv() => match message {
                Some(message) => message,
                None => return,
            },
            _ = ping.tick() => operations::message(w::device_message::Payload::Ping(Box::default())),
        };
        if send.send(message).await.is_err() {
            return;
        }
    }
}

/// Runs `drop` when the guard goes out of scope.
fn scopeguard(drop: impl FnOnce()) -> impl Drop {
    struct Guard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Guard<F> {
        fn drop(&mut self) {
            if let Some(drop) = self.0.take() {
                drop();
            }
        }
    }
    Guard(Some(drop))
}

impl Session<'_> {
    /// Tells the host this device's newest declaration on the same connection.
    pub(super) fn publish_device(&self, device: &w::DeviceHello) {
        let hello = w::device_message::Payload::Hello(Box::new(device.clone()));
        let _closed = self.outbox.send(operations::message(hello));
    }

    fn sync_avatar(&self, snapshot: &w::Snapshot) {
        if let Some(avatars) = &self.state.avatars {
            avatars.snapshot(snapshot, Some(&self.clients.state));
        }
    }

    /// Applies one event from the host subscription stream.
    async fn subscribed(&mut self, event: w::Event) -> Result<()> {
        match event.payload.as_ref() {
            Some(Payload::Activation(entry)) => {
                self.state
                    .activation
                    .send_if_modified(|active| upsert_activation(active, (**entry).clone()));
            }
            Some(Payload::Snapshot(snapshot)) => {
                self.eye_enabled.send_if_modified(|current| {
                    let enabled = eyes_granted(snapshot, &self.device);
                    let changed = enabled != *current;
                    *current = enabled;
                    changed
                });
                self.state.activation.send_if_modified(|active| {
                    if *active == snapshot.activations {
                        return false;
                    }
                    active.clone_from(&snapshot.activations);
                    true
                });
                self.sync_avatar(snapshot);
            }
            _ => {}
        }
        self.state.updates.send(Update::Event(event)).await?;
        Ok(())
    }
}

/// Whether this device declares a sense, so the host may keep watches for it.
fn declares_eyes(device: &w::DeviceHello) -> bool {
    device.capabilities.iter().any(|cap| cap.sense)
}

/// Whether the person granted this device's sense on the host.
fn eyes_granted(snapshot: &w::Snapshot, device: &str) -> bool {
    snapshot
        .devices
        .iter()
        .find(|entry| entry.id == device)
        .is_some_and(|entry| {
            entry
                .capabilities
                .iter()
                .any(|cap| cap.granted && cap.capability.sense)
        })
}

async fn renderer_changed(status: &mut Option<watch::Receiver<crate::overlay::renderer::Status>>) {
    match status {
        Some(watcher) => {
            if watcher.changed().await.is_err() {
                *status = None;
            }
        }
        None => std::future::pending().await,
    }
}

/// Adds, replaces or ignores an activation, returning whether it changed.
pub(super) fn upsert_activation(active: &mut Vec<w::Activation>, entry: w::Activation) -> bool {
    if let Some(previous) = active
        .iter_mut()
        .find(|current| current.companion_id == entry.companion_id)
    {
        if *previous == entry {
            return false;
        }
        *previous = entry;
    } else {
        active.push(entry);
        active.sort_by(|left, right| left.companion_id.cmp(&right.companion_id));
    }
    true
}

pub(crate) fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// The subscription this device opens for every activation.
pub(super) fn subscription(device_id: &str) -> w::AudioSubscription {
    w::AudioSubscription {
        device_id: device_id.into(),
        ..Default::default()
    }
}

#[cfg(test)]
mod access_tests {
    use super::*;

    fn declared(capabilities: Vec<w::Capability>) -> w::DeviceHello {
        w::DeviceHello {
            id: "desk".into(),
            capabilities,
            ..Default::default()
        }
    }

    fn granted(capabilities: Vec<(w::Capability, bool)>) -> w::Snapshot {
        w::Snapshot {
            devices: vec![w::Device {
                id: "desk".into(),
                capabilities: capabilities
                    .into_iter()
                    .map(|(capability, granted)| w::DeviceCapability {
                        capability: Some(capability).into(),
                        granted,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// The eyes are what a capability says it is, not what it is called: a sense
    /// declared and granted is the eyes, and an ordinary capability of any name
    /// is not.
    #[test]
    fn the_eyes_are_a_granted_sense() {
        assert!(declares_eyes(&declared(vec![sense_capability()])));
        let ordinary = w::Capability {
            name: "eye.sense".into(),
            ..Default::default()
        };
        assert!(
            !declares_eyes(&declared(vec![ordinary])),
            "a name alone perceives nothing"
        );
        assert!(eyes_granted(
            &granted(vec![(sense_capability(), true)]),
            "desk"
        ));
        assert!(!eyes_granted(
            &granted(vec![(sense_capability(), false)]),
            "desk"
        ));
        assert!(!eyes_granted(&granted(Vec::new()), "desk"));
        assert!(
            !eyes_granted(&granted(Vec::new()), "another desk"),
            "another device's sense is not this one's"
        );
    }
}

#[cfg(test)]
mod declaration_tests {
    use super::*;

    /// What the body offers, which lasts no longer than the connection it was
    /// declared on.
    fn body() -> Vec<w::Capability> {
        ["body.motion", "body.look_at"]
            .iter()
            .map(|name| w::Capability {
                name: (*name).into(),
                immediate: true,
                ..Default::default()
            })
            .collect()
    }

    fn sense() -> w::Capability {
        sense_capability()
    }

    fn plugin_tools(count: usize) -> Vec<w::Capability> {
        (0..count)
            .map(|index| w::Capability {
                name: format!("plugin.computer-use.tool{index}"),
                group: "plugin.computer-use".into(),
                immediate: true,
                ..Default::default()
            })
            .collect()
    }

    /// What the sources declare, in the order the device declares them.
    fn sources(plugins: Vec<w::Capability>) -> (Vec<w::Capability>, bool) {
        let mut capabilities = vec![sense()];
        capabilities.extend(body());
        declared(capabilities, plugins.into_iter())
    }

    /// A plugin's tools are declared while it is on, and gone once it is off:
    /// the declaration is built from its sources, so a stopped plugin's tools
    /// are simply not among them.
    #[test]
    fn turning_a_plugin_off_takes_its_capabilities_out_of_the_declaration() {
        let on = sources(plugin_tools(3));
        assert_eq!(on.0.len(), 6);
        assert_eq!(
            on.0.iter()
                .filter(|capability| capability.group == "plugin.computer-use")
                .count(),
            3
        );
        assert!(!on.1);
        let off = sources(Vec::new());
        assert!(
            off.0
                .iter()
                .all(|capability| capability.group != "plugin.computer-use"),
            "a stopped plugin is not declared"
        );
        assert_eq!(off.0.len(), 3, "the sense and the body stay");
    }

    /// One plugin cannot cost the device its body, sense and work folder by
    /// pushing the declaration past what the host accepts.
    #[test]
    fn plugin_capabilities_past_the_limit_are_left_out_not_the_body() {
        let (capabilities, left_out) = sources(plugin_tools(MAX_DECLARED));
        assert!(left_out);
        assert_eq!(capabilities.len(), MAX_DECLARED);
        assert_eq!(capabilities[1].name, "body.motion");
        assert_eq!(
            capabilities
                .iter()
                .filter(|capability| capability.group == "plugin.computer-use")
                .count(),
            MAX_DECLARED - 3
        );
    }
}
