//! Wasm プラグインのマニフェスト、操作契約、Extism ゲスト SDK。
//! [参照プラグイン](../../../examples/plugins/reference/) にビルドと登録の手順があります。

#![warn(missing_docs)]

mod api;
mod failure;
mod manifest;
pub mod provider;

pub use api::*;
pub use failure::Failure;
pub use manifest::{
    CONTRACT_VERSION, EntryPoint, Extension, Manifest, ProviderConfiguration, Service, Target,
};
pub use provider::{FieldSource, LlmProviderCapabilities, Model, ModelMetadata, SettingField};
#[cfg(target_family = "wasm")]
mod sdk;
#[cfg(target_family = "wasm")]
pub use sdk::*;
