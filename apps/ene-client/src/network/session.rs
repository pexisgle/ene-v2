//! One host connection: the handles it borrows, the channels it owns, and the
//! loop that turns the host's event and device streams into updates.

use super::*;
use crate::renderer::ModelSources;

/// What [`Network::run`] lends to one connection attempt.
pub(super) struct Session<'a> {
    pub(super) clients: Clients,
    pub(super) updates: &'a mpsc::Sender<Update>,
    pub(super) requests: &'a mut mpsc::Receiver<Action>,
    pub(super) installed: &'a mut HashMap<String, String>,
    pub(super) local: bool,
    pub(super) speaker: &'a mut bool,
    pub(super) activation: &'a watch::Sender<Vec<w::Activation>>,
}

/// The state one host connection owns while [`Network::connected`] drives it.
///
/// The borrowed half arrives from [`Network::run`]; the channels, frames and
/// workers are created for this connection and drop with it.
type ScreenState = std::sync::Arc<tokio::sync::Mutex<Option<crate::computer::Frame>>>;

pub(super) struct Live<'a> {
    pub(super) clients: Clients,
    pub(super) updates: &'a mpsc::Sender<Update>,
    pub(super) requests: &'a mut mpsc::Receiver<Action>,
    pub(super) installed: &'a mut HashMap<String, String>,
    pub(super) local: bool,
    pub(super) speaker: &'a mut bool,
    pub(super) activation: &'a watch::Sender<Vec<w::Activation>>,
    pub(super) device: String,
    pub(super) activated: watch::Receiver<Vec<w::Activation>>,
    pub(super) speaking: watch::Sender<bool>,
    pub(super) eye_enabled: watch::Sender<bool>,
    pub(super) plugins_changed: watch::Sender<std::sync::Arc<[crate::plugins::ClientPlugin]>>,
    pub(super) frames: HashMap<SubscriptionId, ScreenState>,
    pub(super) scope: CancellationToken,
    pub(super) capture_scope: CancellationToken,
    pub(super) capture_job: Option<tokio::task::AbortHandle>,
    pub(super) workers: tokio::task::JoinSet<()>,
    avatar_status: Option<watch::Receiver<crate::renderer::Status>>,
    operation_slots: std::sync::Arc<tokio::sync::Semaphore>,
}

impl Network {
    /// Registers this device, attaches the session, then pumps host traffic
    /// until the connection closes.
    ///
    /// Returns `Ok` when the connection ended because this desktop closed it,
    /// which is what stops [`Network::run`] from retrying.
    pub(super) async fn connected(&mut self, args: Session<'_>) -> Result<()> {
        self.refresh_body_capabilities();
        let registered = args
            .clients
            .device
            .register_device(w::DeviceChange {
                mutation: mutation(0),
                device: Some(self.device.clone()).into(),
                ..Default::default()
            })
            .await?
            .into_owned();
        let mut stream = args
            .clients
            .state
            .subscribe(w::SubscribeRequest::default())
            .await?;
        let Some(first) = stream.message::<w::Event>().await? else {
            anyhow::bail!("host subscription closed");
        };
        let w::Event {
            payload: Some(Payload::Snapshot(snapshot)),
            ..
        } = first.to_owned_message()
        else {
            anyhow::bail!("host did not send an initial snapshot");
        };
        let scope = self.stop.child_token();
        let _close = scope.clone().drop_guard();
        let mut live = self
            .attach(args, registered.id.clone(), &snapshot, scope)
            .await?;
        let mut operations = live
            .clients
            .device
            .operations(subscription(&registered.id, 0))
            .await?;
        self.sync_avatar(&snapshot, &mut live).await;
        live.updates.send(Update::Connection(true)).await?;
        live.updates
            .send(Update::Event(first.to_owned_message()))
            .await?;
        loop {
            tokio::select! {
                () = live.scope.cancelled() => return Ok(()),
                req = live.requests.recv() => {
                    let Some(req) = req else { return Ok(()) };
                    super::requests::request(self, req, &mut live).await?;
                }
                event = stream.message::<w::Event>() => {
                    let event = event?.context("host subscription closed")?.to_owned_message();
                    self.subscribed(event, &mut live).await?;
                }
                operation = operations.message::<w::DeviceOperation>() => {
                    let operation = operation?.context("device stream closed")?.to_owned_message();
                    self.operate(operation, &mut live).await?;
                }
                status = renderer_changed(&mut live.avatar_status) => {
                    if status.is_some() {
                        self.refresh_body_capabilities();
                        if self.renderer.as_ref().is_none_or(|renderer| !renderer.available()) {
                            live.installed.clear();
                        }
                        live.clients.device.register_device(w::DeviceChange {
                            mutation: mutation(0), device: Some(self.device.clone()).into(), ..Default::default()
                        }).await?;
                    }
                }
                _ = live.workers.join_next(), if !live.workers.is_empty() => {}
            }
        }
    }

