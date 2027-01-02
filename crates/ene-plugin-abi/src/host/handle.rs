//! The host's handle on a plugin, whether it runs in the host's own process or
//! behind a dedicated IPC channel.
//!
//! [`PluginHandle`] is what the registry holds: the descriptor, the factory it
//! starts sessions through, and the session running now. A built-in plugin is
//! wired with [`PluginHandle::local`] and needs no transport at all, and an
//! external plugin executable with [`PluginHandle::connect_io`] over the same
//! contract, so a plugin can move out of process without a change in its own
//! code or in the host's.

use crate::descriptor::PluginDescriptor;
use crate::host::{
    ExtensionClient, HostContext, HostPlugin, LocalFactory, ModelProviderClient, PluginFactory,
    PluginFactoryClient, PluginFactoryServerShared, PluginSession, SessionControl,
};
use crate::rpc::transport::ProcessGuard;
use crate::rpc::{ABI_VERSION, PluginHandshake, WireCodec, exchange_abi_headers, plugin_cfg};
use remoc::Connect;
use remoc::rtc::{Client, Closed, ServerShared};
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;

/// One session the plugin started, and the token that tells it from the one
/// that replaced it.
#[derive(Debug)]
struct ActiveSession {
    /// Identifies this session inside this handle, so a [`PluginHandle::closed`]
    /// future watching it can tell an intentional replacement from a crash.
    token: u64,
    session: PluginSession,
}

/// One running plugin, reachable through the same calls in process or over IPC.
pub struct PluginHandle {
    descriptor: PluginDescriptor,
    factory: PluginFactoryClient<WireCodec>,
    /// The session running now, if any, and the lock every replacement takes so
    /// a reader never sees half of one.
    session: Arc<RwLock<Option<ActiveSession>>>,
    /// Pushed on every change of `session`, so a [`PluginHandle::closed`]
    /// watcher that started before the first session existed wakes up to watch
    /// it instead of sitting on the factory forever.
    session_events: tokio::sync::watch::Sender<u64>,
    /// Serializes the lifecycle transitions: one start, replacement or stop
    /// finishes before the next begins, so two of them can never interleave into
    /// a session nobody owns.
    lifecycle: Mutex<()>,
    /// The token the next session gets.
    generation: AtomicU64,
    /// The child process of an external plugin, killed with this handle.
    process: Mutex<Option<ProcessGuard>>,
}

