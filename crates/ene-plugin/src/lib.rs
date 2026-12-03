//! Wasm プラグインのマニフェスト、操作契約、Core ABI ゲスト SDK。
//! [参照プラグイン](../../../plugins/examples/reference/) にビルドと登録の手順があります。

#![warn(missing_docs)]

mod api;
mod failure;
mod manifest;
pub mod provider;
pub mod wav;

pub use api::*;
pub use failure::Failure;
pub use manifest::{
    CONTRACT_VERSION, EntryPoint, Extension, Manifest, ModelPreset, ProviderConfiguration,
    ProviderOperation, ProviderRoute, Service, Target,
};
pub use provider::{LlmCapabilities, Model};
#[cfg(target_family = "wasm")]
mod sdk;
#[cfg(target_family = "wasm")]
pub use sdk::*;
