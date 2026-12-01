use serde_json::Value;
use std::{io, sync::Arc};

mod files;
mod helpers;
mod search;
mod shell;

pub(crate) use files::{PREFIX, Workspace};

const FILE_LIMIT: usize = 4 * 1024 * 1024;
const IMAGE_LIMIT: usize = 512 * 1024;
const OUTPUT_LIMIT: usize = 24 * 1024;
const SCAN_LIMIT: usize = 20_000;
const GREP_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESULTS: usize = 500;
pub(crate) struct Output {
    pub(crate) metadata: Value,
    pub(crate) frame: Option<ene_rpc::ScreenFrame>,
}

impl From<Value> for Output {
    fn from(metadata: Value) -> Self {
        Self {
            metadata,
            frame: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkToolError {
    #[error("the workspace has changed")]
    WorkspaceChanged,
    #[error("unknown workspace tool")]
    UnknownTool,
    #[error("path must stay relative to the workspace")]
    InvalidPath,
    #[error("invalid workspace tool arguments: {0}")]
    Arguments(#[from] serde_json::Error),
    #[error("image exceeds the 512 KiB limit")]
    ImageTooLarge,
    #[error("line exceeds the output limit. Use grep or a shell command to inspect part of it.")]
    LineTooLong,
    #[error("file is binary")]
    BinaryFile,
    #[error("file is not UTF-8")]
    NotUtf8,
    #[error("edits must be a nonempty array")]
    EmptyEdits,
    #[error("oldText must not be empty")]
    EmptyOldText,
    #[error("oldText did not match the file")]
    OldTextNotFound,
    #[error("oldText matched more than once")]
    OldTextNotUnique,
    #[error("file exceeds the 4 MiB limit")]
    FileTooLarge,
    #[error("file contents changed since the last read")]
    StaleFile,
    #[error("a command is required")]
    EmptyCommand,
    #[error("the shell for this platform is unavailable")]
    ShellUnavailable,
    #[error("the shell pipes are unavailable")]
    ShellPipesUnavailable,
    #[error("the command exceeded the 60 second limit")]
    CommandTimedOut,
    #[error(transparent)]
    Image(#[from] image::ImageError),
    #[error(transparent)]
    EncodeFrame(#[from] anyhow::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Regex(#[from] regex::Error),
    #[error(transparent)]
    Glob(#[from] globset::Error),
    #[error(transparent)]
    Join(#[from] tokio::task::JoinError),
}

impl Workspace {
    /// Runs one workspace capability.
    ///
    /// Shell commands stay on the async path so their containment and deadline
    /// work, and the file tools keep their blocking pool.
    pub(crate) async fn run(
        self: Arc<Self>,
        capability: &str,
        input: Value,
    ) -> Result<Output, WorkToolError> {
        if shell::owns(capability) {
            return shell::run_shell(&self, input).await.map(Into::into);
        }
        self.execute(capability, input).await
    }
}