impl std::fmt::Debug for PluginHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginHandle")
            .field("plugin_id", &self.descriptor.id)
            .field("extension", &self.extension().is_some())
            .field("model_provider", &self.model_provider().is_some())
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl PluginHandle {
    /// Wires `plugin` in this process.
    ///
    /// This is remoc's local use: the clients and the servers meet directly, so
    /// no duplex stream, no byte is encoded and no task multiplexer is involved,
    /// while every call goes through the same contract an out-of-process plugin
    /// speaks. The factory server ends by itself once this handle is dropped,
    /// and so does every session server once its client goes.
    pub fn local<P: HostPlugin>(plugin: Arc<P>) -> Self {
        let descriptor = plugin.descriptor();
        let (server, factory) = PluginFactoryServerShared::<LocalFactory<P>, WireCodec>::new(
            Arc::new(LocalFactory::new(plugin)),
        );
        drop(tokio::spawn(async move {
            if let Err(error) = server.serve().await {
                tracing::debug!(%error, "the plugin factory rpc server stopped");
            }
        }));
        Self::with_factory(descriptor, factory)
    }

    /// Connects to a plugin that speaks [`ABI_VERSION`] over any async byte
    /// stream: an in-memory duplex, a Named Pipe or a Unix Domain Socket.
    pub async fn connect_io<S>(stream: S) -> anyhow::Result<Self>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        exchange_abi_headers(&mut reader, &mut writer, ABI_VERSION).await?;

        let (mut conn, _tx, mut rx) =
            Connect::io::<_, _, (), PluginHandshake, WireCodec>(plugin_cfg(), reader, writer)
                .await
                .map_err(|error| anyhow::anyhow!("host remoc connect failed: {error}"))?;

        let handshake = tokio::select! {
            biased;
            result = &mut conn => {
                anyhow::bail!("the connection ended before the plugin handshake: {result:?}");
            }
            received = rx.recv() => {
                match received {
                    Ok(Some(handshake)) => handshake,
                    Ok(None) => anyhow::bail!("the plugin disconnected before its handshake"),
                    Err(error) => anyhow::bail!("the plugin handshake receive failed: {error}"),
                }
            }
        };

        // The connection is left to close on its own once every client of it is
        // dropped: aborting it here would cut a call the host is still awaiting.
        drop(tokio::spawn(async move {
            if let Err(error) = conn.await {
                tracing::debug!(%error, "the plugin connection ended");
            }
        }));

        Ok(Self::with_factory(handshake.descriptor, handshake.factory))
    }

    /// A handle around a factory client, with no session started yet.
    fn with_factory(
        descriptor: PluginDescriptor,
        mut factory: PluginFactoryClient<WireCodec>,
    ) -> Self {
        // The plugin's own start is one call at a time: a session that is still
        // being built is never interleaved with the next one.
        factory.set_sequential(true);
        Self {
            descriptor,
            factory,
            session: Arc::new(RwLock::new(None)),
            session_events: tokio::sync::watch::channel(0).0,
            lifecycle: Mutex::new(()),
            generation: AtomicU64::new(0),
            process: Mutex::new(None),
        }
    }

    /// Attaches the child process this handle speaks to, so killing the handle
    /// kills it too.
    pub(crate) fn with_process(mut self, guard: ProcessGuard) -> Self {
        *self.process.get_mut() = Some(guard);
        self
    }

    /// The single declaration the plugin made.
    pub fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    /// The hooks, tools and actions the plugin offers, when a session offering
    /// them runs.
    ///
    /// A clone of the client, not a borrow: a caller that holds it across an
    /// await keeps the capability it asked for, and the session it belongs to
    /// stays alive while it is used.
    pub fn extension(&self) -> Option<ExtensionClient<WireCodec>> {
        read(&self.session)
            .as_ref()
            .and_then(|active| active.session.extension.clone())
    }

    /// The model connections the plugin serves, when a session serving them
    /// runs.
    pub fn model_provider(&self) -> Option<ModelProviderClient<WireCodec>> {
        read(&self.session)
            .as_ref()
            .and_then(|active| active.session.model_provider.clone())
    }

    /// Starts a session around `context`, replacing the one that ran before it.
    ///
    /// The previous session is stopped and let go first, so two sessions of one
    /// plugin never answer at once. A session that offers less than the
    /// descriptor declared is refused: a `critical` hook the descriptor
    /// announces but no extension answers would otherwise fail closed on every
    /// call.
    pub async fn initialize(
        &self,
        context: HostContext,
        settings: Map<String, Value>,
    ) -> anyhow::Result<()> {
        let _transition = self.lifecycle.lock().await;
        if let Some(previous) = self.take_session() {
            stop(previous).await;
        }
        let session = self
            .factory
            .start(context, settings)
            .await
            .map_err(anyhow::Error::new)?;
        let token = self.next_token();
        let started = ActiveSession { token, session };
        if let Err(error) = self.declared(&started.session) {
            stop(started).await;
            return Err(error);
        }
        *write(&self.session) = Some(started);
        self.bump_session_events();
        Ok(())
    }

    /// Lets the running session finish what it was writing before the host
    /// reclaims it, and drops it.
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        let _transition = self.lifecycle.lock().await;
        match self.take_session() {
            Some(running) => {
                stop(running).await;
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Resolves when the plugin stops answering: its process ended, its
    /// connection broke, or its session died under it.
    ///
    /// This is the proactive half of crash isolation: a host that waits on it
    /// notices a dead plugin instead of discovering it on the next call. A
    /// session the host replaced or stopped on purpose is no crash, so this
    /// keeps watching the session that took its place. A watcher created before
    /// the first session started is no different: the session events wake it to
    /// watch the session that appears.
    ///
    /// The watch holds no client of its own — only the `Closed` futures the
    /// clients answer — and reaches the session through a `Weak`, so dropping
    /// this handle ends the watch instead of keeping the plugin's servers
    /// alive past their own handle.
    pub fn closed(&self) -> Closed {
        let factory_closed = self.factory.closed();
        let session = Arc::downgrade(&self.session);
        let mut changes = self.session_events.subscribe();
        Closed::new(async move {
            tokio::pin!(factory_closed);
            loop {
                // Mark the current event seen *before* reading the session, so
                // a transition that lands between the read and
                // `changes.changed().await` is never lost.
                changes.borrow_and_update();
                let watching = session.upgrade().and_then(|session| {
                    let watching = {
                        let active = read(&session);
                        active
                            .as_ref()
                            .map(|active| (active.token, session_closed(&active.session)))
                    };
                    watching.map(|(token, closed)| (token, closed, session))
                });
                match watching {
                    None => {
                        tokio::select! {
                            () = &mut factory_closed => return,
                            res = changes.changed() => {
                                if res.is_err() {
                                    // The handle is gone; only the factory can
                                    // still end this watch.
                                    factory_closed.await;
                                    return;
                                }
                                continue;
                            }
                        }
                    }
                    Some((token, closed, session)) => {
                        tokio::pin!(closed);
                        tokio::select! {
                            () = &mut factory_closed => return,
                            () = &mut closed => {
                                if token_of(&session) != Some(token) {
                                    // The session this was watching was replaced
                                    // on purpose; the one that replaced it is
                                    // what the next round waits on.
                                    continue;
                                }
                                return;
                            }
                            res = changes.changed() => {
                                if res.is_err() {
                                    // The handle is gone and `changes.changed()`
                                    // would answer `Err` forever, so stop
                                    // selecting on it and wait on what is left
                                    // instead of spinning.
                                    tokio::select! {
                                        () = &mut factory_closed => return,
                                        () = closed => return,
                                    }
                                }
                                continue;
                            }
                        }
                    }
                }
            }
        })
    }

    /// Whether the plugin already stopped answering.
    pub fn is_closed(&self) -> bool {
        if self.factory.is_closed() {
            return true;
        }
        read(&self.session)
            .as_ref()
            .is_some_and(|active| session_is_closed(&active.session))
    }

    /// Kills the child process of an external plugin, leaving the host running
    /// and this handle reporting [`PluginHandle::closed`].
    pub async fn kill_process(&self) -> anyhow::Result<()> {
        let mut guard = self.process.lock().await;
        if let Some(mut process) = guard.take() {
            process.kill().await?;
        }
        Ok(())
    }

    /// Takes the running session out of the handle, so nothing else reaches it
    /// while it is being stopped.
    fn take_session(&self) -> Option<ActiveSession> {
        let taken = write(&self.session).take();
        if taken.is_some() {
            self.bump_session_events();
        }
        taken
    }

    /// Moves [`PluginHandle::session_events`] on, waking every watcher to
    /// re-read the session.
    fn bump_session_events(&self) {
        self.session_events
            .send_modify(|seen| *seen = seen.wrapping_add(1));
    }

    /// The token the next session gets.
    fn next_token(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst)
    }

    /// Refuses a session that offers less than the descriptor declared.
    ///
    /// Only the declared-but-missing direction is a failure: a `critical` hook
    /// no extension answers, or a provider the settings screen offers and no
    /// provider serves, is what leaves the person with a switch that does
    /// nothing.
    fn declared(&self, session: &PluginSession) -> anyhow::Result<()> {
        let descriptor = &self.descriptor;
        let offers_capabilities = !descriptor.hooks.is_empty()
            || !descriptor.tools.is_empty()
            || !descriptor.action_sets.is_empty();
        if offers_capabilities && !session.has_extension() {
            return Err(anyhow::anyhow!(
                "`{}` declares hooks, tools or action sets but its session offers no extension",
                descriptor.id
            ));
        }
        if !descriptor.providers.is_empty() && !session.has_model_provider() {
            return Err(anyhow::anyhow!(
                "`{}` declares providers but its session offers no model provider",
                descriptor.id
            ));
        }
        Ok(())
    }
}

