//! What the host's tests share: the models a test scripts, a person at its
//! cards, and the one way to say something, watch a turn, read the journal or
//! answer a device.

pub(crate) mod child;
mod scripted;
mod voice;

pub(crate) use scripted::{Reply, Request, Scripted};
pub(crate) use voice::{TestVoice, audible, opened, opened_on, played, playing};

use crate::{
    actor::{Actor, Host, Setup},
    approval::Operation,
    chat::{Cause, Dialogue, Turn},
    connection::Key,
    device::{grants, link},
    keyring::Keychain,
    local::Local,
    model::Models,
    server::{api, auth::Guard},
    work::Submitted,
};
use anyhow::{Context as _, Result};
use connectrpc::client::{ClientConfig, HttpClient};
use ene_core::event::Event;
use ene_rpc::{
    self as w, approval_answer::Choice, connection::Target, event::Payload, mcp_server::Transport,
    memory_change, model_selection::Role, text_delta::Change,
};
use sqlx::{FromRow, SqlitePool, sqlite::SqliteRow};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::{Deref, DerefMut},
    path::Path,
    sync::{Arc, Once},
    thread::JoinHandle,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    runtime::Runtime,
    sync::{broadcast, mpsc},
};
use tokio_util::task::AbortOnDropHandle;

/// How long a test waits for something that must happen. A loaded machine
/// stretches every stage of a turn, so this guards against a hang rather than
/// against a slow turn.
pub(crate) const WAIT: Duration = Duration::from_secs(30);

/// The id of the device a test connects and brings the companion to.
pub(crate) const DEVICE: &str = "test-device";

/// A server that runs while this is held.
pub(crate) type Serving = AbortOnDropHandle<std::io::Result<()>>;

/// Points `roles` at the model provider a test serves at `endpoint`, on the
/// connection called `fixture`, which every companion follows.
pub(crate) async fn assign(actor: &mut Actor, endpoint: &str, roles: &[Role]) -> Result<()> {
    let provider = provider("openai-compatible", endpoint);
    let connection = connection_to("fixture", provider);
    assign_model(actor, connection, "fixture", roles).await
}

/// Points `roles` at `model`, reached through `connection`, which every
/// companion follows.
pub(crate) async fn assign_model(
    actor: &mut Actor,
    connection: w::Connection,
    model: &str,
    roles: &[Role],
) -> Result<()> {
    let connection = actor.put_connection(connection).await?;
    let mut assignments = crate::store::assignments(&mut *actor.db.acquire().await?).await?;
    let models = &mut assignments.models;
    models.retain(|selection| !roles.iter().any(|role| selection.role == *role));
    models.extend(
        roles
            .iter()
            .map(|&role| selection(role, &connection.id, model)),
    );
    actor.put_assignments(assignments).await?;
    Ok(())
}

/// The model `model` of the connection `connection`, chosen for `role`.
pub(crate) fn selection(role: Role, connection: &str, model: &str) -> w::ModelSelection {
    w::ModelSelection {
        role: role.into(),
        connection_id: connection.into(),
        model: model.into(),
        ..Default::default()
    }
}

/// Changes what the host chose for `role`.
pub(crate) async fn choose(
    actor: &mut Actor,
    role: Role,
    change: impl FnOnce(&mut w::ModelSelection),
) -> Result<()> {
    let mut assignments = crate::store::assignments(&mut *actor.db.acquire().await?).await?;
    let mut models = assignments.models.iter_mut();
    let chosen = models.find(|selection| selection.role == role);
    change(chosen.context("the host chose no model for the role")?);
    actor.put_assignments(assignments).await?;
    Ok(())
}

/// Adds a second companion.
pub(crate) async fn add_companion(actor: &mut Actor, id: &str) -> Result<w::Companion> {
    let companion = w::Companion {
        id: id.into(),
        name: id.into(),
        ..Default::default()
    };
    actor.put_companion(companion).await
}

