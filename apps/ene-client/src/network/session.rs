//! One host connection: the handles it borrows, the channels it owns, and the
//! loop that turns the host's event and device streams into updates.

use super::*;
type ScreenState = std::sync::Arc<tokio::sync::Mutex<Option<crate::computer::Frame>>>;

pub(super) struct Session<'a> {
    pub(super) clients: Clients,
    pub(super) state: &'a mut ConnectionState,
    pub(super) local: bool,
    pub(super) device: String,
    pub(super) speaking: watch::Sender<bool>,
    pub(super) eye_enabled: watch::Sender<bool>,
    pub(super) plugins_changed: watch::Sender<std::sync::Arc<[crate::plugins::ClientPlugin]>>,
    pub(super) frames: HashMap<SubscriptionId, ScreenState>,
    pub(super) scope: CancellationToken,
    pub(super) capture_scope: CancellationToken,
    pub(super) capture_job: Option<tokio::task::AbortHandle>,
    pub(super) workers: tokio::task::JoinSet<()>,
    operation_slots: std::sync::Arc<tokio::sync::Semaphore>,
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
        self.refresh_body_capabilities();
        let device = clients.register_device(self.device.clone()).await?.id;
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
            .operations(subscription(&live.device, 0))
            .await?;
        live.sync_avatar(snapshot);
        live.state.updates.send(Update::Connection(true)).await?;
        live.state.updates.send(Update::Event(first)).await?;
        loop {
            tokio::select! {
                () = live.scope.cancelled() => return Ok(()),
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
                    self.operate(operation, &mut live).await?;
                }
                () = renderer_changed(&mut avatar_status) => {
                    if self.refresh_body_capabilities() {
                        live.clients.register_device(self.device.clone()).await?;
                    }
                }
                _ = live.workers.join_next(), if !live.workers.is_empty() => {}
            }
        }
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
        let mut workers = tokio::task::JoinSet::new();
        workers.spawn(audio_worker(
            clients.clone(),
            device.clone(),
            speaking.subscribe(),
            state.updates.clone(),
            scope.clone(),
        ));
        workers.spawn(observe_enabled(
            clients.clone(),
            device.clone(),
            observation::Sources {
                active: state.activation.subscribe(),
                enabled: eye_state,
                plugins,
                watch: self.watch.clone(),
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
            capture_scope: scope.child_token(),
            capture_job: None,
            workers,
            operation_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(8)),
        })
    }

    /// Claims one device operation and answers it on behalf of this device.
    async fn operate(
        &mut self,
        operation: w::DeviceOperation,
        live: &mut Session<'_>,
    ) -> Result<()> {
        let generation = operation.generation;
        let claimed = live
            .clients
            .device
            .claim(w::DeviceClaim {
                device_id: live.device.clone(),
                generation,
                operation_id: operation.id,
                ..Default::default()
            })
            .await;
        let Ok(claimed) = claimed else {
            return Ok(());
        };
        let command = claimed.into_owned();
        if command.capability == "desktop.input" && crate::computer::portal_session() {
            self.capture(command, generation, live).await;
            return Ok(());
        }
        let Some(subscription) = SubscriptionId::from_generation(generation) else {
            return Ok(());
        };
        let executor = operations::Executor::from(&*self);
        let frame = live.frames.entry(subscription).or_default().clone();
        let mut active = live.state.activation.subscribe();
        let device = live.device.clone();
        let clients = live.clients.clone();
        let slot = live.operation_slots.clone().try_acquire_owned();
        live.workers.spawn(async move {
            let result = if let Ok(_slot) = slot {
                let run = async {
                    if command.capability == "desktop.input" {
                        let mut frame = frame.lock().await;
                        executor.execute(command.clone(), &device, &mut frame).await
                    } else {
                        executor.execute(command.clone(), &device, &mut None).await
                    }
                };
                tokio::select! {
                    biased;
                    _ = active.wait_for(|entries| !entries.iter().any(|entry| entry.generation == generation && entry.device_id == device)) => {
                        device_result(command.clone(), &device, Err(anyhow::anyhow!("activation changed")))
                    },
                    result = run => result,
                }
            } else {
                device_result(command, &device, Err(anyhow::anyhow!("device is busy")))
            };
            let _stale = clients.device.complete(result).await;
        });
        Ok(())
    }

    /// Runs one `desktop.input` operation, or rejects it while a capture is busy.
    async fn capture(
        &mut self,
        command: w::DeviceOperation,
        generation: u64,
        live: &mut Session<'_>,
    ) {
        let enabled = self
            .device
            .capabilities
            .iter()
            .any(|cap| cap.name == command.capability);
        if !enabled
            || live
                .capture_job
                .as_ref()
                .is_some_and(|job| !job.is_finished())
        {
            let result = device_result(
                command,
                &live.device,
                Err(anyhow::anyhow!("capture unavailable")),
            );
            let _stale = live.clients.device.complete(result).await;
            return;
        }
        let cancel = live.capture_scope.clone();
        let mut active = live.state.activation.subscribe();
        let clients = live.clients.clone();
        let device = live.device.clone();
        live.capture_job = Some(live.workers.spawn(async move {
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(anyhow::anyhow!("capture cancelled")),
                _ = active.wait_for(|entries| !entries.iter().any(|active| active.generation == generation)) => Err(anyhow::anyhow!("activation changed")),
                result = async {
                    let args = serde_json::from_str(&command.arguments_json)?;
                    crate::computer::execute(&mut None, command.run_id.clone(), args).await
                } => result,
            };
            let _stale = clients.device.complete(device_result(command, &device, result)).await;
        }));
    }

    fn refresh_body_capabilities(&mut self) -> bool {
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
                        .filter_map(crate::plugins::ClientPlugin::capability),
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

impl Session<'_> {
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

async fn renderer_changed(status: &mut Option<watch::Receiver<crate::renderer::Status>>) {
    match status {
        Some(watcher) => {
            if watcher.changed().await.is_err() {
                *status = None;
            }
        }
        None => std::future::pending().await,
    }
}

/// Drops the frames of subscriptions that are no longer active on this device.
fn prune_frames(
    frames: &mut HashMap<SubscriptionId, ScreenState>,
    activated: &watch::Sender<Vec<w::Activation>>,
    device: &str,
) {
    let activated = activated.borrow();
    frames.retain(|subscription, _| {
        activated.iter().any(|active| {
            SubscriptionId::from_generation(active.generation) == Some(*subscription)
                && active.device_id == device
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

/// The audio subscription this device opens for one activation generation.
pub(super) fn subscription(device_id: &str, generation: u64) -> w::AudioSubscription {
    w::AudioSubscription {
        device_id: device_id.into(),
        generation,
        ..Default::default()
    }
}
