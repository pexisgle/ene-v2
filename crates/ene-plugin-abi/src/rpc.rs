//! The unified `remoc` transport for [`HostPlugin`](crate::host::HostPlugin).
//!
//! The contract itself is the pair of remote traits in [`crate::host`], so this
//! module only carries the wire facts they need: the codec, the channels that
//! stream and push, the connection configuration, the error types that keep a
//! plugin's own failure kinds across the boundary, and the handshake that tells
//! the host what the other side serves.
//!
//! Both a built-in plugin over an in-memory `tokio::io::duplex` and an external
//! Rust plugin executable over a dedicated Named Pipe (Windows) or Unix Domain
//! Socket use this exact contract, and so does [`PluginHandle::local`], which
//! needs no transport at all:
//!
//! 1. A fixed 8-byte header (`"ENEP"` + little-endian `u32` [`ABI_VERSION`]) is
//!    exchanged *before* `remoc` starts, so an incompatible plugin binary is
//!    rejected with a readable error instead of a codec failure.
//! 2. The plugin sends a [`PluginHandshake`] over the connection, and closes
//!    port 0 right after: [`PluginDescriptor`] plus the [`PluginFactory`] the
//!    host starts a session through.
//! 3. On [`PluginFactory::start`], the host hands the plugin a
//!    [`HostContext`](crate::host::HostContext) over the same multiplexed
//!    connection, so the KV store, the index, model calls and the pushed erase
//!    generation come back as ordinary calls and channels, and the plugin
//!    answers with the [`PluginSession`] it started.
//!
//! [`PluginFactory`]: crate::host::PluginFactory
//! [`PluginFactory::start`]: crate::host::PluginFactory::start
//! [`PluginSession`]: crate::host::PluginSession

pub(crate) mod transport;

use crate::actions::ActionError;
use crate::descriptor::PluginDescriptor;
use crate::host::{HostPlugin, LocalFactory, PluginFactoryClient, PluginFactoryServerShared};
use crate::model::{ProviderError, ProviderErrorKind};
use bytes::{Bytes, BytesMut};
use remoc::codec;
use remoc::rtc::{CallError, ServerShared};
use remoc::{Cfg, Connect};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub use crate::host::PluginHandle;
pub use transport::{
    connect_duplex, connect_duplex_with_abi, serve_from_env, serve_from_env_with_abi,
    spawn_plugin_process,
};

/// The wire revision of this contract, checked at the start of every handshake.
pub const ABI_VERSION: u32 = 1;

/// The environment variable carrying the dedicated IPC endpoint to a plugin
/// executable the host spawned.
pub const IPC_ENV_VAR: &str = "ENE_PLUGIN_IPC";

/// The codec every plugin channel uses.
///
/// CBOR rather than JSON: a byte string, an `f32` embedding vector and a nested
/// `serde_json::Value` all keep their own shape, so a large PCM buffer or an
/// image crosses at its own size instead of expanding into a JSON number array,
/// and `rig-core`'s native messages round-trip without a second DTO layer.
pub type WireCodec = codec::Ciborium;

/// The sender a streaming language call pushes text deltas into.
pub type DeltaSender = remoc::rch::mpsc::Sender<String, WireCodec>;

/// The receiver a streaming language call pushes text deltas into.
pub type DeltaReceiver = remoc::rch::mpsc::Receiver<String, WireCodec>;

/// The ceiling on one audio transfer in either direction when a caller names
/// none: 64 MiB of 16-bit mono PCM, about 35 minutes at 16 kHz, well past the
/// longest utterance or answer the host ever sends.
pub const MAX_AUDIO_BYTES: usize = 64 * 1024 * 1024;

/// The sending half of one binary transfer: `remoc`'s own byte channel, which
/// carries a buffer in chunks and applies the channel's flow control, instead of
/// encoding it into a single item.
pub type BinarySender = remoc::rch::bin::Sender;

/// The receiving half of one binary transfer, read with [`recv_bytes`].
pub type BinaryReceiver = remoc::rch::bin::Receiver;

/// Starts sending `data` and answers the receiving half to hand to the other
/// side.
///
/// The transfer runs on its own task, so a caller hands the receiver over before
/// the bytes are gone, and a receiver that is dropped instead of read only ends
/// the sender's task. This is how a large PCM buffer crosses an IPC channel: as
/// chunks of a stream, not as one item against `remoc`'s 16 MiB item ceiling.
#[must_use]
pub fn send_bytes(data: Bytes) -> BinaryReceiver {
    let (mut tx, rx) = remoc::rch::bin::channel();
    drop(tokio::spawn(async move {
        match tx.get().await {
            Ok(channel) => {
                if let Err(error) = channel.send(data).await {
                    tracing::debug!(%error, "a plugin binary transfer ended early");
                }
            }
            Err(error) => tracing::debug!(%error, "a plugin binary channel was not opened"),
        }
    }));
    rx
}