/// Connects `device`, which says hello with `capabilities` and is granted them
/// all. Answers the number of its connection, and what the host sends over it.
pub(crate) async fn connect(
    actor: &mut Actor,
    device: &str,
    capabilities: Vec<w::Capability>,
) -> Result<(u64, mpsc::UnboundedReceiver<w::HostMessage>)> {
    let (sender, inbox) = mpsc::unbounded_channel();
    let number = link::next_number();
    let keys = capabilities.iter().map(|it| grants::key(it).to_owned());
    let keys: BTreeSet<String> = keys.collect();
    let hello = w::DeviceHello {
        id: device.into(),
        capabilities,
        ..Default::default()
    };
    crate::device::hello(actor, number, sender, hello).await?;
    for name in keys {
        let grant = w::CapabilityGrant {
            device_id: device.into(),
            name,
            granted: true,
            ..Default::default()
        };
        grants::set(actor, grant).await?;
    }
    Ok((number, inbox))
}

/// Brings `companion` to `device`.
pub(crate) async fn activate(
    actor: &mut Actor,
    companion: &str,
    device: &str,
) -> Result<w::Activation> {
    let request = w::ActivationRequest {
        companion_id: companion.into(),
        device_id: device.into(),
        ..Default::default()
    };
    crate::device::activate(actor, request).await
}

/// Leaves `event` in the inbox of `ene`, as something `source` did, and answers
/// the id of its entry, which is the id of the turn that answers it.
pub(crate) async fn waiting(actor: &Actor, source: &str, event: Event) -> Result<String> {
    let mut db = actor.db.acquire().await?;
    crate::inbox::push(&mut db, "ene", source, &event).await?;
    let entry = sqlx::query_scalar("SELECT id FROM inbox WHERE companion_id='ene' AND source=?");
    Ok(entry.bind(source).fetch_one(&mut *db).await?)
}

