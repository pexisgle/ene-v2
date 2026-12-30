#![allow(
    clippy::allow_attributes,
    dead_code,
    reason = "shared integration test helpers are used unevenly across test binaries"
)]
#![expect(
    unreachable_pub,
    reason = "shared integration test helpers are imported via private mod support"
)]

//! What the integration tests share: a real bound `ene-host` on a fresh state
//! folder, one local OpenAI-compatible model server, and raw HTTP and Control WS
//! clients for the routes and frames `ene-client-sdk` leaves to a client author.
//!
//! Nothing on the host side is mocked: every test talks to a listening socket
//! and reads back what the real store, kernel and plugins did.

use anyhow::{Context as _, bail, ensure};
use ene_client_sdk::HostHttpClient;
use ene_client_sdk::control::{CONTROL_WS_PATH, ControlConfig, ControlSession};
use ene_domain::expression::ExpressionKind;
use ene_domain::id::{ClientId, CompanionId, PluginId, UtteranceId};
use ene_domain::types::{BodyCatalog, ClientRole, ErrorReason, LocalizedText, Profile};
use ene_host::{HostConfig, HostServer, RunningHost};
use ene_plugin_abi::descriptor::PluginDescriptor;
use ene_plugin_abi::host::HostPlugin;
use ene_protocol::control::{
    ChatMessagePayload, ErrorPayload, PresenceCaps, ServerControlMessage, StateSettingsPayload,
    StateSnapshotPayload, TurnFailure, TurnPhase,
};
use ene_protocol::envelope::RawEnvelope;
use ene_protocol::http::ErrorResponse;
use ene_store::credentials::SecretStore;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

/// How long one test waits for a frame or an answer already on its way.
pub const TIMEOUT: Duration = Duration::from_secs(20);

/// The companion the bundled character declares.
pub const COMPANION: &str = "ene";
/// The local presence this device is issued at boot.
pub const LOCAL_CLIENT: &str = "local-desktop";
/// The text a [`Model`] streams once its script ran out.
pub const DEFAULT_ANSWER: &str = "はい。";

/// A running host with the handles a test needs.
pub struct TestHost {
    pub host: RunningHost,
    /// A client holding this device's own token.
    pub http: HostHttpClient,
    /// The state folder, kept alive for the test's lifetime.
    pub temp: TempDir,
}

impl TestHost {
    /// A host on a fresh state folder, with the repository's characters.
    pub async fn start() -> anyhow::Result<Self> {
        Self::start_with(Vec::new()).await
    }

    /// The same host with these extra plugins beside the bundled ones.
    pub async fn start_with(plugins: Vec<Arc<dyn HostPlugin>>) -> anyhow::Result<Self> {
        let temp = tempfile::tempdir().context("a temporary state folder")?;
        let config = HostConfig::new(temp.path())
            .with_secrets(SecretStore::memory())
            .with_assets(assets())
            .with_plugins(plugins);
        let host = HostServer::start(config).await?;
        let http = HostHttpClient::new(host.base_url.clone(), Some(host.local_token.clone()));
        Ok(Self { host, http, temp })
    }

    /// The same host with `model` saved in the language slot.
    pub async fn with_model(self, model: &Model) -> anyhow::Result<Self> {
        connect(&self.http, &model.base_url).await?;
        assign(&self.http, &["language"]).await?;
        Ok(self)
    }

    /// The same host with `model` in the language and embedding slots, so
    /// `ene.memory` recalls through its whole hybrid search.
    pub async fn with_model_and_embedding(self, model: &Model) -> anyhow::Result<Self> {
        connect(&self.http, &model.base_url).await?;
        assign(&self.http, &["language", "embedding"]).await?;
        Ok(self)
    }

    /// A client without a token, for the routes that must refuse one.
    pub fn anonymous(&self) -> HostHttpClient {
        HostHttpClient::new(self.host.base_url.clone(), None)
    }

    /// A client holding `token`.
    pub fn with_token(&self, token: &str) -> HostHttpClient {
        HostHttpClient::new(self.host.base_url.clone(), Some(token.to_owned()))
    }

    /// The Control WS configuration of this device's own presence.
    pub fn desk(&self) -> ControlConfig {
        self.control(LOCAL_CLIENT, &self.host.local_token)
    }

