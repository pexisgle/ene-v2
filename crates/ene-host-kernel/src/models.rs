//! Provider connections, model assignments, the pure slot resolver, and the
//! four-modality router that calls the provider plugin a connection names.
//! Connections and model assignments live in [`SettingsStore`] (`config.json`),
//! while every rule about a slot lives here.
//!
//! The parts live in the submodules beside this file: [`resolve`] is the pure
//! slot resolver and the stored types, [`router`] is the four-modality router
//! that calls the provider plugin a connection names, and [`storage`] reads and
//! writes the connections, assignments and usage rows.
//!
//! [`SettingsStore`]: ene_store::SettingsStore

mod resolve;
mod router;
mod storage;

pub use resolve::{
    BlobKeeper, LOCAL_ADAPTER, ModelCatalog, ResolvedModel, SLOT_DECISION, SLOT_LANGUAGE,
    SLOT_SUMMARY, SlotRequest, StoredConnection, StoredModelAssignment, is_local_connection,
    is_slot_configured, modality_default_slot, resolve_model_candidates, resolve_model_slot,
};
pub use router::{EmbeddingCall, LanguageCall, ModelRouter};
pub use storage::{
    delete_connection, host_companion, list_connections, list_connections_versioned,
    list_model_assignments, list_model_assignments_versioned, put_connection,
    put_model_assignments, query_usage,
};