/// Reads one binary transfer to its end, refusing one larger than `max_bytes`.
///
/// The ceiling is enforced chunk by chunk as the data arrives, so a peer that
/// announces more than it may send is stopped before the host holds it, and the
/// rest of that transfer is discarded instead of read.
pub async fn recv_bytes(mut receiver: BinaryReceiver, max_bytes: usize) -> Result<Bytes, RpcError> {
    let channel = receiver.get().await.map_err(|error| {
        RpcError::Remote(format!("the binary channel could not be opened: {error}"))
    })?;
    loop {
        match channel.recv_any().await.map_err(transfer_failed)? {
            // A message that fits one item arrives whole, under the same
            // ceiling.
            Some(remoc::chmux::Received::Data(data)) => {
                let data: Bytes = data.into();
                if data.len() > max_bytes {
                    return Err(too_large(max_bytes));
                }
                return Ok(data);
            }
            // Port requests for channels of their own are not ours to read here.
            Some(remoc::chmux::Received::Requests(_requests)) => {}
            // A message past the item size arrives as chunks, which is what a
            // large PCM buffer is.
            Some(remoc::chmux::Received::Chunks) => {
                return chunks(channel, max_bytes).await;
            }
            None => {
                return Err(RpcError::Remote(
                    "the binary channel closed before the data arrived".to_owned(),
                ));
            }
        }
    }
}

/// Reads the chunks of one message into one buffer, up to `max_bytes`.
async fn chunks(channel: &mut remoc::chmux::Receiver, max_bytes: usize) -> Result<Bytes, RpcError> {
    let mut data = BytesMut::new();
    loop {
        match channel.recv_chunk().await {
            Ok(Some(chunk)) => {
                if data.len().saturating_add(chunk.len()) > max_bytes {
                    channel.discard_chunks();
                    return Err(too_large(max_bytes));
                }
                data.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(data.freeze()),
            Err(error) => return Err(transfer_failed(error)),
        }
    }
}

/// One refused binary read, past what the caller is willing to hold.
fn too_large(max_bytes: usize) -> RpcError {
    RpcError::Remote(format!(
        "the binary transfer is larger than the {max_bytes} byte ceiling"
    ))
}

/// One failed binary read, as the wire error the other side sees.
fn transfer_failed(error: impl std::fmt::Display) -> RpcError {
    RpcError::Remote(format!("the binary transfer failed: {error}"))
}

/// A channel for the text deltas of one streaming language call.
#[must_use]
pub fn delta_channel() -> (DeltaSender, DeltaReceiver) {
    remoc::rch::mpsc::channel()
}

/// The sender of the erase generation the host pushes at the plugin.
pub type GenerationSender = remoc::rch::watch::Sender<u64, WireCodec>;

/// The receiver of the erase generation the host pushes at the plugin.
pub type GenerationReceiver = remoc::rch::watch::Receiver<u64, WireCodec>;

/// A watch channel carrying the erase generation, starting at `initial`.
///
/// A watch channel rather than a call: the host moves the generation on when it
/// erases history, and a plugin that is halfway through background work reads
/// the newest value without a round trip and without the host tracking it.
#[must_use]
pub fn generation_channel(initial: u64) -> (GenerationSender, GenerationReceiver) {
    remoc::rch::watch::channel(initial)
}

/// The connection configuration every plugin link uses.
///
/// A plugin link is a local IPC channel, not a network peer, so the handshake
/// gets a bounded wait instead of the 150 second default, and the port budget
/// fits the channels a plugin opens (one per streaming call and per push) while
/// still bounding what the other side can make this one hold.
#[must_use]
pub fn plugin_cfg() -> Cfg {
    Cfg {
        connection_timeout: Some(Duration::from_secs(30)),
        max_ports: 512,
        ..Cfg::default()
    }
}

/// The error a hook, tool, lifecycle call or [host
/// callback](crate::host::HostService) answers with.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RpcError {
    /// The plugin's own failure, as it described it.
    Remote(String),
    /// The call or the connection behind it failed.
    Call(CallError),
}

