use serde_json::Value;

mod files;
mod shell;

pub(crate) use files::{PREFIX, Workspace};

#[derive(Debug)]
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