/// How long the host waits for a plugin's own [`SessionControl::shutdown`]
/// before it reclaims the session anyway: a hung external plugin must never
/// hang `PluginRegistry::shutdown_all()` or a reconfigure. The call is
/// `#[no_cancel]`, so a healthy plugin still finishes cleanly even when the
/// host stops waiting.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Stops one session that is no longer in the handle: the plugin finishes
/// through its own [`crate::host::SessionControl`], and the clients go, which
/// ends every serving task it opened.
async fn stop(session: ActiveSession) {
    stop_bounded(session, SHUTDOWN_TIMEOUT).await;
}

/// [`stop`] with the wait bound named, so a test can prove the bound holds
/// without waiting out the production timeout.
async fn stop_bounded(session: ActiveSession, timeout: Duration) {
    if let Some(control) = session.session.control.clone() {
        match tokio::time::timeout(timeout, control.shutdown()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::debug!(%error, "the plugin session did not stop cleanly");
            }
            Err(_) => {
                tracing::warn!(
                    "the plugin session did not stop within {:?}; reclaiming it anyway",
                    timeout
                );
            }
        }
    }
    drop(session);
}

/// The token of the session running now, read without holding the lock.
fn token_of(session: &RwLock<Option<ActiveSession>>) -> Option<u64> {
    read(session).as_ref().map(|active| active.token)
}