impl From<CallError> for RpcError {
    fn from(error: CallError) -> Self {
        Self::Call(error)
    }
}

impl From<anyhow::Error> for RpcError {
    /// An internal error keeps its chain in the log and its message on the wire:
    /// a plugin's diagnostics never carry a key or private context.
    fn from(error: anyhow::Error) -> Self {
        Self::Remote(error.to_string())
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Remote(message) => f.write_str(message),
            Self::Call(error) => write!(f, "plugin rpc call failed: {error}"),
        }
    }
}

impl std::error::Error for RpcError {}

/// The error an action answers with, keeping the kind the HTTP layer answers
/// with (400, 404, 409).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ActionRpcError {
    /// A failure with a standard meaning the person sees.
    Action(ActionError),
    /// Any other plugin failure.
    Remote(String),
    /// The call or the connection behind it failed.
    Call(CallError),
}

impl ActionRpcError {
    /// Encodes a plugin failure, keeping an [`ActionError`] in its chain.
    pub fn from_anyhow(error: &anyhow::Error) -> Self {
        if let Some(action_error) = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ActionError>())
        {
            Self::Action(action_error.clone())
        } else {
            Self::Remote(error.to_string())
        }
    }

    /// Back into the `anyhow::Error` the action handler returns, with the
    /// [`ActionError`] still downcastable.
    pub fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Action(action_error) => anyhow::Error::new(action_error),
            Self::Remote(message) => anyhow::anyhow!(message),
            Self::Call(error) => anyhow::anyhow!("plugin action rpc failed: {error}"),
        }
    }
}

impl From<anyhow::Error> for ActionRpcError {
    /// An action that failed with an [`ActionError`] in its chain keeps the kind
    /// the HTTP layer answers with, so a handler writes `?` and the 404 survives.
    fn from(error: anyhow::Error) -> Self {
        Self::from_anyhow(&error)
    }
}

impl From<ActionError> for ActionRpcError {
    fn from(error: ActionError) -> Self {
        Self::Action(error)
    }
}

impl From<CallError> for ActionRpcError {
    fn from(error: CallError) -> Self {
        Self::Call(error)
    }
}

impl std::fmt::Display for ActionRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Action(error) => error.fmt(f),
            Self::Remote(message) => f.write_str(message),
            Self::Call(error) => write!(f, "plugin action rpc failed: {error}"),
        }
    }
}

impl std::error::Error for ActionRpcError {}

/// The error a provider method answers with, keeping
/// [`ProviderErrorKind`](crate::model::ProviderErrorKind) so the host can ask
/// for a new key, start a compaction or move to a fallback.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ProviderRpcError {
    /// The provider's own classified failure.
    Provider(ProviderError),
    /// The call or the connection behind it failed.
    Call(CallError),
}

impl ProviderRpcError {
    /// Back into the [`ProviderError`] the model router decides on. A broken
    /// link is `Unreachable`, because the connection failed before the provider
    /// could answer.
    pub fn into_provider_error(self) -> ProviderError {
        match self {
            Self::Provider(error) => error,
            Self::Call(error) => ProviderError::new(
                ProviderErrorKind::Unreachable,
                format!("provider plugin rpc failed: {error}"),
            ),
        }
    }
}

impl From<ProviderError> for ProviderRpcError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(error)
    }
}

impl From<RpcError> for ProviderRpcError {
    /// A failure of the host callback a provider reads its input through — the
    /// audio channel of an `stt` call — is `Unreachable`: the call could not be
    /// served, and the host retries or falls back rather than blaming the key or
    /// the context window.
    fn from(error: RpcError) -> Self {
        Self::Provider(ProviderError::new(
            ProviderErrorKind::Unreachable,
            error.to_string(),
        ))
    }
}

impl From<CallError> for ProviderRpcError {
    fn from(error: CallError) -> Self {
        Self::Call(error)
    }
}

impl std::fmt::Display for ProviderRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Provider(error) => error.fmt(f),
            Self::Call(error) => write!(f, "provider plugin rpc failed: {error}"),
        }
    }
}

impl std::error::Error for ProviderRpcError {}

/// What a plugin declares and what the host starts sessions through, sent right
/// after the ABI header check so the host can register the plugin before calling
/// anything.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PluginHandshake {
    pub(crate) descriptor: PluginDescriptor,
    pub(crate) factory: PluginFactoryClient<WireCodec>,
}

