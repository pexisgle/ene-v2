//! The desktop's link to the host.
//!
//! [`Network::run`] owns the retry loop: it dials the discovery file, keeps a
//! managed host alive when one is configured, and hands every established
//! connection to `session`. Work inside one connection is split by direction:
//! `session` drives what the host sends, `requests` what the desktop asks for,
//! and `actions` plus `settings` hold the host round-trips behind both.

mod actions;
mod avatar_models;
mod connection;
mod install;
mod observation;
mod operations;
mod requests;
mod session;
mod settings;
mod voice;

// The submodules reach this block through `use super::*`, so it carries the
// names they share: the wire types, the RPC clients and the result alias. A
// name that only one submodule uses belongs in that submodule instead.
use crate::overlay::renderer::Renderer;
use actions::call;
use anyhow::{Context, Result, ensure};
pub(crate) use avatar_models::AvatarModels;
use connection::{Clients, LocalHost};
pub(crate) use connection::{remote_endpoint, remote_path};
use connectrpc::client::{ClientConfig, HttpClient};
pub(crate) use ene_rpc::HostTarget;
use ene_rpc::{self as w, event::Payload};
use observation::observe_enabled;
pub(crate) use observation::{WatchState, supported as watch_supported, watch_capability};
use operations::device_result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
pub(crate) use session::id;
use session::{Session, subscription};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use voice::audio_worker;

pub(crate) fn capability_schema<T: schemars::JsonSchema>() -> Value {
    schemars::generate::SchemaSettings::draft2020_12()
        .with(|settings| {
            settings.inline_subschemas = true;
            settings.meta_schema = None;
        })
        .into_generator()
        .into_root_schema_for::<T>()
        .to_value()
}

/// Local opt-in. Each enablement gets a fresh token so an old operation cannot
/// regain permission when the switch is turned off and on again.
#[derive(Clone)]
pub(crate) struct DeviceAccess {
    pub(crate) eyes: bool,
    pub(crate) input: Option<CancellationToken>,
}

impl DeviceAccess {
    pub(crate) fn new(eyes: bool, input: bool) -> Self {
        Self {
            eyes,
            input: input.then(CancellationToken::new),
        }
    }

    pub(crate) fn set(&mut self, eyes: bool, input: bool) {
        self.eyes = eyes;
        if self.input.is_some() != input {
            if let Some(token) = self.input.take() {
                token.cancel();
            } else {
                self.input = Some(CancellationToken::new());
            }
        }
    }

    /// Declares the eyes and the screen input only while they are on here.
    fn declare(&self, device: &mut w::DeviceHello, watch_supported: bool) {
        device
            .capabilities
            .retain(|cap| cap.name != "eye.watch" && cap.name != "desktop.input");
        if self.eyes && watch_supported {
            device.capabilities.push(watch_capability());
        }
        if self.input.is_some() && crate::computer::available() {
            device.capabilities.push(crate::computer::capability());
        }
    }
}

pub(crate) struct Network {
    pub discovery: PathBuf,
    /// The development host folder this launch resolved, given to the host it
    /// starts so both keep the repository's state.
    pub dev_host: Option<PathBuf>,
    pub connection_override: bool,
    pub remote_config: PathBuf,
    pub local_host: Option<PathBuf>,
    pub assets: PathBuf,
    pub device: w::DeviceHello,
    pub access: watch::Receiver<DeviceAccess>,
    pub renderer: Option<Renderer>,
    pub plugins: std::sync::Arc<[crate::plugins::ClientPlugin]>,
    pub plugin_catalog: crate::plugins::Catalog,
    pub stop: CancellationToken,
    pub speaker: bool,
    pub avatar_sizes: AvatarSizes,
    /// Renders this VRM for every companion instead of the character's avatar.
    pub avatar_model: Option<PathBuf>,
    pub workspace: Option<std::sync::Arc<crate::workspace::Workspace>>,
    pub voice: Option<mpsc::UnboundedReceiver<crate::sound::VoiceEvent>>,
    /// The output device, which lives on its own thread.
    pub playback: crate::sound::PlaybackHandle,
    /// Avatar interactions the renderer saw, such as a click.
    pub perception: tokio::sync::broadcast::Sender<crate::overlay::renderer::AvatarTouch>,
    /// The `eye.watch` rule the host registered.
    pub watch: WatchState,
    /// The desktop lock state the shared watcher publishes.
    #[cfg(target_os = "linux")]
    pub screen_lock: crate::screen_lock::LockState,
}