    /// The Control WS configuration of one device, declaring a presence that
    /// can play the expression a test's model fires.
    pub fn control(&self, client_id: &str, token: &str) -> ControlConfig {
        ControlConfig {
            base_url: self.host.base_url.clone(),
            token: token.to_owned(),
            client_id: ClientId::from(client_id),
            label: format!("{client_id} device"),
            presence: Some(PresenceCaps {
                body: Some(BodyCatalog {
                    expressions: vec!["happy".to_owned()],
                    motions: Vec::new(),
                    looks: Vec::new(),
                    effects: Vec::new(),
                }),
            }),
            node: None,
        }
    }

    /// The state folder the store keeps `ene.sqlite` in.
    pub fn state_dir(&self) -> &Path {
        self.temp.path()
    }

    /// The address the host answers on.
    pub fn addr(&self) -> SocketAddr {
        self.host.addr
    }
}

/// The profile of a companion a test creates itself.
pub fn profile(name: &str) -> Profile {
    Profile {
        name: name.to_owned(),
        persona: "a test companion".to_owned(),
        speech: "briefly".to_owned(),
        facets: Vec::new(),
        examples: Vec::new(),
        background: Vec::new(),
        expressions: Vec::new(),
    }
}

/// The repository's `assets/` folder.
pub fn assets() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets")
}

/// Saves the `mock` OpenAI-compatible connection at `endpoint`.
pub async fn connect(http: &HostHttpClient, endpoint: &str) -> anyhow::Result<()> {
    http.put_connection(
        &ene_domain::id::ConnectionId::from("mock"),
        &ene_protocol::http::PutConnectionRequest {
            display_name: "Mock provider".to_owned(),
            provider: PluginId::from("ene.providers"),
            settings: connection_settings(endpoint, None),
            revision: 0,
        },
    )
    .await
    .map_err(|error| anyhow::anyhow!("the connection was refused: {error}"))
}

/// The settings one OpenAI-compatible connection is saved with.
pub fn connection_settings(
    endpoint: &str,
    api_key: Option<&str>,
) -> std::collections::BTreeMap<String, Value> {
    let mut settings = std::collections::BTreeMap::from([
        ("adapter".to_owned(), json!("openai_compatible")),
        ("endpoint".to_owned(), json!(format!("{endpoint}/v1"))),
    ]);
    if let Some(key) = api_key {
        settings.insert("api_key".to_owned(), json!(key));
    }
    settings
}

/// Assigns the saved `mock` connection to every slot in `slots`.
pub async fn assign(http: &HostHttpClient, slots: &[&str]) -> anyhow::Result<()> {
    use ene_protocol::control::ModelAssignmentEntry;

    http.put_model_assignments(&ene_protocol::http::PutModelAssignmentsRequest {
        assignments: slots
            .iter()
            .map(|slot| ModelAssignmentEntry {
                slot: (*slot).to_owned(),
                connection_id: ene_domain::id::ConnectionId::from("mock"),
                model: "mock-model".to_owned(),
                settings: Default::default(),
                revision: 0,
            })
            .collect(),
    })
    .await
    .map_err(|error| anyhow::anyhow!("the assignment was refused: {error}"))
}

/// Pairs one device as this host's owner and answers its token.
///
/// The device half of the SAS material is made here, exactly as a real client
/// would: the host's answer carries only its own nonce.
pub async fn pair_device(
    host: &TestHost,
    client_id: &str,
    roles: Vec<ClientRole>,
) -> anyhow::Result<String> {
    let created = create_pairing(host, client_id, roles).await?;
    host.http.approve_pairing(&created.pairing_id).await?;
    host.anonymous()
        .poll_pairing(&created.pairing_id, &created.secret)
        .await?
        .token
        .context("the approved token was collected by the device")
}

/// Applies for one device's token, without approving it.
pub async fn create_pairing(
    host: &TestHost,
    client_id: &str,
    roles: Vec<ClientRole>,
) -> anyhow::Result<ene_protocol::http::CreatePairingResponse> {
    host.http
        .create_pairing(&ene_protocol::http::CreatePairingRequest {
            client_id: ClientId::from(client_id),
            label: format!("{client_id} device"),
            roles,
            client_nonce: format!("{client_id}-nonce"),
        })
        .await
        .map_err(|error| anyhow::anyhow!("the pairing was refused: {error}"))
}

