use serde_json::Value;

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