#[derive(Clone)]
pub(crate) enum Action {
    History(String, u64),
    Send(w::SendRequest),
    Answer(w::ApprovalAnswer),
    Settings,
    ClientPlugin(crate::plugins::Change),
    Workspace(PathBuf),
    SetupModel(w::Companion, w::ModelSelection),
    /// Saves a connection with its new key, if any; an empty key removes it.
    PutConnection(w::Connection, Option<String>),
    DeleteConnection(w::Id),
    /// Creates or updates the active web search connection, then its key.
    SetupSearch {
        connection: w::Connection,
        secret: Option<String>,
    },
    Models(String, w::model_selection::Role),
    /// Lists the voices one model speaks in.
    Voices(w::ModelSelection),
    McpTools(String),
    Probe(w::ProbeRequest),
    Policy(w::Policy),
    PutRule(w::Rule),
    DeleteRule(w::Id),
    PutPlugin(w::PluginChange),
    /// Sends the zip of a plugin folder for the host to install, disabled.
    InstallPlugin(PathBuf),
    DeletePlugin(w::Id),
    DeleteCharacter(w::Id),
    PutCompanion(w::Companion),
    DeleteCompanion(w::Id),
    EraseHistory,
    /// Sets one companion's size on this device, or with no companion the default.
    AvatarScale(Option<String>, f32),
    Speak(String, String),
    Import(PathBuf),
    Export(w::ExportRequest, PathBuf),
    Activate(String),
    Grant(w::CapabilityGrant),
    Speaker(bool),
    /// Writes (`Some`) or removes (`None`) the protected remote host target.
    RemoteHost(Option<HostTarget>),
    /// Downloads a model the host runs itself, or with no model updates its
    /// engines, and follows the download until it ends.
    Install(w::InstallRequest),
    CancelInstall(w::ModelRef),
    /// Deletes a downloaded model, then lists the role's models again.
    Uninstall(w::ModelRef, w::model_selection::Role),
    /// Changes how much of the machine the host's own models may use.
    ResourceLevel(String),
}

/// How large each companion is drawn on this device. The size belongs to the
/// screen, not to the companion, so it never reaches the host.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct AvatarSizes {
    #[serde(rename = "avatar_scale")]
    pub(crate) default: f32,
    #[serde(rename = "avatar_sizes")]
    pub(crate) companions: std::collections::BTreeMap<String, f32>,
}

impl Default for AvatarSizes {
    fn default() -> Self {
        Self {
            default: 100.0,
            companions: std::collections::BTreeMap::new(),
        }
    }
}

impl AvatarSizes {
    pub(crate) fn of(&self, companion: &str) -> f32 {
        self.companions
            .get(companion)
            .copied()
            .unwrap_or(self.default)
    }

    pub(crate) fn set(&mut self, companion: Option<String>, percent: f32) {
        match companion {
            Some(id) => {
                self.companions.insert(id, percent);
            }
            None => self.default = percent,
        }
    }
}

pub(crate) enum Update {
    WatchAvailable(bool),
    Connection(bool),
    Event(w::Event),
    History(String, u64, w::History),
    Settings(w::Settings),
    Providers(w::ProviderList),
    ClientPlugins(crate::plugins::Preferences, Vec<crate::plugins::Row>),
    Workspace(PathBuf),
    AvatarScale(Option<String>, f32),
    Voice(crate::sound::VoiceDiagnostics),
    Transcription {
        text: String,
        is_final: bool,
    },
    /// The voices a model speaks in.
    Voices(w::VoiceCatalog),
    /// The models one connection offers for one role.
    Models {
        connection: String,
        role: w::model_selection::Role,
        list: w::ModelList,
    },
    /// A connection write finished; `key` is the id the request named,
    /// empty for a new connection.
    ConnectionWrite {
        key: String,
        saved_id: Option<String>,
    },
    McpTools(String, Vec<String>),
    /// The remote host target changed; `Some` is the saved endpoint.
    RemoteHost(Option<String>),
    /// A reply started playing, fully played or was interrupted.
    Speaking,
    /// The sentence being spoken changed, so the bubble shows new text.
    Caption,
    /// The audio output device could not be opened.
    AudioError(String),
    Notice(String),
    SendResult {
        message_id: String,
        error: Option<String>,
    },
    SetupFinished,
    SetupFailed(String),
}

struct ConnectionState {
    updates: mpsc::Sender<Update>,
    requests: mpsc::Receiver<Action>,
    activation: watch::Sender<Vec<w::Activation>>,
    avatars: Option<AvatarModels>,
    operations: operations::Store,
}

impl Network {
    /// Keeps one host connection alive for the lifetime of the application.
    ///
    /// A failed attempt is retried with a doubling delay, and a managed local
    /// host is restarted between attempts, so a host that crashes or is not up
    /// yet heals without the user doing anything.
    pub(crate) async fn run(
        self,
        requests: mpsc::Receiver<Action>,
        updates: mpsc::Sender<Update>,
        config: PathBuf,
    ) {
        let stop = self.stop.clone();
        let mut local = LocalHost::default();
        tokio::select! {
            biased;
            () = stop.cancelled() => {},
            () = self.connect(requests, updates, &mut local) => {},
        }
        local.shutdown(&config).await;
    }