/// The token files still waiting in `<runtime_dir>/pairings`.
pub fn parked_tokens(host: &TestHost) -> anyhow::Result<Vec<PathBuf>> {
    let folder = host.state_dir().join("runtime").join("pairings");
    let mut found = Vec::new();
    if !folder.exists() {
        return Ok(found);
    }
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        if path.extension().is_some_and(|name| name == "token") {
            found.push(path);
        }
    }
    Ok(found)
}

/// One answer a [`Model`] streams for a chat call.
#[derive(Clone, Debug)]
pub enum Scripted {
    /// Assistant text, one streamed chunk per part.
    Text(Vec<String>),
    /// One assistant tool call, with its arguments as the object the tool gets.
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
}

impl Scripted {
    /// One sentence, streamed as one chunk.
    pub fn text(text: &str) -> Self {
        Self::Text(vec![text.to_owned()])
    }

    /// One sentence in parts, so a holding model can stop between two.
    pub fn parts(parts: &[&str]) -> Self {
        Self::Text(parts.iter().map(|part| (*part).to_owned()).collect())
    }

    /// A tool call of `name`, made under `id`.
    pub fn tool_call(id: &str, name: &str, arguments: Value) -> Self {
        Self::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        }
    }
}

/// A local OpenAI-compatible server: each chat call answers with the next
/// scripted answer, each embedding call with a bag of characters, and a
/// [`Model::start_holding`] instance writes its answer in two pieces so a client
/// can connect while the rest is still on its way.
///
/// The embeddings are a bag of characters, so two texts that share characters
/// point the same way: enough for the hybrid index to rank a memory as related
/// to the words that ask for it.
#[derive(Clone, Debug)]
pub struct Model {
    /// The base URL a connection points at.
    pub base_url: String,
    /// Every chat completion body it received, in order.
    pub requests: Arc<Mutex<Vec<Value>>>,
    /// Every embedding body it received, in order.
    pub embeddings: Arc<Mutex<Vec<Value>>>,
    keys: Arc<Mutex<Vec<Option<String>>>>,
    script: Arc<Mutex<VecDeque<Scripted>>>,
    /// Signalled once the opening of a held answer has gone out.
    opened: Arc<Semaphore>,
    /// Lets the rest of a held answer go.
    rest: Arc<Semaphore>,
    holding: bool,
}

impl Model {
    /// A model on a free loopback port answering `script` in order.
    pub async fn start(script: Vec<Scripted>) -> anyhow::Result<Self> {
        Self::start_with(script, false).await
    }

    /// The same model, writing each answer in two pieces: the opening goes out,
    /// then it waits for [`Model::release`].
    pub async fn start_holding(script: Vec<Scripted>) -> anyhow::Result<Self> {
        Self::start_with(script, true).await
    }