/// Waits until `read` answers something, and answers it.
pub(crate) async fn until<T>(mut read: impl AsyncFnMut() -> Result<Option<T>>) -> Result<T> {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(value) = read().await? {
                return Ok(value);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("a test gave up waiting for something that never happened")?
}

/// Waits until `condition` holds.
pub(crate) async fn holds(mut condition: impl AsyncFnMut() -> Result<bool>) -> Result<()> {
    until(async || Ok(condition().await?.then_some(()))).await
}

/// The first column of every row `statement` reads.
pub(crate) async fn column<T>(db: &SqlitePool, statement: &'static str) -> Result<Vec<T>>
where
    T: Send + Unpin,
    (T,): for<'row> FromRow<'row, SqliteRow>,
{
    Ok(sqlx::query_scalar(statement).fetch_all(db).await?)
}

/// What a refused call tells whoever made it.
pub(crate) fn refusal<T>(result: Result<T>) -> String {
    let refused = result.err().expect("the call must be refused");
    refused.to_string()
}

/// Makes every `write`, such as `UPDATE ON work_runs`, fail until
/// `accept_writes`.
pub(crate) async fn refuse_writes(db: &SqlitePool, write: &str) -> Result<()> {
    let trigger = format!(
        "CREATE TRIGGER refused BEFORE {write} BEGIN SELECT RAISE(ABORT, 'write refused'); END"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(trigger))
        .execute(db)
        .await?;
    Ok(())
}

/// Takes back what `refuse_writes` did.
pub(crate) async fn accept_writes(db: &SqlitePool) -> Result<()> {
    sqlx::query("DROP TRIGGER refused").execute(db).await?;
    Ok(())
}

/// One message the journal kept.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Kept {
    pub role: String,
    pub text: String,
    pub turn: String,
}

/// The roles a journal kept, in the order it kept them.
pub(crate) fn roles(kept: &[Kept]) -> Vec<&str> {
    kept.iter().map(|message| message.role.as_str()).collect()
}

/// What a journal kept, as who said what.
pub(crate) fn lines(kept: &[Kept]) -> Vec<(&str, &str)> {
    kept.iter()
        .map(|message| (message.role.as_str(), message.text.as_str()))
        .collect()
}

/// What the person saw of one turn.
#[derive(Default)]
pub(crate) struct Watched {
    /// The text on the screen when the turn ended: a retraction clears it.
    pub text: String,
    pub turn: w::TurnState,
    /// Everything that happened, in the order it did, which is how a test says
    /// that one thing came before another.
    steps: Vec<Step>,
}

/// One thing that happened to what the person saw.
enum Step {
    /// These words were shown.
    Shown(String),
    /// What was shown was taken back.
    Cleared,
    /// These words were kept as the companion's own.
    Kept(String),
}

impl Watched {
    /// When the words `words` were first shown, as a place among the steps.
    pub(crate) fn showing(&self, words: &str) -> Result<usize> {
        self.at(|step| matches!(step, Step::Shown(text) if text.contains(words)))
            .with_context(|| format!("nobody saw \"{words}\""))
    }

    /// When the words `words` were first kept.
    pub(crate) fn keeping(&self, words: &str) -> Result<usize> {
        self.at(|step| matches!(step, Step::Kept(text) if text.contains(words)))
            .with_context(|| format!("nothing kept \"{words}\""))
    }

    /// When what was shown was first taken back.
    pub(crate) fn clearing(&self) -> Result<usize> {
        self.at(|step| matches!(step, Step::Cleared))
            .context("nothing was taken back")
    }

    /// What the companion said that was kept.
    pub(crate) fn kept(&self) -> Vec<&str> {
        self.steps
            .iter()
            .filter_map(|step| match step {
                Step::Kept(text) => Some(text.as_str()),
                Step::Shown(_) | Step::Cleared => None,
            })
            .collect()
    }

    fn at(&self, found: impl Fn(&Step) -> bool) -> Option<usize> {
        self.steps.iter().position(found)
    }
}

/// A connected device. Dropping it does not disconnect it.
pub(crate) struct TestDevice {
    pub id: String,
    pub inbox: mpsc::UnboundedReceiver<w::HostMessage>,
    host: Host,
}

impl TestDevice {
    /// The next operation it is offered.
    pub(crate) async fn offered(&mut self) -> Result<w::DeviceOperation> {
        Ok(*until(async || {
            Ok(self
                .inbox
                .recv()
                .await
                .and_then(|message| match message.payload? {
                    w::host_message::Payload::Operation(operation) => Some(operation),
                    _ => None,
                }))
        })
        .await?)
    }

    /// Claims an operation and says it is done, with what it returned as json.
    pub(crate) async fn finish(
        &self,
        operation: &w::DeviceOperation,
        result_json: &str,
    ) -> Result<()> {
        self.answer(w::OperationResult {
            id: operation.id.clone(),
            outcome: w::Outcome::Completed.into(),
            result_json: result_json.into(),
            ..Default::default()
        })
        .await
    }

    /// Claims an operation and answers what it returned.
    pub(crate) async fn answer(&self, result: w::OperationResult) -> Result<()> {
        let id = result.id.clone();
        let device = self.id.clone();
        self.host
            .call(async move |actor| {
                actor.operations.claim(&actor.devices, &device, &id)?;
                actor.operations.finish(&device, result)
            })
            .await
    }
}

/// The gesture a device offers the dialogue: it changes nothing, so nobody is
/// asked.
pub(crate) fn gesture() -> w::Capability {
    w::Capability {
        name: "body.motion".into(),
        schema_json: r#"{"type":"object","properties":{"window":{"type":"string"}}}"#.into(),
        read_only: true,
        dialogue: true,
        ..Default::default()
    }
}

/// The eye of a device, whose reports the host accepts.
pub(crate) fn eye() -> w::Capability {
    w::Capability {
        name: "eye.sense".into(),
        schema_json: r#"{"type":"object"}"#.into(),
        sense: true,
        ..Default::default()
    }
}

/// Serves `router` on a loopback port while the handle is held; answers its base
/// URL too.
pub(crate) async fn serve(router: axum::Router) -> Result<(Serving, String)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let serving = tokio::spawn(async move { axum::serve(listener, router).await });
    Ok((AbortOnDropHandle::new(serving), base))
}

/// The answers a person saved, by the key of each setting.
pub(crate) fn answers(pairs: &[(&str, &str)]) -> w::SettingValues {
    let owned = |(key, value): &(&str, &str)| ((*key).to_owned(), (*value).to_owned());
    pairs.iter().map(owned).collect()
}

/// Has `ene` remember one fact.
pub(crate) fn remember(text: &str, importance: u32) -> w::MemoryChange {
    change_memory(memory_change::Remember {
        fact: fact(text, importance).into(),
        ..Default::default()
    })
}