/// Resolves when any capability of one session stops answering.
///
/// The watch holds the `Closed` futures the clients answer, not the clients
/// themselves: a `Closed` future also resolves when every clone of its client
/// is dropped, so the watch never keeps a session's servers alive on its own.
fn session_closed(session: &PluginSession) -> Closed {
    let extension = session.extension.as_ref().map(Client::closed);
    let model_provider = session.model_provider.as_ref().map(Client::closed);
    Closed::new(async move {
        match (extension, model_provider) {
            (Some(extension), Some(model_provider)) => {
                tokio::select! {
                    () = extension => (),
                    () = model_provider => (),
                }
            }
            (Some(extension), None) => extension.await,
            (None, Some(model_provider)) => model_provider.await,
            // A session that offers no capability of its own is only gone with
            // the factory it was started from.
            (None, None) => std::future::pending().await,
        }
    })
}

/// Whether any capability of one session already stopped answering.
fn session_is_closed(session: &PluginSession) -> bool {
    session.extension.as_ref().is_some_and(Client::is_closed)
        || session
            .model_provider
            .as_ref()
            .is_some_and(Client::is_closed)
}

/// The session, read even from a poisoned lock: what was written there is still
/// the session the host started, so a handler that panicked is no reason to
/// forget it.
fn read(lock: &RwLock<Option<ActiveSession>>) -> RwLockReadGuard<'_, Option<ActiveSession>> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The session lock taken for a change, recovered the same way.
fn write(lock: &RwLock<Option<ActiveSession>>) -> RwLockWriteGuard<'_, Option<ActiveSession>> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{
        Extension, ExtensionServerShared, RpcError, SessionControl, SessionControlServerShared,
    };
    use crate::rpc::generation_channel;
    use crate::testing::FakeHost;
    use ene_domain::id::PluginId;
    use ene_domain::types::LocalizedText;
    use std::time::Duration;

    /// A capability a session can offer, so a session has something to answer.
    struct Bare;

    impl Extension for Bare {}

    /// A session whose extension is still answered, plus the server that answers
    /// it: dropping that server is what a session that stopped looks like.
    fn served() -> (PluginSession, ExtensionServerShared<Bare, WireCodec>) {
        let (server, extension) = ExtensionServerShared::<Bare, WireCodec>::new(Arc::new(Bare));
        (
            PluginSession {
                control: None,
                extension: Some(extension),
                model_provider: None,
            },
            server,
        )
    }

    /// The session a plugin leaves behind when its own serving task ended.
    fn stopped() -> PluginSession {
        let (session, server) = served();
        drop(server);
        session
    }

    fn descriptor() -> PluginDescriptor {
        PluginDescriptor::new(
            PluginId::from("handle.test"),
            LocalizedText::Plain("handle".to_owned()),
            "0.1.0",
            LocalizedText::Plain("a handle under test".to_owned()),
        )
    }

    /// A session that stopped answering is a disconnect, even with the factory
    /// still up: the host must fail closed on the capabilities it can no longer
    /// reach.
    #[tokio::test]
    async fn a_session_that_stopped_is_a_closed_plugin() {
        let (factory, factory_receiver) = PluginFactoryClient::<WireCodec>::new();
        let handle = PluginHandle::with_factory(descriptor(), factory);
        assert!(
            !handle.is_closed(),
            "a handle whose factory answers is open"
        );

        let token = handle.next_token();
        *write(&handle.session) = Some(ActiveSession {
            token,
            session: stopped(),
        });
        assert!(handle.is_closed());
        tokio::time::timeout(Duration::from_secs(5), handle.closed())
            .await
            .expect("a session that stopped resolves `closed`");
        drop(factory_receiver);
    }

    /// A session the host replaced on purpose is no crash: a watcher armed on
    /// the old one keeps waiting on the new one.
    #[tokio::test]
    async fn a_replaced_session_never_trips_a_closed_watcher() {
        let (factory, factory_receiver) = PluginFactoryClient::<WireCodec>::new();
        let handle = PluginHandle::with_factory(descriptor(), factory);
        let (running, running_server) = served();
        let first = handle.next_token();
        *write(&handle.session) = Some(ActiveSession {
            token: first,
            session: running,
        });

        let closed = handle.closed();
        tokio::pin!(closed);
        // Arm the watcher on the session running now, without letting it leave
        // the loop: the running session answers, so it must stay pending.
        tokio::select! {
            biased;
            () = &mut closed => panic!("a running session is no disconnect"),
            () = tokio::task::yield_now() => {}
        }

        // `initialize` replacement: the running session goes, a new one takes its
        // place.
        let (replacement, replacement_server) = served();
        let second = handle.next_token();
        *write(&handle.session) = Some(ActiveSession {
            token: second,
            session: replacement,
        });
        drop(running_server);

        assert!(!handle.is_closed(), "the session that replaced it answers");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut closed)
                .await
                .is_err(),
            "an intentional replacement is no crash"
        );

        // The replacement stopping for real is one.
        drop(replacement_server);
        tokio::time::timeout(Duration::from_secs(5), &mut closed)
            .await
            .expect("the watcher reports the session that really stopped");
        drop(factory_receiver);
    }

    /// A factory that starts one session whose extension server it keeps, so
    /// the test can drop that server: the session's death, with the factory
    /// itself still up.
    struct OneSession {
        server: Arc<Mutex<Option<ExtensionServerShared<Bare, WireCodec>>>>,
    }

    impl PluginFactory for OneSession {
        async fn start(
            &self,
            _context: HostContext,
            _settings: Map<String, Value>,
        ) -> Result<PluginSession, RpcError> {
            let (server, extension) = ExtensionServerShared::<Bare, WireCodec>::new(Arc::new(Bare));
            *self.server.lock().await = Some(server);
            Ok(PluginSession {
                control: None,
                extension: Some(extension),
                model_provider: None,
            })
        }
    }

    /// A watcher armed before the first session started still notices that
    /// session's death. This is the order `PluginRegistry::register` uses: the
    /// watch is created first, `initialize` runs after, and a watcher that sat
    /// on `factory.closed()` in between must wake up to monitor the session
    /// that appeared.
    #[tokio::test]
    async fn a_watcher_created_before_initialize_still_notices_session_death() {
        let server_held = Arc::new(Mutex::new(None));
        let (factory_server, factory_client) =
            PluginFactoryServerShared::<OneSession, WireCodec>::new(Arc::new(OneSession {
                server: Arc::clone(&server_held),
            }));
        drop(tokio::spawn(async move {
            if let Err(error) = factory_server.serve().await {
                tracing::debug!(%error, "the test factory rpc server stopped");
            }
        }));
        let handle = PluginHandle::with_factory(descriptor(), factory_client);

        // The watch is armed while no session exists yet.
        let closed = handle.closed();
        tokio::pin!(closed);
        tokio::select! {
            biased;
            () = &mut closed => panic!("no session has run yet, so nothing is closed"),
            () = tokio::task::yield_now() => {}
        }

        let (context, _context_server) =
            HostContext::serve(Arc::new(FakeHost::new()), None, generation_channel(0).1);
        handle
            .initialize(context, Map::new())
            .await
            .expect("the factory starts a session");

        // The session's extension server goes down while the factory stays up.
        drop(server_held.lock().await.take());
        tokio::time::timeout(Duration::from_secs(5), &mut closed)
            .await
            .expect("a watcher armed before `initialize` notices the session's death");
    }

    /// A watcher whose handle is dropped while a session still answers must not
    /// spin on the dead session-events channel: `changes.changed()` answers
    /// `Err` forever once the handle is gone, and the old loop kept selecting
    /// on it. The watch holds no client of its own, so the drop ends it.
    #[tokio::test]
    async fn a_watcher_whose_handle_is_dropped_resolves_instead_of_spinning() {
        let server_held = Arc::new(Mutex::new(None));
        let (factory_server, factory_client) =
            PluginFactoryServerShared::<OneSession, WireCodec>::new(Arc::new(OneSession {
                server: Arc::clone(&server_held),
            }));
        drop(tokio::spawn(async move {
            if let Err(error) = factory_server.serve().await {
                tracing::debug!(%error, "the test factory rpc server stopped");
            }
        }));
        let handle = PluginHandle::with_factory(descriptor(), factory_client);
        let (context, _context_server) =
            HostContext::serve(Arc::new(FakeHost::new()), None, generation_channel(0).1);
        handle
            .initialize(context, Map::new())
            .await
            .expect("the factory starts a session");

        let closed = handle.closed();
        tokio::pin!(closed);
        // Arm the watcher on the running session.
        tokio::select! {
            biased;
            () = &mut closed => panic!("a running session is no disconnect"),
            () = tokio::task::yield_now() => {}
        }

        // The handle goes away while its session still answers: the
        // session-events channel closes underneath the watcher.
        drop(handle);

        tokio::time::timeout(Duration::from_secs(5), &mut closed)
            .await
            .expect("a watcher whose handle is dropped resolves instead of spinning");
    }

    /// A session control that never answers, as a hung external plugin does.
    struct Hung;

    impl SessionControl for Hung {
        async fn shutdown(&self) -> Result<(), RpcError> {
            std::future::pending().await
        }
    }

    /// A control that answers at once, as a healthy plugin does.
    struct Quick;

    impl SessionControl for Quick {}

    /// One handle whose running session offers only the given control.
    fn handle_with_control<C: SessionControl + 'static>(control: Arc<C>) -> PluginHandle {
        let (factory, _factory_receiver) = PluginFactoryClient::<WireCodec>::new();
        let handle = PluginHandle::with_factory(descriptor(), factory);
        let (server, client) = SessionControlServerShared::<C, WireCodec>::new(control);
        drop(tokio::spawn(async move {
            if let Err(error) = server.serve().await {
                tracing::debug!(%error, "the test control rpc server stopped");
            }
        }));
        let token = handle.next_token();
        *write(&handle.session) = Some(ActiveSession {
            token,
            session: PluginSession {
                control: Some(client),
                extension: None,
                model_provider: None,
            },
        });
        handle
    }

    /// A hung `SessionControl::shutdown` costs the bound, never forever: the
    /// stop reclaims the session when the wait runs out, so one broken plugin
    /// cannot hang a shutdown or a reconfigure.
    #[tokio::test]
    async fn a_hung_session_control_costs_the_bound_not_forever() {
        let handle = handle_with_control(Arc::new(Hung));
        let running = handle.take_session().expect("the session is running");
        tokio::time::timeout(
            Duration::from_secs(5),
            stop_bounded(running, Duration::from_millis(50)),
        )
        .await
        .expect("a control that never answers costs the bound, not forever");
    }

    /// A control that answers still finishes cleanly through the handle's own
    /// shutdown, well inside the bound.
    #[tokio::test]
    async fn a_healthy_session_control_still_finishes_cleanly() {
        let handle = handle_with_control(Arc::new(Quick));
        tokio::time::timeout(Duration::from_secs(5), handle.shutdown())
            .await
            .expect("a healthy control answers inside the bound")
            .expect("the shutdown answers cleanly");
    }
}