    async fn start_with(script: Vec<Scripted>, holding: bool) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let model = Self {
            base_url: format!("http://{addr}"),
            requests: Arc::default(),
            embeddings: Arc::default(),
            keys: Arc::default(),
            script: Arc::new(Mutex::new(script.into())),
            opened: Arc::new(Semaphore::new(0)),
            rest: Arc::new(Semaphore::new(0)),
            holding,
        };
        let served = model.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let served = served.clone();
                tokio::spawn(async move { served.answer(stream).await });
            }
        });
        Ok(model)
    }

    /// How many chat calls the provider plugin made.
    pub fn calls(&self) -> usize {
        self.requests.lock().map_or(0, |held| held.len())
    }

    /// How many embedding calls the provider plugin made.
    pub fn embedding_calls(&self) -> usize {
        self.embeddings.lock().map_or(0, |held| held.len())
    }

    /// The body of the last chat call, as the provider sent it.
    pub fn last_request(&self) -> anyhow::Result<Value> {
        self.requests
            .lock()
            .ok()
            .and_then(|held| held.last().cloned())
            .context("the model was never called")
    }

    /// The bearer token the last request carried, if any.
    pub fn last_key(&self) -> Option<String> {
        self.keys.lock().ok()?.last().cloned().flatten()
    }

    /// Waits until the opening of a held answer has gone out.
    pub async fn wait_opened(&self) -> anyhow::Result<()> {
        let permit = tokio::time::timeout(TIMEOUT, self.opened.acquire())
            .await
            .context("the model never started its answer")?
            .context("the model was dropped")?;
        permit.forget();
        Ok(())
    }

    /// Lets the rest of a held answer go.
    pub fn release(&self) {
        self.rest.add_permits(1);
    }

    /// Answers one request on its own connection.
    async fn answer(&self, mut stream: TcpStream) {
        let Some((head, body)) = read_request(&mut stream).await else {
            return;
        };
        if let Ok(mut held) = self.keys.lock() {
            held.push(bearer_of(&head));
        }
        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if head.contains("/chat/completions") {
            if let Ok(mut held) = self.requests.lock() {
                held.push(request);
            }
            let answer = self
                .script
                .lock()
                .ok()
                .and_then(|mut held| held.pop_front())
                .unwrap_or_else(|| Scripted::text(DEFAULT_ANSWER));
            let _streamed = self.stream_answer(&mut stream, &answer).await;
        } else if head.contains("/embeddings") {
            if let Ok(mut held) = self.embeddings.lock() {
                held.push(request.clone());
            }
            let _written = respond(&mut stream, &embeddings_of(&request)).await;
        } else if head.contains("/models") {
            let _written = respond(&mut stream, &model_list()).await;
        } else {
            let _written = respond_with(&mut stream, "404 Not Found", "").await;
        }
    }

    /// Streams one answer, holding it in the middle when this model does.
    async fn stream_answer(
        &self,
        stream: &mut TcpStream,
        answer: &Scripted,
    ) -> std::io::Result<()> {
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                  Cache-Control: no-cache\r\nTransfer-Encoding: chunked\r\n\
                  Connection: close\r\n\r\n",
            )
            .await?;
        let mut records = sse_records(answer);
        if self.holding {
            let opening = records.drain(..2.min(records.len())).collect::<String>();
            write_chunk(stream, &opening).await?;
            self.opened.add_permits(1);
            match tokio::time::timeout(TIMEOUT, self.rest.acquire()).await {
                Ok(Ok(permit)) => permit.forget(),
                _ => return Ok(()),
            }
        }
        let rest = records.concat();
        if !rest.is_empty() {
            write_chunk(stream, &rest).await?;
        }
        stream.write_all(b"0\r\n\r\n").await
    }
}

/// Reads one request's head and the body its `Content-Length` announces.
async fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    loop {
        stream.read_exact(&mut byte).await.ok()?;
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).await.ok()?;
    Some((head, body))
}

/// Writes one complete answer with a `status` head and `body` text.
async fn respond_with(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await
}

/// Writes one complete JSON answer.
async fn respond(stream: &mut TcpStream, value: &Value) -> std::io::Result<()> {
    respond_with(stream, "200 OK", &value.to_string()).await
}

/// Writes one chunk of a chunked answer.
async fn write_chunk(stream: &mut TcpStream, text: &str) -> std::io::Result<()> {
    stream
        .write_all(format!("{:x}\r\n{text}\r\n", text.len()).as_bytes())
        .await
}

/// The bearer token a request head carried.
fn bearer_of(head: &str) -> Option<String> {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))?
        .1
        .trim()
        .strip_prefix("Bearer ")
        .map(str::to_owned)
}

/// One chunk of an OpenAI-compatible stream.
fn chunk(delta: &Value, finish_reason: Option<&str>) -> String {
    let payload = json!({
        "object": "chat.completion.chunk",
        "id": "chatcmpl-scripted",
        "model": "mock-model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }],
    });
    format!("data: {payload}\n\n")
}

/// The server-sent events one scripted answer streams, one record each.
fn sse_records(answer: &Scripted) -> Vec<String> {
    let mut records = Vec::new();
    match answer {
        Scripted::Text(parts) => {
            records.push(chunk(&json!({ "role": "assistant", "content": "" }), None));
            for part in parts {
                records.push(chunk(&json!({ "content": part }), None));
            }
            records.push(chunk(&json!({}), Some("stop")));
        }
        Scripted::ToolCall {
            id,
            name,
            arguments,
        } => {
            records.push(chunk(
                &json!({
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": arguments.to_string() },
                    }],
                }),
                None,
            ));
            records.push(chunk(&json!({}), Some("tool_calls")));
        }
    }
    // The trailing usage chunk is what `GET /v1/usage` counts.
    let usage = json!({
        "object": "chat.completion.chunk",
        "id": "chatcmpl-scripted",
        "model": "mock-model",
        "choices": [],
        "usage": { "prompt_tokens": 12, "completion_tokens": 7, "total_tokens": 19 },
    });
    records.push(format!("data: {usage}\n\n"));
    records.push("data: [DONE]\n\n".to_owned());
    records
}

