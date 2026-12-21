//! The operations the host offered this device. They live outside one
//! connection, so a dropped connection never runs one twice or loses a
//! result: a running operation keeps going for the grace the host allows,
//! and its result waits to be sent on the next connection.

use super::*;
use crate::body;
use std::sync::Arc;

/// How long the host keeps a dropped device's operations.
const GRACE: Duration = Duration::from_secs(30);

type Outbox = mpsc::UnboundedSender<w::DeviceMessage>;
pub(super) type ScreenState = Arc<tokio::sync::Mutex<Option<crate::computer::Frame>>>;

enum Entry {
    Offered(w::DeviceOperation),
    Running(CancellationToken, bool),
    Done(w::OperationResult, tokio::time::Instant),
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    link: Option<Outbox>,
    epoch: u64,
    frames: HashMap<String, ScreenState>,
}

#[derive(Clone)]
pub(super) struct Store {
    inner: Arc<parking_lot::Mutex<Inner>>,
    /// At most this many operations run at once.
    pub(super) slots: Arc<tokio::sync::Semaphore>,
    /// A portal session serves one screen operation at a time.
    pub(super) portal: Arc<tokio::sync::Semaphore>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            inner: Arc::default(),
            slots: Arc::new(tokio::sync::Semaphore::new(8)),
            portal: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
}

pub(super) fn message(payload: w::device_message::Payload) -> w::DeviceMessage {
    w::DeviceMessage {
        payload: Some(payload),
        ..Default::default()
    }
}

fn id(id: &str) -> Box<w::Id> {
    Box::new(w::Id {
        id: id.into(),
        ..Default::default()
    })
}

impl Inner {
    fn send(&self, payload: w::device_message::Payload) {
        if let Some(link) = &self.link {
            let _closed = link.send(message(payload));
        }
    }
}

impl Store {
    /// Serves a new connection: returns what this device still owns, for the
    /// hello, and queues the results the host has not acknowledged.
    pub(super) fn attach(&self, link: Outbox) -> Vec<String> {
        let mut inner = self.inner.lock();
        inner.epoch += 1;
        inner.entries.retain(|_, entry| match entry {
            Entry::Done(_, at) => at.elapsed() < GRACE,
            _ => true,
        });
        let mut unfinished = Vec::new();
        for (key, entry) in &inner.entries {
            match entry {
                Entry::Running(..) => unfinished.push(key.clone()),
                Entry::Done(result, _) => {
                    unfinished.push(key.clone());
                    let _closed = link.send(message(w::device_message::Payload::Result(Box::new(
                        result.clone(),
                    ))));
                }
                Entry::Offered(_) => {}
            }
        }
        inner.link = Some(link);
        unfinished
    }

    /// The connection dropped: screen input and gestures stop now, an offer
    /// is forgotten (the host offers it again), and the rest keeps running
    /// unless the device stays away past the grace.
    pub(super) fn detach(&self) {
        let mut inner = self.inner.lock();
        inner.link = None;
        inner.epoch += 1;
        inner.frames.clear();
        inner.entries.retain(|_, entry| match entry {
            Entry::Offered(_) => false,
            Entry::Running(cancel, immediate) => {
                if *immediate {
                    cancel.cancel();
                }
                !*immediate
            }
            Entry::Done(..) => true,
        });
        let (store, epoch) = (self.clone(), inner.epoch);
        tokio::spawn(async move {
            tokio::time::sleep(GRACE).await;
            let mut inner = store.inner.lock();
            if inner.epoch == epoch {
                inner.entries.retain(|_, entry| match entry {
                    Entry::Running(cancel, _) => {
                        cancel.cancel();
                        false
                    }
                    _ => true,
                });
            }
        });
    }

