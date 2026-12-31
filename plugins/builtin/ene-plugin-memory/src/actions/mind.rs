//! The `memory.v1` `Mind` actions: reading a companion's `Mind` as it is right
//! now, and writing it with the caller's revision check.

use std::sync::Arc;

use ene_domain::id::CompanionId;
use ene_plugin_abi::actions::{ActionError, MindState, MindUpdateRequest};
use ene_plugin_abi::host::HostContext;
use serde::Deserialize;

use crate::storage::{self, MindRecord};

use super::internal;

/// The request of `mind.get`, which names the companion it asks about.
#[derive(Clone, Debug, Deserialize)]
pub(super) struct MindGetRequest {
    companion_id: CompanionId,
}

/// Reads a companion's `Mind` as it reads right now: only what is stored, with an
/// emotion that has faded left out and never one made up.
pub(super) async fn mind_get(
    context: &Arc<dyn HostContext>,
    request: MindGetRequest,
) -> std::result::Result<MindState, ActionError> {
    storage::mind_view(context, &request.companion_id)
        .await
        .map_err(internal)
}

/// Writes a companion's `Mind`, refused when the caller read a stale revision.
///
/// A facet the request leaves out stays as it is, and an empty one clears it. The
/// emotion keeps its own stamp: saving the page without touching the emotion
/// neither revives one that has faded nor restarts its clock.
pub(super) async fn mind_update(
    context: &Arc<dyn HostContext>,
    request: MindUpdateRequest,
) -> std::result::Result<MindState, ActionError> {
    let companion = request.companion_id.clone();
    let now = storage::now_iso8601();
    let mut stale = None;
    let written =
        storage::change::<MindRecord>(context, &storage::mind_key(&companion), |current| {
            let base = current.map_or_else(
                || storage::empty_mind(&companion),
                |record| record.state.clone(),
            );
            if base.revision != request.base_revision {
                stale = Some(base.revision);
                return None;
            }
            let emotion = pick_text(request.emotion.clone(), base.emotion.clone());
            let state = MindState {
                companion_id: companion.clone(),
                emotion: emotion.clone(),
                relationship: pick_text(request.relationship.clone(), base.relationship.clone()),
                tendency: pick_text(request.tendency.clone(), base.tendency.clone()),
                interest: pick_text(request.interest.clone(), base.interest.clone()),
                revision: base.revision.saturating_add(1),
                updated_at: now.clone(),
            };
            let mut record = MindRecord::new(state);
            if emotion == base.emotion {
                record.emotion_at =
                    current.map_or_default(|previous| previous.emotion_stamp().to_owned());
            }
            Some(record)
        })
        .await
        .map_err(internal)?;
    if let Some(revision) = stale {
        return Err(ActionError::changed_elsewhere(format!(
            "the mind of `{companion}` is at revision {revision}, not {}",
            request.base_revision
        )));
    }
    if written != storage::Change::Written {
        return Err(ActionError::changed_elsewhere(format!(
            "the mind of `{companion}` changed while it was written"
        )));
    }
    storage::mind_view(context, &companion)
        .await
        .map_err(internal)
}

/// One facet an edit named, or the one already there: an empty string clears the
/// facet, while an absent one preserves it.
fn pick_text(patch: Option<String>, current: String) -> String {
    match patch {
        Some(text) if text.trim().is_empty() => String::new(),
        Some(text) => text.trim().to_owned(),
        None => current,
    }
}