/// Serves `plugin` over `stream`, speaking [`ABI_VERSION`].
pub async fn serve_plugin_io<P, S>(plugin: Arc<P>, stream: S) -> anyhow::Result<()>
where
    P: HostPlugin,
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    serve_plugin_io_with_abi(plugin, stream, ABI_VERSION).await
}

/// Serves `plugin` over `stream`, declaring `abi_version` instead of
/// [`ABI_VERSION`].
///
/// The variant exists so a test can prove that a mismatched peer is turned away
/// by the header rather than by a codec error, and so a future ABI can be served
/// while the old one still answers.
pub async fn serve_plugin_io_with_abi<P, S>(
    plugin: Arc<P>,
    stream: S,
    abi_version: u32,
) -> anyhow::Result<()>
where
    P: HostPlugin,
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    exchange_abi_headers(&mut reader, &mut writer, abi_version).await?;

    let descriptor = plugin.descriptor();
    let (factory_server, factory) = PluginFactoryServerShared::<LocalFactory<P>, WireCodec>::new(
        Arc::new(LocalFactory::new(plugin)),
    );
    let handshake = PluginHandshake {
        descriptor,
        factory,
    };

    let (mut conn, mut tx, _rx) =
        Connect::io::<_, _, PluginHandshake, (), WireCodec>(plugin_cfg(), reader, writer)
            .await
            .map_err(|error| anyhow::anyhow!("plugin remoc connect failed: {error}"))?;

    tokio::select! {
        biased;
        result = &mut conn => {
            return Err(anyhow::anyhow!(
                "the connection ended before the plugin handshake: {result:?}"
            ));
        }
        result = tx.send(handshake) => {
            result.map_err(|error| anyhow::anyhow!("plugin handshake send failed: {error}"))?;
        }
    }

    // Port 0 carried the handshake and nothing else, so it is closed here: what
    // is left is the factory and the channels of the sessions it starts.
    drop((tx, _rx));

    // The connection must keep draining for the clients the host received to
    // work, and it is left to close on its own once they are all dropped.
    let conn_task = tokio::spawn(async move {
        if let Err(error) = conn.await {
            tracing::debug!(%error, "the plugin connection ended");
        }
    });

    // The factory answers until the host drops its client, which is what a host
    // that turns the plugin off does; every session it started ends the same
    // way, so no call in flight is cut here.
    if let Err(error) = factory_server.serve().await {
        tracing::debug!(%error, "the plugin factory rpc server stopped");
    }

    // The last frames still have to reach the transport: wait for the
    // connection to end, but never for good.
    if tokio::time::timeout(CONNECTION_DRAIN_TIMEOUT, conn_task)
        .await
        .is_err()
    {
        tracing::debug!("the plugin connection did not end within the drain timeout");
    }
    Ok(())
}

/// How long a plugin link waits for its last frames to reach the transport
/// before the caller stops waiting.
const CONNECTION_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Fixed 4-byte protocol magic written ahead of the ABI version.
const HANDSHAKE_MAGIC: [u8; 4] = *b"ENEP";

/// Writes the fixed 8-byte ABI header (`"ENEP"` + `abi_version` LE).
async fn write_abi_header<W: AsyncWrite + Unpin>(
    writer: &mut W,
    abi_version: u32,
) -> anyhow::Result<()> {
    let mut frame = [0u8; 8];
    frame[..4].copy_from_slice(&HANDSHAKE_MAGIC);
    frame[4..8].copy_from_slice(&abi_version.to_le_bytes());
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads and validates the fixed 8-byte ABI header from the peer.
async fn read_abi_header<R: AsyncRead + Unpin>(reader: &mut R) -> anyhow::Result<u32> {
    let mut frame = [0u8; 8];
    reader.read_exact(&mut frame).await?;
    if frame[..4] != HANDSHAKE_MAGIC {
        anyhow::bail!("unexpected plugin handshake header");
    }
    Ok(u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]))
}

/// Exchanges ABI headers on both halves concurrently so neither side deadlocks
/// on a small stream buffer, then rejects a version mismatch before `remoc`
/// deserializes anything.
pub(crate) async fn exchange_abi_headers<R, W>(
    reader: &mut R,
    writer: &mut W,
    local_version: u32,
) -> anyhow::Result<u32>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (write_res, read_res) = tokio::join!(
        write_abi_header(writer, local_version),
        read_abi_header(reader),
    );
    write_res?;
    let peer_version = read_res?;
    if peer_version != local_version {
        anyhow::bail!(
            "plugin ABI version mismatch: expected {local_version}, peer declared {peer_version}"
        );
    }
    Ok(peer_version)
}