    /// Claims a new offer; an offer seen before is answered again.
    pub(super) fn offered(&self, operation: w::DeviceOperation) {
        use w::device_message::Payload as P;
        let mut inner = self.inner.lock();
        let reply = match inner.entries.get(&operation.id) {
            None | Some(Entry::Offered(_)) => P::Claim(id(&operation.id)),
            Some(Entry::Done(result, _)) => P::Result(Box::new(result.clone())),
            Some(Entry::Running(..)) => return,
        };
        if matches!(reply, P::Claim(_)) {
            inner
                .entries
                .insert(operation.id.clone(), Entry::Offered(operation));
        }
        inner.send(reply);
    }

    /// Begins a claimed operation, once.
    /// `immediate` says whether a capability stops the moment the host goes.
    pub(super) fn start(
        &self,
        key: &str,
        immediate: impl Fn(&str) -> bool,
    ) -> Option<(w::DeviceOperation, CancellationToken)> {
        let mut inner = self.inner.lock();
        let Some(Entry::Offered(operation)) = inner.entries.get(key) else {
            return None;
        };
        let operation = operation.clone();
        let cancel = CancellationToken::new();
        let immediate = immediate(&operation.capability);
        inner
            .entries
            .insert(key.into(), Entry::Running(cancel.clone(), immediate));
        Some((operation, cancel))
    }

    /// Keeps a result until the host has had a connection to read it on.
    pub(super) fn finish(&self, result: w::OperationResult) {
        let mut inner = self.inner.lock();
        if !matches!(inner.entries.get(&result.id), Some(Entry::Running(..))) {
            return;
        }
        inner.send(w::device_message::Payload::Result(Box::new(result.clone())));
        inner.entries.insert(
            result.id.clone(),
            Entry::Done(result, tokio::time::Instant::now()),
        );
    }

    pub(super) fn cancel(&self, key: &str) {
        if let Some(Entry::Running(cancel, _)) = self.inner.lock().entries.remove(key) {
            cancel.cancel();
        }
    }

    /// The screen a companion's input works on.
    pub(super) fn frame(&self, companion: &str) -> ScreenState {
        self.inner
            .lock()
            .frames
            .entry(companion.into())
            .or_default()
            .clone()
    }

    pub(super) fn forget_frames(&self) {
        self.inner.lock().frames.clear();
    }
}

pub(super) struct Executor {
    renderer: Option<Renderer>,
    plugins: std::sync::Arc<[crate::plugins::ClientPlugin]>,
    assets: PathBuf,
    workspace: Option<std::sync::Arc<crate::workspace::Workspace>>,
    stop: CancellationToken,
}

impl From<&Network> for Executor {
    fn from(network: &Network) -> Self {
        Self {
            renderer: network.renderer.clone(),
            plugins: network.plugins.clone(),
            assets: network.assets.clone(),
            workspace: network.workspace.clone(),
            stop: network.stop.clone(),
        }
    }
}

impl Executor {
    pub(super) async fn execute(&self, command: w::DeviceOperation) -> w::OperationResult {
        if command.capability.starts_with(crate::workspace::PREFIX) {
            return self.execute_file(command).await;
        }
        if let Some(plugin) = self
            .plugins
            .iter()
            .find(|plugin| plugin.serves(&command.capability))
        {
            return self.execute_plugin(plugin, command).await;
        }
        let result = async {
            let args: Value = serde_json::from_str(&command.arguments_json)?;
            let renderer = self.renderer.as_ref().context("renderer unavailable")?;
            let commands = body::commands(
                &command.capability,
                &command.companion_id,
                &args,
                &self.assets,
            )?;
            let commands = commands.context("capability unsupported")?;
            for body in commands {
                ensure!(
                    renderer.command(body).await?,
                    "renderer rejected the request"
                );
            }
            Ok(None)
        }
        .await;
        device_result(command, result)
    }

    /// Runs a plugin tool; its result is what the plugin returned.
    async fn execute_plugin(
        &self,
        plugin: &crate::plugins::ClientPlugin,
        command: w::DeviceOperation,
    ) -> w::OperationResult {
        let result = async {
            let args: Value = serde_json::from_str(&command.arguments_json)?;
            plugin
                .run_tool(&command.capability, args, &command.companion_id, &self.stop)
                .await
        }
        .await;
        let value = match &result {
            Ok((value, _)) => Some(value.to_string()),
            Err(_) => None,
        };
        let mut reply = device_result(command, result.map(|(_, frame)| frame));
        if let Some(value) = value {
            reply.result_json = value;
        }
        reply
    }

