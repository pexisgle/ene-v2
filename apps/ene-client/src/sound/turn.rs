//! Whether a pause ends a turn, as Smart Turn v3.2 hears it. The ears go by the
//! length of a pause until its model is there.

mod mel;

pub(super) use mel::WINDOW;

use super::{Ears, Score, ears::Input};
use anyhow::{Context as _, Result};
use ene_sidecar::download::Pinned;
use mel::{BINS, FRAMES, LogMel};
use ort::{session::Session, value::Tensor};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

const MODEL: Pinned = Pinned {
    url: Cow::Borrowed(
        "https://huggingface.co/pipecat-ai/smart-turn-v3/resolve/f766f81d3cfdf7737ac64aad813d91bbfd56bf93/smart-turn-v3.2-cpu.onnx",
    ),
    size: 8_679_182,
    sha256: Cow::Borrowed("2bb026316b14a660486a75b1733cd3fbab8c2fd0314dc9af7be49f8cca967e4f"),
};
/// How many threads judge one pause.
const THREADS: usize = 2;

/// Downloads the model into `dir` unless it is there, and gives it to the ears.
pub(crate) async fn prepare(dir: PathBuf, ears: Ears) {
    let judge = load(&dir).await.inspect_err(|error| {
        tracing::warn!(%error, "the end of a turn is told by silence alone");
    });
    ears.tell(Input::Judge(judge.ok()));
}

async fn load(dir: &Path) -> Result<Score> {
    let model = MODEL.fetch(dir, |_| {}).await?;
    let mut model = tokio::task::spawn_blocking(move || SmartTurn::open(&model)).await??;
    Ok(Box::new(move |utterance| {
        model.score(utterance).unwrap_or_else(|error| {
            tracing::warn!(%error, "a pause could not be judged");
            0.0
        })
    }))
}

struct SmartTurn {
    session: Session,
    mel: LogMel,
}

impl SmartTurn {
    fn open(model: &Path) -> Result<Self> {
        let environment = ort::init()
            .build()
            .context("the ONNX runtime could not start")?;
        let session = Session::builder(&environment)?
            .with_intra_threads(THREADS)
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .commit_from_file(model)?;
        Ok(Self {
            session,
            mel: LogMel::new(),
        })
    }

    /// How likely the speaker is done, from the last eight seconds of a turn.
    fn score(&mut self, turn: &[f32]) -> Result<f32> {
        let features = Tensor::from_array((vec![1_usize, BINS, FRAMES], self.mel.extract(turn)?))?;
        let outputs = self
            .session
            .run(ort::inputs! { "input_features" => features })?;
        let output = outputs
            .values()
            .next()
            .context("the model gave no output")?;
        let (_, scores) = output.try_extract_tensor::<f32>()?;
        scores.first().copied().context("the model gave no score")
    }
}