/// Has `ene` replace what `memory` says.
pub(crate) fn correct(memory: &w::Memory, text: &str) -> w::MemoryChange {
    change_memory(memory_change::Correct {
        id: memory.id.clone(),
        fact: fact(text, memory.importance).into(),
        ..Default::default()
    })
}

/// Has `ene` stop bringing `memory` up.
pub(crate) fn forget(memory: &w::Memory) -> w::MemoryChange {
    change_memory(memory_change::Change::Forget(memory.id.clone()))
}

/// Takes `memory` away for good.
pub(crate) fn erasure(memory: &w::Memory) -> w::MemoryErasure {
    w::MemoryErasure {
        companion_id: "ene".into(),
        id: memory.id.clone(),
        ..Default::default()
    }
}

/// What a person who looks for `text` among the memories of `ene` asks.
pub(crate) fn looking_for(text: &str) -> w::MemoryQuery {
    w::MemoryQuery {
        companion_id: "ene".into(),
        query: text.into(),
        limit: 20,
        ..Default::default()
    }
}

/// Every memory of `ene` that person finds.
pub(crate) async fn found(actor: &Actor, text: &str) -> Result<Vec<w::Memory>> {
    let query = looking_for(text);
    let found = crate::memory::find(&actor.db, &actor.host.models, &query);
    Ok(found.await?.items)
}

fn change_memory(change: impl Into<Option<memory_change::Change>>) -> w::MemoryChange {
    w::MemoryChange {
        companion_id: "ene".into(),
        change: change.into(),
        ..Default::default()
    }
}

fn fact(text: &str, importance: u32) -> w::MemoryFact {
    w::MemoryFact {
        text: text.into(),
        importance,
        ..Default::default()
    }
}

impl Setup {
    /// A host on `state` with this repository's characters, whose secrets are
    /// forgotten with it.
    pub(crate) fn on(state: &Path) -> Result<Self> {
        Ok(Self {
            state: state.to_owned(),
            characters: crate::companion::bundled::repository(),
            keychain: Keychain::Memory(Arc::default()),
            local: Local::new(state.join("local"), BTreeMap::new())?,
            workspace: None,
            grants: grants::Defaults::default(),
        })
    }
}

impl Actor {
    /// Saves a connection that states no key.
    pub(crate) async fn put_connection(
        &mut self,
        connection: w::Connection,
    ) -> Result<w::Connection> {
        Ok(self.save_connection(connection, Key::Keep).await?.0)
    }

    /// A run of `companion` that has not ended.
    pub(crate) fn test_run(&mut self, companion: &str) -> Operation {
        let cancel = self.host.shutdown.child_token();
        let operation = Operation::run(companion, "run", String::new(), cancel);
        let running = crate::work::InFlight::started(operation.clone());
        self.work.insert("session".into(), running);
        operation
    }
}

/// A folder for the state of one test.
///
/// Windows keeps a folder whose files are open, and a database closes a moment
/// after the test that dropped it, so what the runs of an hour ago left behind is
/// removed here.
pub(crate) fn folder() -> Result<TempDir> {
    static SWEPT: Once = Once::new();
    let folders = std::env::temp_dir().join("ene-host-tests");
    std::fs::create_dir_all(&folders)?;
    SWEPT.call_once(|| {
        let hour = Duration::from_hours(1);
        for left in std::fs::read_dir(&folders).into_iter().flatten().flatten() {
            let made = left.metadata().and_then(|left| left.modified());
            if made.is_ok_and(|made| made.elapsed().is_ok_and(|age| age > hour)) {
                let _in_use = std::fs::remove_dir_all(left.path());
            }
        }
    });
    Ok(tempfile::tempdir_in(folders)?)
}

/// An actor nothing runs: a test calls what an actor turn would, and what that
/// spawns finds the host stopped.
pub(crate) struct TestActor {
    actor: Actor,
    state: TempDir,
    keychain: Keychain,
}

impl TestActor {
    pub(crate) async fn new() -> Result<Self> {
        Self::reopen(folder()?, Keychain::Memory(Arc::default())).await
    }