/// The model catalogue an OpenAI-compatible server lists.
fn model_list() -> Value {
    json!({ "object": "list", "data": [{ "id": "mock-model", "object": "model", "owned_by": "mock" }] })
}

/// The width of the deterministic embedding a [`Model`] answers with.
const EMBEDDING_WIDTH: usize = 64;

/// An OpenAI-compatible embeddings answer over a bag of characters.
fn embeddings_of(request: &Value) -> Value {
    let data = request
        .get("input")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |inputs| {
            inputs
                .iter()
                .filter_map(Value::as_str)
                .enumerate()
                .map(|(index, text)| {
                    json!({ "object": "embedding", "index": index, "embedding": bag(text) })
                })
                .collect()
        });
    json!({
        "object": "list",
        "data": data,
        "model": "mock-model",
        "usage": { "prompt_tokens": 1, "total_tokens": 1 },
    })
}

/// A character-bag vector of `text`, of exactly [`EMBEDDING_WIDTH`] numbers.
fn bag(text: &str) -> Vec<f64> {
    let mut vector = vec![0.0_f64; EMBEDDING_WIDTH];
    for character in text.chars() {
        vector[character as usize % EMBEDDING_WIDTH] += 1.0;
    }
    vector
}

/// One frame a raw Control WS client read.
enum Frame {
    Text(String),
    Close(u16),
}

/// The `hello` frame a client writes on the wire, declaring `role` as a presence
/// or a node.
pub fn hello_frame(client_id: &str, role: &str) -> String {
    format!(
        "{{\"v\":1,\"type\":\"hello\",\"payload\":{{\"client_id\":\"{client_id}\",\
         \"label\":\"raw {client_id}\",\"{role}\":{{}}}}}}"
    )
}

/// A hand-written WebSocket client, for the frames the SDK never sends: a binary
/// frame, a handshake at another protocol version, and the close codes.
pub struct RawWs {
    stream: TcpStream,
}