    async fn connect(
        mut self,
        requests: mpsc::Receiver<Action>,
        updates: mpsc::Sender<Update>,
        local: &mut LocalHost,
    ) {
        let (activation, _) = watch::channel(Vec::<w::Activation>::new());
        let (connection, _) = watch::channel(None::<Clients>);
        if let Some(voice) = self.voice.take() {
            tokio::spawn(voice::worker(voice::Wiring {
                events: voice,
                clients: connection.subscribe(),
                activations: activation.subscribe(),
                device: self.device.id.clone(),
                playback: self.playback.clone(),
                updates: updates.clone(),
                stop: self.stop.clone(),
            }));
        }
        let mut retry = Duration::from_millis(500);
        let avatars = self.renderer.clone().map(|renderer| {
            AvatarModels::launch(
                renderer,
                self.assets.clone(),
                self.avatar_model.clone(),
                self.avatar_sizes.clone(),
            )
        });
        let mut state = ConnectionState {
            updates,
            requests,
            activation,
            avatars,
            operations: operations::Store::default(),
        };
        while !self.stop.is_cancelled() {
            match self.attempt(&connection, &mut state).await {
                // This desktop closed the session, so there is nothing to retry.
                Some(true) => break,
                // The session ended on its own, so reconnect without delay.
                Some(false) => retry = Duration::from_millis(500),
                // The endpoint was unreachable; keep backing off.
                None => {}
            }
            if !self.wait(local, &mut state, retry).await {
                break;
            }
            retry = (retry * 2).min(Duration::from_secs(8));
        }
    }

    /// Dials the host and drives one session until it ends.
    ///
    /// `None` means the endpoint could not be reached, `Some(true)` means the
    /// session ended because this desktop closed it, and `Some(false)` means it
    /// ended unexpectedly and should be retried.
    async fn attempt(
        &mut self,
        connection: &watch::Sender<Option<Clients>>,
        state: &mut ConnectionState,
    ) -> Option<bool> {
        let (clients, _) = match Clients::connect(
            &self.discovery,
            &self.remote_config,
            self.connection_override,
        ) {
            Ok(connected) => connected,
            // The errors name the endpoint and the transport, never the
            // bearer token, which only travels in a request header.
            Err(error) => {
                tracing::debug!(%error, "host connection not ready");
                return None;
            }
        };
        connection.send_replace(Some(clients.clone()));
        let result = Box::pin(self.connected(clients, state)).await;
        connection.send_replace(None);
        state.activation.send_replace(Vec::new());
        state.avatars.iter().for_each(AvatarModels::disconnect);
        match result {
            Ok(()) => Some(true),
            Err(error) => {
                tracing::warn!(%error, "host session ended; reconnecting");
                Some(false)
            }
        }
    }

    /// Waits before the next attempt, keeping a managed local host running and
    /// answering requests while the host stays unreachable.
    ///
    /// Returns `false` when the desktop is shutting down.
    async fn wait(
        &mut self,
        local: &mut LocalHost,
        state: &mut ConnectionState,
        retry: Duration,
    ) -> bool {
        if let Some(executable) = self.local_executable() {
            local.ensure_running(
                executable,
                &self.discovery,
                self.dev_host.as_deref(),
                &self.device.id,
            );
        }
        if state.updates.send(Update::Connection(false)).await.is_err() {
            return false;
        }
        tokio::select! {
            () = tokio::time::sleep(retry) => true,
            action = state.requests.recv() => self.handle_request(action, state).await,
        }
    }

    /// Answers the request that interrupted a wait.
    ///
    /// Returns `false` when every requester is gone, which ends the loop.
    async fn handle_request(&self, action: Option<Action>, state: &mut ConnectionState) -> bool {
        match action {
            Some(Action::RemoteHost(target)) => {
                let update = match connection::save_remote_host(&self.remote_config, target).await {
                    Ok(saved) => Update::RemoteHost(saved),
                    Err(_) => Update::Notice("遠隔ホスト設定を保存できませんでした。".into()),
                };
                state.updates.send(update).await.is_ok()
            }
            Some(_) => true,
            None => false,
        }
    }

    /// The host executable to keep alive, unless a saved remote target owns
    /// the connection.
    fn local_executable(&self) -> Option<&Path> {
        let executable = self.local_host.as_deref()?;
        if self.connection_override || !self.remote_config.is_file() {
            Some(executable)
        } else {
            None
        }
    }
}