    /// An actor on `state` whose secrets are the ones `keychain` holds.
    async fn reopen(state: TempDir, keychain: Keychain) -> Result<Self> {
        let setup = Setup {
            keychain: keychain.clone(),
            ..Setup::on(state.path())?
        };
        let (actor, _jobs) = Actor::open(setup).await?;
        Ok(Self {
            actor,
            state,
            keychain,
        })
    }

    /// The actor the next start reads from the same state.
    pub(crate) async fn restart(self) -> Result<Self> {
        self.actor.db.close().await;
        Self::reopen(self.state, self.keychain).await
    }
}

/// The models of a host nobody configured.
pub(crate) async fn models() -> Result<Models> {
    Ok(TestActor::new().await?.host.models.clone())
}

impl Deref for TestActor {
    type Target = Actor;

    fn deref(&self) -> &Actor {
        &self.actor
    }
}

impl DerefMut for TestActor {
    fn deref_mut(&mut self) -> &mut Actor {
        &mut self.actor
    }
}

/// A running host, and what it published since it started.
///
/// It runs on threads of its own, as the real one does, so dropping it can wait
/// until it has stopped.
pub(crate) struct TestHost {
    pub host: Host,
    pub events: broadcast::Receiver<w::Event>,
    state: Arc<TempDir>,
    thread: Option<JoinHandle<()>>,
}

impl TestHost {
    pub(crate) async fn new() -> Result<Self> {
        Self::on(Arc::new(folder()?)).await
    }

    async fn on(state: Arc<TempDir>) -> Result<Self> {
        let runtime = Runtime::new()?;
        let starting = runtime.spawn(Actor::start(Setup::on(state.path())?));
        let (host, stopped) = starting.await??;
        let thread = std::thread::spawn(move || {
            let _stopped = runtime.block_on(stopped);
        });
        let events = host
            .call(async |actor| Ok(actor.events.subscribe()))
            .await?;
        Ok(Self {
            host,
            events,
            state,
            thread: Some(thread),
        })
    }

    /// The host the next start opens on the same state.
    pub(crate) async fn restart(self) -> Result<Self> {
        let state = Arc::clone(&self.state);
        drop(self);
        Self::on(state).await
    }

    /// A host that assigns `roles` to `models`, which every companion follows.
    /// Only a test about a companion's own choice gives one a model.
    pub(crate) async fn with(models: &Scripted, roles: &[Role]) -> Result<Self> {
        let host = Self::new().await?;
        let (endpoint, roles) = (models.endpoint.clone(), roles.to_vec());
        host.call(async move |actor| assign(actor, &endpoint, &roles).await)
            .await?;
        Ok(host)
    }

    /// Types this to `ene`, and answers the id of the turn that answers it.
    pub(crate) async fn say(&self, text: &str) -> Result<String> {
        self.ask(w::SendRequest {
            companion_id: "ene".into(),
            text: text.into(),
            ..Default::default()
        })
        .await
    }

    /// Types this as the message the client already sent under `message_id`,
    /// which is how a person sends the same words again.
    pub(crate) async fn say_as(&self, message_id: &str, text: &str) -> Result<String> {
        self.ask(w::SendRequest {
            companion_id: "ene".into(),
            text: text.into(),
            message_id: message_id.into(),
            ..Default::default()
        })
        .await
    }

    /// Delivers what waits in the inbox now, without the pause before a retry.
    pub(crate) async fn retry_waiting(&self) -> Result<()> {
        self.call(async |actor| {
            sqlx::query("UPDATE inbox SET ready_at=0")
                .execute(&actor.db)
                .await?;
            crate::inbox::deliver(actor).await
        })
        .await
    }

    async fn ask(&self, request: w::SendRequest) -> Result<String> {
        let receipt = self
            .call(async move |actor| actor.send(request).await)
            .await?;
        Ok(receipt.id)
    }

    /// Asks `ene` to work on `instruction`.
    pub(crate) async fn work(&self, instruction: &str) -> Result<Submitted> {
        let instruction = instruction.to_owned();
        self.call(async move |actor| actor.submit_work("ene", "", instruction, None).await)
            .await
    }

