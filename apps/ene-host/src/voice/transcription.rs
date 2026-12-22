//! Transcription: capture resampled to 16 kHz, then one engine call.
//!
//! What the engine does with the recording is its protocol's business; what
//! every recording is held to - the rate one is heard at - is here.

use super::TRANSCRIPTION_RATE;
use crate::model::Model;
use anyhow::{Context, Result};
use ene_rpc::pcm::resample_pcm16_mono;
use tokio_util::sync::CancellationToken;

pub(crate) async fn transcribe(
    model: &Model,
    rate: u32,
    pcm: Vec<u8>,
    cancel: &CancellationToken,
) -> Result<String> {
    let pcm = if rate == TRANSCRIPTION_RATE {
        pcm
    } else {
        tokio::task::spawn_blocking(move || resample_pcm16_mono(&pcm, rate, TRANSCRIPTION_RATE))
            .await
            .context("audio resampling task failed")??
    };
    model.protocol.transcribe(model, &pcm, cancel).await
}
