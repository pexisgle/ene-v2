//! Speech entrypoints for Sakura AI Engine. The host supplies the /tts/v1 endpoint.
#![cfg(target_family = "wasm")]

use ene_plugin::{Extension, Failure, Operation};
use serde_json::Value;

ene_plugin::export! {
    pub fn ene_initialize() -> Result<Value, Failure> { Ok(Value::Null) }
}
ene_plugin::export! {
    pub fn ene_invoke(operation: Operation) -> Result<Value, Failure> {
        match operation {
            Operation::ListModels {
                extension: Extension::Tts,
                endpoint,
                ..
            } => voicevox_api::voices(&endpoint),
            Operation::Synthesize { request } => voicevox_api::synthesize(&request),
            _ => Err(Failure::new("unsupported_operation")),
        }
    }
}