impl RawWs {
    /// Upgrades the Control WS, sending `token` on the upgrade when there is one.
    pub async fn connect(host: &TestHost, token: Option<&str>) -> anyhow::Result<Self> {
        let addr = host.addr();
        let mut stream = TcpStream::connect(addr).await?;
        let authorization = token.map_or_else(String::new, |token| {
            format!("Authorization: Bearer {token}\r\n")
        });
        let request = format!(
            "GET {CONTROL_WS_PATH} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n{authorization}\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        let mut head = Vec::new();
        loop {
            let mut byte = [0_u8; 1];
            stream.read_exact(&mut byte).await?;
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8(head)?;
        ensure!(head.starts_with("HTTP/1.1 101"), "no upgrade: {head}");
        Ok(Self { stream })
    }

    /// Says `hello` as `client_id`'s presence or node and reads `welcome`.
    pub async fn hello(&mut self, client_id: &str, role: &str) -> anyhow::Result<()> {
        self.send_text(&hello_frame(client_id, role)).await?;
        self.text_with("welcome").await.map(|_| ())
    }

    /// Sends one JSON text frame.
    pub async fn send_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.write_frame(0x1, text.as_bytes()).await
    }

    /// Sends one binary frame.
    pub async fn send_binary(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.write_frame(0x2, bytes).await
    }

    /// Reads frames until one is a text frame containing `needle`.
    pub async fn text_with(&mut self, needle: &str) -> anyhow::Result<String> {
        match self
            .until(
                |frame| matches!(frame, Frame::Text(text) if text.contains(needle)),
                needle,
            )
            .await?
        {
            Frame::Text(text) => Ok(text),
            Frame::Close(code) => bail!("the host closed with {code} instead of sending {needle}"),
        }
    }

    /// Reads frames until the host closes, answering its code.
    pub async fn close_code(&mut self) -> anyhow::Result<u16> {
        match self
            .until(|frame| matches!(frame, Frame::Close(_)), "a close frame")
            .await?
        {
            Frame::Close(code) => Ok(code),
            Frame::Text(_) => bail!("the host never closed the socket"),
        }
    }

    /// Reads frames until one satisfies `wanted`.
    async fn until(
        &mut self,
        wanted: impl Fn(&Frame) -> bool,
        what: &str,
    ) -> anyhow::Result<Frame> {
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        loop {
            let frame = tokio::time::timeout_at(deadline, self.next_frame())
                .await
                .map_err(|_| anyhow::anyhow!("no frame {what} arrived in {TIMEOUT:?}"))??;
            if wanted(&frame) {
                return Ok(frame);
            }
        }
    }

    /// The next frame the host sent, skipping transport-level pings.
    async fn next_frame(&mut self) -> anyhow::Result<Frame> {
        loop {
            let mut header = [0_u8; 2];
            self.stream.read_exact(&mut header).await?;
            let opcode = header[0] & 0x0f;
            let mut length = usize::from(header[1] & 0x7f);
            if length == 126 {
                let mut extended = [0_u8; 2];
                self.stream.read_exact(&mut extended).await?;
                length = usize::from(u16::from_be_bytes(extended));
            } else if length == 127 {
                let mut extended = [0_u8; 8];
                self.stream.read_exact(&mut extended).await?;
                length = usize::try_from(u64::from_be_bytes(extended)).unwrap_or(usize::MAX);
            }
            let mut payload = vec![0_u8; length];
            self.stream.read_exact(&mut payload).await?;
            match opcode {
                0x1 => return Ok(Frame::Text(String::from_utf8(payload)?)),
                0x8 => {
                    let code = payload
                        .get(..2)
                        .map_or(1005, |bytes| u16::from_be_bytes([bytes[0], bytes[1]]));
                    return Ok(Frame::Close(code));
                }
                _ => {}
            }
        }
    }

    /// Writes one masked client frame.
    async fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> anyhow::Result<()> {
        let mask = [7_u8, 11, 13, 17];
        let mut frame = Vec::with_capacity(payload.len() + 8);
        frame.push(0x80 | opcode);
        if payload.len() < 126 {
            frame.push(0x80 | u8::try_from(payload.len()).unwrap_or(125));
        } else if payload.len() <= usize::from(u16::MAX) {
            frame.push(0x80 | 126);
            frame.extend_from_slice(
                &u16::try_from(payload.len())
                    .unwrap_or(u16::MAX)
                    .to_be_bytes(),
            );
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&u64::try_from(payload.len())?.to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        self.stream.write_all(&frame).await?;
        Ok(())
    }
}

/// A hand-written `/v1/*` client, for the routes, tokens and bodies
/// `ene-client-sdk` leaves to a client author.
pub struct RawHttp {
    client: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl RawHttp {
    /// A client holding this device's own token.
    pub fn local(host: &TestHost) -> Self {
        Self::with_token(host, &host.host.local_token)
    }

    /// A client holding no token.
    pub fn anonymous(host: &TestHost) -> Self {
        Self {
            client: reqwest::Client::new(),
            base: base_of(host),
            token: None,
        }
    }

    /// A client holding `token`.
    pub fn with_token(host: &TestHost, token: &str) -> Self {
        Self {
            client: reqwest::Client::new(),
            base: base_of(host),
            token: Some(token.to_owned()),
        }
    }

    /// One request of any method with no body.
    pub async fn send(&self, method: &str, path: &str) -> anyhow::Result<reqwest::Response> {
        Ok(self.request(method, path).send().await?)
    }

    /// The same, with a JSON body.
    pub async fn send_json(
        &self,
        method: &str,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<reqwest::Response> {
        Ok(self.request(method, path).json(body).send().await?)
    }

    /// The same, with `bytes` as the body under `content_type`.
    pub async fn send_bytes(
        &self,
        method: &str,
        path: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> anyhow::Result<reqwest::Response> {
        Ok(self
            .request(method, path)
            .header("content-type", content_type)
            .body(bytes)
            .send()
            .await?)
    }

    /// A `GET` answered as JSON, failing unless it succeeded.
    pub async fn get_json(&self, path: &str) -> anyhow::Result<Value> {
        let answer = self.send("GET", path).await?;
        ensure!(
            answer.status().is_success(),
            "GET {path} answered {}",
            answer.status()
        );
        Ok(answer.json().await?)
    }

    /// One call with a JSON body, answered as JSON and failing unless it
    /// succeeded.
    pub async fn send_json_ok(
        &self,
        method: &str,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<Value> {
        let answer = self.send_json(method, path, body).await?;
        ensure!(
            answer.status().is_success(),
            "{method} {path} answered {}",
            answer.status()
        );
        Ok(answer.json().await?)
    }

    /// One call with no body, failing unless it succeeded.
    pub async fn send_ok(&self, method: &str, path: &str) -> anyhow::Result<()> {
        let answer = self.send(method, path).await?;
        ensure!(
            answer.status().is_success(),
            "{method} {path} answered {}",
            answer.status()
        );
        Ok(())
    }

    /// A `GET` answered as bytes, failing unless it succeeded.
    pub async fn get_bytes(&self, path: &str) -> anyhow::Result<Vec<u8>> {
        let answer = self.send("GET", path).await?;
        ensure!(
            answer.status().is_success(),
            "GET {path} answered {}",
            answer.status()
        );
        Ok(answer.bytes().await?.to_vec())
    }

    /// One request to this host, carrying this client's token when it has one.
    fn request(&self, method: &str, path: &str) -> reqwest::RequestBuilder {
        let request = self.client.request(
            reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET),
            format!("{}{path}", self.base),
        );
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }
}

/// The base URL of `host`, without its trailing slash.
fn base_of(host: &TestHost) -> String {
    host.host.base_url.as_str().trim_end_matches('/').to_owned()
}

/// One typed refusal a raw answer carried.
pub struct Refusal {
    /// The status it answered with.
    pub status: u16,
    /// The typed payload its body carried.
    pub error: ErrorPayload,
}

impl Refusal {
    /// Fails unless this is `status` with `reason`, naming `what`.
    pub fn expect(&self, status: u16, reason: ErrorReason, what: &str) -> anyhow::Result<()> {
        ensure!(
            self.status == status,
            "{what} answers {status}, not {}: {:?}",
            self.status,
            self.error
        );
        ensure!(
            self.error.reason == reason,
            "{what} says {reason:?}, not {:?}",
            self.error.reason
        );
        Ok(())
    }
}

/// Reads one answer as the typed refusal it must be.
pub async fn refusal(answer: reqwest::Response) -> anyhow::Result<Refusal> {
    let status = answer.status().as_u16();
    let body: ErrorResponse = answer
        .json()
        .await
        .context("the refusal carries the typed error body")?;
    Ok(Refusal {
        status,
        error: body.error,
    })
}

/// One turn as the Control WS showed it.
#[derive(Debug, Default)]
pub struct Turn {
    /// The utterance the turn answers, as the frames name it.
    pub origin_utterance_id: Option<UtteranceId>,
    /// Every streamed display delta, in order.
    pub deltas: String,
    /// Every body expression the turn fired.
    pub expressions: Vec<(ExpressionKind, String)>,
    /// Every confirmed message the turn broadcast.
    pub messages: Vec<ChatMessagePayload>,
    /// Every phase the turn went through.
    pub phases: Vec<TurnPhase>,
    /// Why the turn failed, when it did.
    pub failure: Option<TurnFailure>,
}

impl Turn {
    /// Whether the turn reached a terminal phase.
    pub fn ended(&self) -> bool {
        self.phases.iter().any(|phase| {
            matches!(
                phase,
                TurnPhase::Completed | TurnPhase::Stopped | TurnPhase::Failed
            )
        })
    }

    /// Whether the answer arrived as a confirmed message of the companion.
    pub fn answered(&self) -> bool {
        self.messages
            .iter()
            .any(|message| message.text == self.deltas)
    }
}

/// Reads the Control WS until a turn reaches a terminal phase.
pub async fn await_turn(session: &mut ControlSession) -> anyhow::Result<Turn> {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let mut turn = Turn::default();
    while !turn.ended() {
        let Some((_, message)) = frame_within(session, deadline).await? else {
            bail!("the socket closed before the turn ended: {turn:?}");
        };
        if let ServerControlMessage::Error(error) = &message {
            bail!("the host refused: {error:?}");
        }
        match message {
            ServerControlMessage::TurnDelta(delta) => {
                turn.origin_utterance_id = turn
                    .origin_utterance_id
                    .clone()
                    .or(delta.origin_utterance_id);
                turn.deltas.push_str(&delta.text);
            }
            ServerControlMessage::TurnExpression(expression) => {
                for fired in expression.expressions {
                    turn.expressions.push((fired.kind, fired.name));
                }
            }
            ServerControlMessage::ChatMessage(message) => turn.messages.push(message),
            ServerControlMessage::TurnState(state) => {
                turn.origin_utterance_id = turn
                    .origin_utterance_id
                    .clone()
                    .or(state.origin_utterance_id);
                turn.failure.clone_from(&state.failure);
                turn.phases.push(state.phase);
            }
            _ => {}
        }
    }
    Ok(turn)
}

/// The next frame with its envelope, or `None` when the socket closed.
pub async fn next_frame(
    session: &mut ControlSession,
) -> anyhow::Result<Option<(RawEnvelope, ServerControlMessage)>> {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    frame_within(session, deadline).await
}

/// Reads until one frame satisfies `wanted`, answering it. An `error` frame is a
/// failure, so a refusal never looks like a timeout.
pub async fn wait_for(
    session: &mut ControlSession,
    wanted: impl Fn(&ServerControlMessage) -> bool,
) -> anyhow::Result<ServerControlMessage> {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let Some((_, message)) = frame_within(session, deadline).await? else {
            bail!("the socket closed before the awaited frame arrived");
        };
        if let ServerControlMessage::Error(error) = &message {
            bail!("the host refused: {error:?}");
        }
        if wanted(&message) {
            return Ok(message);
        }
    }
}

async fn frame_within(
    session: &mut ControlSession,
    deadline: tokio::time::Instant,
) -> anyhow::Result<Option<(RawEnvelope, ServerControlMessage)>> {
    match tokio::time::timeout_at(deadline, session.recv()).await {
        Ok(result) => Ok(result?),
        Err(_) => bail!("no frame arrived in {TIMEOUT:?}"),
    }
}

/// The `state.snapshot` a fresh connection starts from.
pub async fn snapshot(session: &mut ControlSession) -> anyhow::Result<StateSnapshotPayload> {
    match wait_for(session, |message| {
        matches!(message, ServerControlMessage::StateSnapshot(_))
    })
    .await?
    {
        ServerControlMessage::StateSnapshot(snapshot) => Ok(*snapshot),
        other => bail!("the frame was not a `state.snapshot`: {other:?}"),
    }
}

/// The `state.settings` the host sends after the snapshot.
pub async fn settings_frame(session: &mut ControlSession) -> anyhow::Result<StateSettingsPayload> {
    match wait_for(session, |message| {
        matches!(message, ServerControlMessage::StateSettings(_))
    })
    .await?
    {
        ServerControlMessage::StateSettings(settings) => Ok(*settings),
        other => bail!("the frame was not a `state.settings`: {other:?}"),
    }
}

/// The revision one plugin is saved at: a bundled plugin is written down the
/// first time the host registers it, so its revision is not necessarily `0`.
pub async fn plugin_revision(host: &TestHost, plugin_id: &str) -> anyhow::Result<u64> {
    let listed = RawHttp::local(host).get_json("/v1/plugins").await?;
    listed["plugins"]
        .as_array()
        .and_then(|plugins| {
            plugins
                .iter()
                .find(|plugin| plugin["plugin_id"] == plugin_id)
        })
        .and_then(|plugin| plugin["revision"].as_u64())
        .with_context(|| format!("{plugin_id} is listed with a revision: {listed}"))
}

/// Saves `settings` for one plugin, on or off, at the revision it already has.
pub async fn set_plugin(
    host: &TestHost,
    plugin_id: &str,
    enabled: bool,
    settings: std::collections::BTreeMap<String, Value>,
) -> anyhow::Result<()> {
    let revision = plugin_revision(host, plugin_id).await?;
    host.http
        .put_plugin(
            &PluginId::from(plugin_id),
            &ene_protocol::http::PutPluginRequest {
                enabled,
                settings,
                revision,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("{plugin_id} was not configured: {error}"))
}

/// Turns one plugin off at the revision it already has.
pub async fn disable_plugin(host: &TestHost, plugin_id: &str) -> anyhow::Result<()> {
    set_plugin(host, plugin_id, false, Default::default()).await
}

/// The companion a test's dialogue is addressed to.
pub fn companion() -> CompanionId {
    CompanionId::from(COMPANION)
}

/// Every companion id the kernel holds.
pub async fn companion_ids(host: &TestHost) -> Vec<String> {
    host.host
        .kernel
        .list_companions()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|companion| companion.id.as_str().to_owned())
        .collect()
}

/// One plugin a test registers beside the bundled ones.
pub fn test_plugin(
    id: &str,
    hooks: Vec<ene_plugin_abi::descriptor::HookSubscription>,
) -> PluginDescriptor {
    let mut descriptor = PluginDescriptor::new(
        PluginId::from(id),
        LocalizedText::Plain(id.to_owned()),
        "0.1.0",
        LocalizedText::Plain(format!("a test plugin: {id}")),
    );
    descriptor.hooks = hooks;
    descriptor
}
