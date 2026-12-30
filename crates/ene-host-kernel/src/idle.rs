//! The idle moment: a companion that has heard nothing for a while may say so.
//!
//! The resident loop of each companion keeps the clock, because it is the only
//! owner of its own turn and of what it waits on: when nothing has been said by
//! either side and no turn has run for the period, it offers the companion a
//! `time.idle` stimulus. Nothing here talks to a model or a network.

use ene_domain::{
    id::CompanionId,
    safety::{Stimulus, StimulusKind},
    types::Urgency,
};
use std::{collections::BTreeMap, time::Duration};

/// How long one companion may stay quiet before it is offered a word.
pub(crate) const PERIOD: Duration = Duration::from_secs(20 * 60);

/// One `time.idle` stimulus for one companion, saying how long the quiet has
/// lasted.
pub(crate) fn stimulus(companion_id: &CompanionId, quiet_for: Duration) -> Stimulus {
    let minutes = quiet_for.as_secs() / 60;
    Stimulus {
        id: format!("idle:{companion_id}:{}", crate::clock::now_millis()),
        kind: StimulusKind::TimeIdle,
        urgency: Urgency::DropIfBusy,
        source_client_id: None,
        target_companion_id: Some(companion_id.clone()),
        text: Some(format!(
            "{minutes}分ほど、利用者とのあいだに何も言葉がありません。"
        )),
        attachments: Vec::new(),
        watch_ids: Vec::new(),
        blob_ids: Vec::new(),
        local_only: false,
        expires_at: None,
        metadata: BTreeMap::new(),
    }
}