    async fn execute_file(&self, command: w::DeviceOperation) -> w::OperationResult {
        let result = async {
            let workspace = self.workspace.clone().context("workspace not configured")?;
            let args = serde_json::from_str(&command.arguments_json)?;
            workspace.run(&command.capability, args).await
        }
        .await;
        match result {
            Ok(output) => {
                let mut result = device_result(command, Ok(output.frame));
                result.result_json = output.metadata.to_string();
                result
            }
            Err(error) => device_result(command, Err(error)),
        }
    }
}

pub(super) fn device_result(
    command: w::DeviceOperation,
    result: Result<Option<w::ScreenFrame>>,
) -> w::OperationResult {
    let (outcome, result_json, frame) = match result {
        Ok(frame) => (
            w::Outcome::Completed,
            frame
                .as_ref()
                .map_or_else(
                    || json!({"applied":true}),
                    |frame| json!({"frame_id":frame.id,"width":frame.width,"height":frame.height}),
                )
                .to_string(),
            frame,
        ),
        Err(error) => {
            let uncertain = error.is::<crate::computer::UncertainInput>();
            let outcome = if uncertain {
                w::Outcome::Unknown
            } else {
                w::Outcome::Failed
            };
            let reason = error.to_string();
            (
                outcome,
                json!({
                    "status": if uncertain { "OUTCOME_UNCERTAIN" } else { "FAILED" },
                    "reason": reason.chars().take(400).collect::<String>(),
                })
                .to_string(),
                None,
            )
        }
    };
    w::OperationResult {
        id: command.id,
        outcome: outcome.into(),
        result_json,
        frame: frame.into(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use w::device_message::Payload as P;

    fn offer(id: &str, capability: &str) -> w::DeviceOperation {
        w::DeviceOperation {
            id: id.into(),
            capability: capability.into(),
            ..Default::default()
        }
    }

    fn kinds(sent: &mut mpsc::UnboundedReceiver<w::DeviceMessage>) -> Vec<(&'static str, String)> {
        std::iter::from_fn(|| sent.try_recv().ok())
            .filter_map(|message| match message.payload? {
                P::Claim(id) => Some(("claim", id.id)),
                P::Result(result) => Some(("result", result.id)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn work_outlives_a_drop_and_its_result_reaches_the_next_connection() {
        let store = Store::default();
        let (link, mut sent) = mpsc::unbounded_channel();
        assert_eq!(store.attach(link), Vec::<String>::new());
        store.offered(offer("read", "work.read"));
        store.offered(offer("nod", "body.motion"));
        assert_eq!(
            kinds(&mut sent),
            [("claim", "read".to_owned()), ("claim", "nod".to_owned())]
        );
        let body = |capability: &str| capability.starts_with("body.");
        let (_, work) = store.start("read", body).expect("a claimed offer starts");
        assert!(
            store.start("read", body).is_none(),
            "an operation starts once"
        );
        let (_, gesture) = store.start("nod", body).expect("a claimed offer starts");
        store.detach();
        assert!(gesture.is_cancelled(), "a gesture ends with the connection");
        assert!(!work.is_cancelled(), "work keeps running through a drop");
        store.finish(device_result(offer("read", "work.read"), Ok(None)));
        let (link, mut later) = mpsc::unbounded_channel();
        assert_eq!(store.attach(link), ["read"]);
        assert_eq!(kinds(&mut later), [("result", "read".to_owned())]);
        // A repeated offer of finished work is answered with its result again.
        store.offered(offer("read", "work.read"));
        assert_eq!(kinds(&mut later), [("result", "read".to_owned())]);
        store.offered(offer("other", "work.read"));
        let (_, other) = store.start("other", body).expect("a claimed offer starts");
        store.cancel("other");
        assert!(other.is_cancelled());
    }
}
