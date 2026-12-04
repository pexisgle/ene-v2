//! One host connection: the handles it borrows, the channels it owns, and the
//! loop that turns the host's event and device streams into updates.

use super::*;
use std::num::NonZeroU64;

type ScreenState = std::sync::Arc<tokio::sync::Mutex<Option<crate::computer::Frame>>>;

pub(super) struct Session<'a> {
    pub(super) clients: Clients,
    pub(super) state: &'a mut ConnectionState,
    pub(super) local: bool,
    pub(super) device: String,
    pub(super) speaking: watch::Sender<bool>,
    pub(super) eye_enabled: watch::Sender<bool>,
    pub(super) plugins_changed: watch::Sender<std::sync::Arc<[crate::plugins::ClientPlugin]>>,
    pub(super) frames: HashMap<NonZeroU64, ScreenState>,
    pub(super) scope: CancellationToken,
    portal_slot: std::sync::Arc<tokio::sync::Semaphore>,
    pub(super) workers: tokio::task::JoinSet<()>,
    operation_slots: std::sync::Arc<tokio::sync::Semaphore>,
    device_sync: watch::Sender<Option<w::Device>>,
}

impl Network {
    /// Registers this device, attaches the session, then pumps host traffic
    /// until the connection closes.
    ///
    /// Returns `Ok` when the connection ended because this desktop closed it,
    /// which is what stops [`Network::run`] from retrying.
    pub(super) async fn connected(
        &mut self,
        clients: Clients,
        local: bool,
        state: &mut ConnectionState,
    ) -> Result<()> {
        let mut avatar_status = self.renderer.as_ref().map(Renderer::status);
        let (device, watch_available) = self.register_session(&clients, &state.updates).await?;
        let mut stream = clients
            .state
            .subscribe(w::SubscribeRequest::default())
            .await?;
        let first = stream
            .message::<w::Event>()
            .await?
            .context("host subscription closed")?
            .to_owned_message();
        let Some(Payload::Snapshot(snapshot)) = first.payload.as_ref() else {
            anyhow::bail!("host did not send an initial snapshot");
        };
        let mut live = self.attach(clients, local, state, device, snapshot).await?;
        let _close = live.scope.clone().drop_guard();
        let mut operations = live
            .clients
            .device
            .operations(subscription(&live.device))
            .await?;
        live.sync_avatar(snapshot);
        live.state.updates.send(Update::Connection(true)).await?;
        live.state.updates.send(Update::Event(first)).await?;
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
                operation = operations.message::<w::DeviceOperation>() => {
                    let operation = operation?.context("device stream closed")?.to_owned_message();
                    self.operate(operation, &mut live);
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

    async fn register_session(
        &mut self,
        clients: &Clients,
        updates: &mpsc::Sender<Update>,
    ) -> Result<(String, bool)> {
        let watch_available = tokio::task::spawn_blocking(watch_supported).await?;
        updates
            .send(Update::WatchAvailable(watch_available))
            .await?;
        self.declare_access(watch_available);
        self.refresh_body_capabilities();
        let device = clients.register_device(self.device.clone()).await?.id;
        Ok((device, watch_available))
    }

    fn declare_access(&mut self, watch_available: bool) {
        let access = self.access.borrow_and_update();
        access.declare(&mut self.device, watch_available);
        if !access.eyes {
            self.watch.lock().take();
        }
    }

    /// Applies a local access change without waiting for the host round-trip.
    fn update_access(&mut self, live: &mut Session<'_>, watch_available: bool) {
        self.declare_access(watch_available);
        if !self.device.eyes_enabled {
            live.eye_enabled.send_replace(false);
        }
        live.frames.clear();
        live.publish_device(&self.device);
    }

    async fn attach<'s>(
        &self,
        clients: Clients,
        local: bool,
        state: &'s mut ConnectionState,
        device: String,
        snapshot: &w::Snapshot,
    ) -> Result<Session<'s>> {
        let mut activations = snapshot.activations.clone();
        for companion in &snapshot.companions {
            if !activations
                .iter()
                .any(|active| active.companion_id == companion.id)
            {
                activations.push(activate(&clients, &device, &companion.id, true).await?);
            }
        }
        state.activation.send_replace(activations);
        let scope = self.stop.child_token();
        let (speaking, _) = watch::channel(self.speaker);
        let (eye_enabled, eye_state) = watch::channel(eyes_granted(snapshot, &device));
        let (plugins_changed, plugins) = watch::channel(self.plugins.clone());
        let (device_sync, pending_device) = watch::channel(None::<w::Device>);
        let mut workers = tokio::task::JoinSet::new();
        workers.spawn(register_devices(
            clients.clone(),
            pending_device,
            eye_enabled.clone(),
        ));
        workers.spawn(audio_worker(
            clients.clone(),
            device.clone(),
            speaking.subscribe(),
            state.updates.clone(),
            scope.clone(),
        ));
        workers.spawn(observe_enabled(
            clients.device.clone(),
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
        Ok(Session {
            clients,
            state,
            local,
            device,
            speaking,
            eye_enabled,
            plugins_changed,
            frames: HashMap::new(),
            scope: scope.clone(),
            portal_slot: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            workers,
            operation_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(8)),
            device_sync,
        })
    }

    /// Claims one device operation and answers it on behalf of this device.
    ///
    /// The claim, the work and the completion all run in a worker, so the
    /// connection loop keeps reading the host's streams meanwhile.
    fn operate(&mut self, operation: w::DeviceOperation, live: &mut Session<'_>) {
        let generation = operation.generation;
        let Some(subscription) = NonZeroU64::new(generation) else {
            return;
        };
        let is_input = operation.capability == "desktop.input";
        let frame = is_input.then(|| live.frames.entry(subscription).or_default().clone());
        let slots = if is_input && crate::computer::portal_session() {
            &live.portal_slot
        } else {
            &live.operation_slots
        };
        let slot = slots.clone().try_acquire_owned();
        let scope = live.scope.clone();
        let input = if self.access.has_changed().unwrap_or(true) {
            None
        } else {
            self.access.borrow().input.clone()
        };
        let active = live.state.activation.subscribe();
        let device = live.device.clone();
        let clients = live.clients.clone();
        let executor = operations::Executor::from(&*self);
        live.workers.spawn(async move {
            let claimed = clients
                .device
                .claim(w::DeviceClaim {
                    device_id: device.clone(),
                    generation,
                    operation_id: operation.id,
                    ..Default::default()
                })
                .await;
            let Ok(claimed) = claimed else {
                return;
            };
            let command = claimed.into_owned();
            let result = if let Ok(_slot) = slot {
                let run = async {
                    let Some(frame) = frame else {
                        return executor.execute(command.clone(), &device).await;
                    };
                    let result = async {
                        let input = input.context("desktop input disabled")?;
                        let permitted = input_permit(scope, input.clone(), active.clone(), device.clone(), generation);
                        let mut frame = frame.lock().await;
                        let args = serde_json::from_str(&command.arguments_json)?;
                        tokio::select! {
                            biased;
                            () = input.cancelled() => anyhow::bail!("desktop input disabled"),
                            result = crate::computer::execute(&mut frame, command.run_id.clone(), args, permitted) => result,
                        }
                    }.await;
                    device_result(command.clone(), &device, result)
                };
                let mut changes = active.clone();
                tokio::select! {
                    biased;
                    _ = changes.wait_for(|entries| !entries.iter().any(|entry| entry.generation == generation && entry.device_id == device)) => {
                        device_result(command.clone(), &device, Err(anyhow::anyhow!("activation changed")))
                    },
                    result = run => result,
                }
            } else {
                device_result(command, &device, Err(anyhow::anyhow!("device is busy")))
            };
            let _stale = clients.device.complete(result).await;
        });
    }

    pub(super) fn refresh_body_capabilities(&mut self) -> bool {
        let mut capabilities: Vec<_> = self
            .device
            .capabilities
            .iter()
            .filter(|capability| !capability.name.starts_with("body."))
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

fn input_permit(
    scope: CancellationToken,
    opt_in: CancellationToken,
    active: watch::Receiver<Vec<w::Activation>>,
    device: String,
    generation: u64,
) -> impl Fn() -> bool + Send + 'static {
    move || {
        !scope.is_cancelled()
            && !opt_in.is_cancelled()
            && active
                .borrow()
                .iter()
                .any(|entry| entry.generation == generation && entry.device_id == device)
    }
}

impl Session<'_> {
    /// Hands the newest device snapshot to the registration worker.
    pub(super) fn publish_device(&self, device: &w::Device) {
        self.device_sync.send_replace(Some(device.clone()));
    }

    fn sync_avatar(&self, snapshot: &w::Snapshot) {
        if let Some(avatars) = &self.state.avatars {
            avatars.snapshot(snapshot, (!self.local).then_some(&self.clients.state));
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
        prune_frames(&mut self.frames, &self.state.activation, &self.device);
        self.state.updates.send(Update::Event(event)).await?;
        Ok(())
    }
}

fn eyes_granted(snapshot: &w::Snapshot, device: &str) -> bool {
    snapshot
        .devices
        .iter()
        .find(|entry| entry.id == device)
        .is_some_and(device_can_watch)
}

pub(super) fn device_can_watch(device: &w::Device) -> bool {
    device.eyes_enabled
        && device
            .capabilities
            .iter()
            .any(|cap| cap.name == "eye.watch")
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

/// Re-registers the device off the connection loop.
///
/// Registrations are serial and coalesced, so a burst of access and capability
/// changes leaves the host with the newest snapshot instead of racing.
async fn register_devices(
    clients: Clients,
    mut pending: watch::Receiver<Option<w::Device>>,
    eye_enabled: watch::Sender<bool>,
) {
    while pending.changed().await.is_ok() {
        let Some(device) = pending.borrow_and_update().clone() else {
            continue;
        };
        match clients.register_device(device).await {
            Ok(device) => {
                let _previous = eye_enabled.send_replace(device_can_watch(&device));
            }
            Err(error) => tracing::debug!(%error, "the device registration failed"),
        }
    }
}

/// Drops the frames of subscriptions that are no longer active on this device.
fn prune_frames(
    frames: &mut HashMap<NonZeroU64, ScreenState>,
    activated: &watch::Sender<Vec<w::Activation>>,
    device: &str,
) {
    let activated = activated.borrow();
    frames.retain(|subscription, _| {
        activated.iter().any(|active| {
            NonZeroU64::new(active.generation) == Some(*subscription) && active.device_id == device
        })
    });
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

/// Binds a companion to this device, unless the host already bound another.
pub(super) async fn activate(
    clients: &Clients,
    device: &str,
    companion: &str,
    only_if_unassigned: bool,
) -> Result<w::Activation> {
    Ok(clients
        .device
        .activate(w::ActivationRequest {
            mutation: mutation(0),
            device_id: device.into(),
            companion_id: companion.into(),
            only_if_unassigned,
            ..Default::default()
        })
        .await?
        .into_owned())
}

/// A mutation stamped with a fresh request key, so the host can deduplicate.
pub(crate) fn mutation(
    revision: i64,
) -> buffa::MessageField<w::Mutation, buffa::Inline<w::Mutation>> {
    Some(w::Mutation {
        request_key: id(),
        revision,
        ..Default::default()
    })
    .into()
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
        let mut device = w::Device::default();
        settings.borrow_and_update().declare(&mut device, true);
        assert!(device_can_watch(&device));
        ui.send_modify(|access| access.set(false, false));
        settings.borrow_and_update().declare(&mut device, true);
        assert!(!device_can_watch(&device));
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
            generation: 2,
            ..Default::default()
        };
        let (activations, receiver) = watch::channel(vec![active]);
        let permit = input_permit(
            CancellationToken::new(),
            CancellationToken::new(),
            receiver,
            "local".into(),
            2,
        );
        assert!(permit());
        let (release, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            wait.recv().unwrap();
            usize::from(permit())
        });
        activations.send_replace(vec![w::Activation {
            device_id: "other".into(),
            generation: 3,
            ..Default::default()
        }]);
        release.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), 0);
    }
}