    /// Activates every companion, then opens the channels and workers this
    /// connection runs on.
    ///
    /// The returned [`Live`] borrows from `session`, not from the network, so
    /// the connection loop may keep driving `&mut self` while it runs.
    async fn attach<'s>(
        &self,
        session: Session<'s>,
        device: String,
        snapshot: &w::Snapshot,
        scope: CancellationToken,
    ) -> Result<Live<'s>> {
        let mut activations = snapshot.activations.clone();
        for companion in &snapshot.companions {
            if !activations
                .iter()
                .any(|active| active.companion_id == companion.id)
            {
                activations.push(activate(&session.clients, &device, &companion.id, true).await?);
            }
        }
        session.activation.send_replace(activations);
        let activated = session.activation.subscribe();
        let (speaking, _) = watch::channel(*session.speaker);
        let (eye_enabled, eye_state) = watch::channel(eyes_granted(snapshot, &device));
        let (plugins_changed, plugins) = watch::channel(self.plugins.clone());
        let mut workers = tokio::task::JoinSet::new();
        workers.spawn(audio_worker(
            session.clients.clone(),
            device.clone(),
            speaking.subscribe(),
            session.updates.clone(),
            scope.clone(),
        ));
        workers.spawn(observe_enabled(
            session.clients.clone(),
            device.clone(),
            observation::Sources {
                active: activated.clone(),
                enabled: eye_state,
                plugins,
                watch: self.watch.clone(),
            },
            scope.clone(),
        ));
        Ok(Live {
            clients: session.clients,
            updates: session.updates,
            requests: session.requests,
            installed: session.installed,
            local: session.local,
            speaker: session.speaker,
            activation: session.activation,
            device,
            activated,
            speaking,
            eye_enabled,
            plugins_changed,
            frames: HashMap::new(),
            scope: scope.clone(),
            capture_scope: scope.child_token(),
            capture_job: None,
            workers,
            avatar_status: self.renderer.as_ref().map(Renderer::status),
            operation_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(8)),
        })
    }

    /// Applies one event from the host subscription stream.
    async fn subscribed(&mut self, event: w::Event, live: &mut Live<'_>) -> Result<()> {
        match event.payload.as_ref() {
            Some(Payload::Activation(entry)) => {
                live.activation
                    .send_if_modified(|active| upsert_activation(active, (**entry).clone()));
            }
            Some(Payload::Snapshot(snapshot)) => {
                live.eye_enabled.send_if_modified(|current| {
                    let enabled = eyes_granted(snapshot, &live.device);
                    let changed = enabled != *current;
                    *current = enabled;
                    changed
                });
                live.activation.send_if_modified(|active| {
                    if *active == snapshot.activations {
                        return false;
                    }
                    active.clone_from(&snapshot.activations);
                    true
                });
                self.sync_avatar(snapshot, live).await;
            }
            _ => {}
        }
        prune_frames(&mut live.frames, &live.activated, &live.device);
        live.updates.send(Update::Event(event)).await?;
        Ok(())
    }

    /// Claims one device operation and answers it on behalf of this device.
    async fn operate(&mut self, operation: w::DeviceOperation, live: &mut Live<'_>) -> Result<()> {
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
        let mut active = live.activated.clone();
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
    async fn capture(&mut self, command: w::DeviceOperation, generation: u64, live: &mut Live<'_>) {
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
        let mut active = live.activated.clone();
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

    fn refresh_body_capabilities(&mut self) {
        self.device
            .capabilities
            .retain(|capability| !capability.name.starts_with("body."));
        if let Some(renderer) = self
            .renderer
            .as_ref()
            .filter(|renderer| renderer.available())
        {
            let status = renderer.status();
            let status = status.borrow();
            self.device
                .capabilities
                .extend(crate::body::capabilities(&self.assets, &status));
            self.device.capabilities.extend(
                self.plugins
                    .iter()
                    .filter_map(crate::plugins::ClientPlugin::capability),
            );
        }
    }

    /// Pushes the current companions into the avatar renderer.
    async fn sync_avatar(&self, snapshot: &w::Snapshot, live: &mut Live<'_>) {
        if let Some(renderer) = self
            .renderer
            .as_ref()
            .filter(|renderer| renderer.available())
        {
            let downloaded = if live.local || self.avatar_model.is_some() {
                HashMap::new()
            } else {
                avatar_models::resolve(&live.clients, snapshot).await
            };
            let sources = ModelSources {
                assets: &self.assets,
                local: live.local,
                scale: self.avatar_scale,
                override_model: self.avatar_model.as_deref(),
                downloaded: &downloaded,
            };
            let _result = renderer.sync(snapshot, live.installed, sources).await;
        }
    }
}

fn eyes_granted(snapshot: &w::Snapshot, device: &str) -> bool {
    snapshot
        .devices
        .iter()
        .find(|entry| entry.id == device)
        .is_some_and(|entry| {
            entry.eyes_enabled
                && entry
                    .capabilities
                    .iter()
                    .any(|capability| capability.name == "eye.watch")
        })
}

async fn renderer_changed(
    status: &mut Option<watch::Receiver<crate::renderer::Status>>,
) -> Option<()> {
    if let Some(watcher) = status {
        if watcher.changed().await.is_ok() {
            return Some(());
        }
        *status = None;
        return Some(());
    }
    std::future::pending().await
}

/// Drops the frames of subscriptions that are no longer active on this device.
fn prune_frames(
    frames: &mut HashMap<SubscriptionId, ScreenState>,
    activated: &watch::Receiver<Vec<w::Activation>>,
    device: &str,
) {
    frames.retain(|subscription, _| {
        activated.borrow().iter().any(|active| {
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
