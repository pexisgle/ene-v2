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
        let watch_available = self.declare(&state.updates).await?;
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
        let mut live = self.attach(clients, state, outbox, snapshot);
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
                    self.update_access(&mut live, watch_available);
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
                    if self.refresh_body_capabilities() {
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

    /// Settles what this device declares before it says hello.
    async fn declare(&mut self, updates: &mpsc::Sender<Update>) -> Result<bool> {
        let watch_available = tokio::task::spawn_blocking(watch_supported).await?;
        updates
            .send(Update::WatchAvailable(watch_available))
            .await?;
        self.declare_access(watch_available);
        self.refresh_body_capabilities();
        Ok(watch_available)
    }

    fn hear(&self, message: w::HostMessage, live: &Session<'_>) {
        let operations = &live.state.operations;
        match message.payload {
            Some(Host::Operation(operation)) => operations.offered(*operation),
            Some(Host::Start(id)) => {
                let immediate = |capability: &str| {
                    capability == "desktop.input"
                        || self
                            .device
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

    fn declare_access(&mut self, watch_available: bool) {
        let access = self.access.borrow_and_update();
        access.declare(&mut self.device, watch_available);
        if !access.eyes {
            self.watch.lock().clear();
        }
    }

    /// Applies a local access change without waiting for the host round-trip.
    fn update_access(&mut self, live: &mut Session<'_>, watch_available: bool) {
        self.declare_access(watch_available);
        if !declares_eyes(&self.device) {
            live.eye_enabled.send_replace(false);
        }
        live.state.operations.forget_frames();
        live.publish_device(&self.device);
    }

    fn attach<'s>(
        &self,
        clients: Clients,
        state: &'s mut ConnectionState,
        outbox: mpsc::UnboundedSender<w::DeviceMessage>,
        snapshot: &w::Snapshot,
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
        let is_input = operation.capability == "desktop.input";
        let slots = if is_input && crate::computer::portal_session() {
            &operations.portal
        } else {
            &operations.slots
        };
        let slot = slots.clone().try_acquire_owned();
        let frame = is_input.then(|| operations.frame(&operation.companion_id));
        let input = if self.access.has_changed().unwrap_or(true) {
            None
        } else {
            self.access.borrow().input.clone()
        };
        let active = live.state.activation.subscribe();
        let device = live.device.clone();
        let executor = operations::Executor::from(self);
        tokio::spawn(async move {
            let run = async {
                if slot.is_err() {
                    return device_result(operation, Err(anyhow::anyhow!("device is busy")));
                }
                let Some(frame) = frame else {
                    return executor.execute(operation).await;
                };
                let result = async {
                    let input = input.context("desktop input disabled")?;
                    let permitted = input_permit(
                        cancel.clone(),
                        input.clone(),
                        active,
                        device,
                        operation.companion_id.clone(),
                    );
                    let mut frame = frame.lock().await;
                    let args = serde_json::from_str(&operation.arguments_json)?;
                    tokio::select! {
                        biased;
                        () = input.cancelled() => anyhow::bail!("desktop input disabled"),
                        result = crate::computer::execute(&mut frame, operation.run_id.clone(), args, permitted) => result,
                    }
                }
                .await;
                device_result(operation, result)
            };
            tokio::select! {
                () = cancel.cancelled() => {}
                result = run => operations.finish(result),
            }
        });
    }

    pub(super) fn refresh_body_capabilities(&mut self) -> bool {
        let mut capabilities: Vec<_> = self
            .device
            .capabilities
            .iter()
            .filter(|capability| !capability.immediate)
            .cloned()
            .collect();
        if let Some(watcher) = self.renderer.as_ref().map(Renderer::status) {
            let status = watcher.borrow();
            if status.available() {
                capabilities.extend(crate::body::capabilities(&self.assets, &status));
                capabilities.extend(
                    self.plugins
                        .iter()
                        .flat_map(crate::plugins::ClientPlugin::capabilities),
                );
            }
        }
        if capabilities == self.device.capabilities {
            return false;
        }
        self.device.capabilities = capabilities;
        true
    }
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

fn input_permit(
    cancel: CancellationToken,
    opt_in: CancellationToken,
    active: watch::Receiver<Vec<w::Activation>>,
    device: String,
    companion: String,
) -> impl Fn() -> bool + Send + 'static {
    move || {
        !cancel.is_cancelled()
            && !opt_in.is_cancelled()
            && active
                .borrow()
                .iter()
                .any(|entry| entry.companion_id == companion && entry.device_id == device)
    }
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

fn declares_eyes(device: &w::DeviceHello) -> bool {
    device
        .capabilities
        .iter()
        .any(|cap| cap.name == "eye.watch")
}

/// Whether the person granted this device's eyes on the host.
fn eyes_granted(snapshot: &w::Snapshot, device: &str) -> bool {
    snapshot
        .devices
        .iter()
        .find(|entry| entry.id == device)
        .is_some_and(|entry| {
            entry
                .capabilities
                .iter()
                .any(|cap| cap.granted && cap.capability.name == "eye.watch")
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

    #[test]
    fn offline_opt_out_is_used_by_the_next_registration() {
        let (ui, mut settings) = watch::channel(DeviceAccess::new(true, true));
        let old = settings.borrow().input.clone().unwrap();
        let mut device = w::DeviceHello::default();
        settings.borrow_and_update().declare(&mut device, true);
        assert!(declares_eyes(&device));
        ui.send_modify(|access| access.set(false, false));
        settings.borrow_and_update().declare(&mut device, true);
        assert!(!declares_eyes(&device));
        assert!(
            !device
                .capabilities
                .iter()
                .any(|cap| cap.name == "desktop.input")
        );
        ui.send_modify(|access| access.set(false, true));
        assert!(old.is_cancelled());
        assert!(!settings.borrow().input.as_ref().unwrap().is_cancelled());
    }

    #[test]
    fn a_worker_waiting_for_focus_cannot_submit_after_activation_moves() {
        let active = w::Activation {
            device_id: "local".into(),
            companion_id: "ene".into(),
            ..Default::default()
        };
        let (activations, receiver) = watch::channel(vec![active]);
        let permit = input_permit(
            CancellationToken::new(),
            CancellationToken::new(),
            receiver,
            "local".into(),
            "ene".into(),
        );
        assert!(permit());
        let (release, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            wait.recv().unwrap();
            usize::from(permit())
        });
        activations.send_replace(vec![w::Activation {
            device_id: "other".into(),
            companion_id: "ene".into(),
            ..Default::default()
        }]);
        release.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), 0);
    }
}