    /// Reads the events up to the end of the turn that ends next, as a client
    /// shows them.
    pub(crate) async fn watch(&mut self) -> Result<Watched> {
        let mut watched = Watched::default();
        tokio::time::timeout(WAIT, async {
            loop {
                match self.events.recv().await?.payload {
                    Some(Payload::Delta(delta)) => match delta.change {
                        Some(Change::Text(text)) => {
                            watched.text.push_str(&text);
                            watched.steps.push(Step::Shown(text));
                        }
                        Some(Change::Cleared(_)) => {
                            watched.text.clear();
                            watched.steps.push(Step::Cleared);
                        }
                        None => {}
                    },
                    Some(Payload::Message(message)) => {
                        if message.role == w::message::Role::Assistant {
                            watched.steps.push(Step::Kept(message.text));
                        }
                    }
                    // A turn says that it is running before it streams; only the
                    // verdict that follows ends the wait.
                    Some(Payload::Turn(turn)) if turn.outcome != w::Outcome::Running => {
                        watched.turn = *turn;
                        return Ok::<_, anyhow::Error>(watched);
                    }
                    _ => {}
                }
            }
        })
        .await?
    }

    /// Reads the turns that end until one completes, past the ones a later input
    /// replaced.
    pub(crate) async fn watch_completed(&mut self) -> Result<Watched> {
        until(async || {
            let watched = self.watch().await?;
            Ok((watched.turn.outcome == w::Outcome::Completed).then_some(watched))
        })
        .await
    }

    /// What the journal of `ene` holds, in order.
    pub(crate) async fn journal(&self) -> Result<Vec<Kept>> {
        self.call(async |actor| {
            let kept = sqlx::query_as(
                "SELECT role, text, turn_id AS turn FROM conversation_messages
                 WHERE companion_id = 'ene' ORDER BY position",
            );
            Ok(kept.fetch_all(&actor.db).await?)
        })
        .await
    }

    /// Connects a device that declares `capabilities`, and brings `ene` to it.
    pub(crate) async fn device(&self, capabilities: Vec<w::Capability>) -> Result<TestDevice> {
        let (_, inbox) = self
            .call(async move |actor| {
                let connected = connect(actor, DEVICE, capabilities).await?;
                activate(actor, "ene", DEVICE).await?;
                Ok(connected)
            })
            .await?;
        Ok(TestDevice {
            id: DEVICE.into(),
            inbox,
            host: self.host.clone(),
        })
    }

    pub(crate) fn state(&self) -> &Path {
        self.state.path()
    }

    /// Serves the API of this host while the handle is held; answers what a client
    /// reaches it with too.
    pub(crate) async fn served(&self) -> Result<(Serving, HttpClient, ClientConfig)> {
        const TOKEN: &str = "test-token";
        let guard = Guard::with_allowed_hosts(TOKEN.into(), "");
        let (serving, base) = serve(api::router(self.host.clone(), guard)).await?;
        let (http, config) = w::connect(&format!("{base}/rpc"), TOKEN)?;
        Ok((serving, http, config))
    }

    /// The next card a call raises.
    pub(crate) async fn next_card(&mut self) -> Result<w::Approval> {
        until(async || {
            Ok(match self.events.recv().await?.payload {
                Some(Payload::Approval(card)) => Some(*card),
                _ => None,
            })
        })
        .await
    }

    /// The cards raised since the last look, without waiting for one.
    pub(crate) fn cards(&mut self) -> Vec<w::Approval> {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .filter_map(|event| match event.payload? {
                Payload::Approval(card) => Some(*card),
                _ => None,
            })
            .collect()
    }

    pub(crate) async fn answer(&self, card: &w::Approval, choice: Choice) -> Result<()> {
        let answer = w::ApprovalAnswer {
            id: card.id.clone(),
            choice: choice.into(),
            ..Default::default()
        };
        self.call(async move |actor| crate::approval::answer(actor, answer).await)
            .await?;
        Ok(())
    }

    /// Saves a rule for every receiver of `operation`.
    pub(crate) async fn rule(&self, effect: w::RuleEffect, operation: &str) -> Result<()> {
        let rule = w::Rule {
            operation: operation.into(),
            effect: effect.into(),
            ..Default::default()
        };
        self.call(async move |actor| actor.put_rule(rule).await)
            .await?;
        Ok(())
    }
}

