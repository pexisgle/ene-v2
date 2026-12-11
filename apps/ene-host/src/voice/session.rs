//! Streaming speech sessions: one open request per utterance.
//!
//! An engine that takes text as it arrives speaks a whole utterance through one
//! session: the clauses reach it as they are written, and its audio returns
//! continuously instead of one answer per sentence. The session is opened on the
//! utterance's engine, and an engine without one leaves the utterance to the
//! sentence pipeline.
use super::Tuning;
use crate::model::{Adapter, Model};
use anyhow::Result;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// One utterance's open engine session: clauses in, PCM out.
pub(super) struct TtsSession {
    /// The utterance's clauses, in order. Dropping it ends the utterance.
    pub(super) input: mpsc::Sender<String>,
    /// The engine's audio as it arrives, as 16-bit mono PCM and its rate.
    pub(super) audio: mpsc::Receiver<Result<(Vec<u8>, u32)>>,
}

/// Opens the streaming session one utterance speaks through.
///
/// `None` means the engine has no session, or could not open one: the caller
/// then speaks the utterance sentence by sentence, which every engine supports.
pub(super) async fn open(
    model: &Model,
    voice: &str,
    tuning: &Tuning,
    cancel: &CancellationToken,
) -> Option<TtsSession> {
    // A native engine that streams could open its own session here.
    let opened = match &model.adapter {
        Adapter::Plugin(plugin) if plugin.streams_speech() => {
            plugin
                .open_speech(&model.selection.model, voice, tuning, cancel)
                .await
        }
        _ => return None,
    };
    match opened {
        Ok(stream) => Some(TtsSession {
            input: stream.input,
            audio: stream.audio,
        }),
        Err(error) => {
            // The engine's answer may quote the request, which carries the
            // character's words, so only the failure itself reaches the log.
            tracing::debug!(%error, "the speech engine opened no session");
            None
        }
    }
}