impl Deref for TestHost {
    type Target = Host;

    fn deref(&self) -> &Host {
        &self.host
    }
}

impl Drop for TestHost {
    fn drop(&mut self) {
        self.host.shutdown.cancel();
        if let Some(thread) = self.thread.take() {
            let _stopped = thread.join();
        }
    }
}

/// The dialogue turn `turn` of `companion` in flight, started by `cause`.
pub(crate) fn heard(
    actor: &mut Actor,
    companion: &str,
    turn: &str,
    cause: Cause,
    input: &str,
) -> Arc<Dialogue> {
    let dialogue = Arc::new(actor.dialogue(companion, turn.into(), input.into(), cause));
    actor
        .conversations
        .turns
        .insert(companion.into(), Turn::new(Arc::clone(&dialogue)));
    dialogue
}

/// The dialogue turn `id` of `companion` in flight, which the test answers
/// itself.
pub(crate) fn turn(actor: &mut Actor, companion: &str, id: &str) -> Operation {
    let dialogue = heard(actor, companion, id, Cause::Typed, "");
    Operation::turn(companion, id, "", dialogue.cancel.clone())
}

/// A work run of `ene` in flight, which the test answers itself.
pub(crate) async fn run(host: &Host) -> Result<Operation> {
    host.call(async |actor| Ok(actor.test_run("ene"))).await
}

/// Seeds the session `session` of `companion` with a run in flight, as
/// `submit_work` leaves it, with the map entry that owns it.
pub(crate) async fn running(
    actor: &mut Actor,
    session: &str,
    companion: &str,
) -> Result<Operation> {
    let mut db = actor.db.acquire().await?;
    crate::work::runs::add_session(&mut db, session, companion).await?;
    let run = crate::work::runs::add_run(&mut db, session, "check a fixture").await?;
    crate::work::runs::start(&mut db, &run, crate::actor::now()).await?;
    drop(db);
    let operation = Operation::run(
        companion,
        &run,
        "check a fixture".into(),
        actor.host.shutdown.child_token(),
    );
    actor.work.insert(
        session.to_owned(),
        crate::work::InFlight::started(operation.clone()),
    );
    Ok(operation)
}

/// A model provider reached at `endpoint` and spoken to over `adapter`.
pub(crate) fn provider(adapter: &str, endpoint: &str) -> w::ModelProvider {
    w::ModelProvider {
        adapter: adapter.into(),
        at: Some(w::model_provider::At::Endpoint(endpoint.into())),
        ..Default::default()
    }
}

/// The model provider `provider` of a plugin, spoken to over `adapter`.
pub(crate) fn plugin_provider(adapter: &str, plugin: &str, provider: &str) -> w::ModelProvider {
    w::ModelProvider {
        adapter: adapter.into(),
        at: w::PluginProvider {
            plugin_id: plugin.into(),
            provider: provider.into(),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    }
}

/// The connection `id` to `target`, as a person configured it.
pub(crate) fn connection_to(id: &str, target: impl Into<Option<Target>>) -> w::Connection {
    w::Connection {
        id: id.into(),
        name: id.into(),
        enabled: true,
        target: target.into(),
        ..Default::default()
    }
}

/// An MCP server reached over `transport`.
pub(crate) fn mcp(transport: impl Into<Option<Transport>>) -> w::McpServer {
    w::McpServer {
        transport: transport.into(),
        ..Default::default()
    }
}

/// A connection to an MCP server reached over HTTP.
pub(crate) fn mcp_http(id: &str, url: &str) -> w::Connection {
    let http = w::McpHttp {
        url: url.into(),
        ..Default::default()
    };
    connection_to(id, mcp(http))
}

/// The program the host starts, and what it is started with.
pub(crate) fn command(program: &str, args: &[&str]) -> w::Command {
    w::Command {
        program: program.into(),
        args: args.iter().map(|&arg| arg.into()).collect(),
        ..Default::default()
    }
}

/// A connection to an agent started as `program` with `args`.
pub(crate) fn agent(id: &str, program: &str, args: &[&str]) -> w::Connection {
    connection_to(id, command(program, args))
}
