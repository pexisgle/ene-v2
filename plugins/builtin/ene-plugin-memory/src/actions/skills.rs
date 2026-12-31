//! The `skill.v1` actions over the person's own `SKILL.md` documents: reading,
//! saving to `settings/skills/` and deleting.

use std::path::Path;
use std::sync::Arc;

use ene_plugin_abi::actions::{ActionError, SkillDeleteRequest, SkillDocument, SkillSaveRequest};
use ene_plugin_abi::host::HostContext;
use serde::Deserialize;

use crate::skills::{self, Root};

use super::internal;

/// The request of `skill.get`, which names the document it asks for.
#[derive(Clone, Debug, Deserialize)]
pub(super) struct SkillGetRequest {
    name: String,
}

/// The plugin's own data directory, when the host gave it one.
pub(super) fn data_dir(context: &Arc<dyn HostContext>) -> std::result::Result<&Path, ActionError> {
    context.data_dir().ok_or_else(|| {
        ActionError::invalid_input("this host gave ene.memory no data directory to keep skills in")
    })
}

/// Reads one `SKILL.md`, the person's own copy first.
pub(super) fn skill_get(
    context: &Arc<dyn HostContext>,
    request: &SkillGetRequest,
) -> std::result::Result<SkillDocument, ActionError> {
    let dir = data_dir(context)?;
    skills::read(dir, &request.name)
        .map_err(internal)?
        .ok_or_else(|| ActionError::not_found(format!("no skill `{}`", request.name)))
}

/// Saves one `SKILL.md` into the person's own skills.
pub(super) fn skill_save(
    context: &Arc<dyn HostContext>,
    request: &SkillSaveRequest,
) -> std::result::Result<SkillDocument, ActionError> {
    let dir = data_dir(context)?;
    skills::save(dir, Root::Settings, request).map_err(|error| {
        ActionError::invalid(
            "name",
            format!("the skill `{}` cannot be saved: {error}", request.name),
        )
    })
}

/// Deletes one `SKILL.md` from both directories.
pub(super) fn skill_delete(
    context: &Arc<dyn HostContext>,
    request: &SkillDeleteRequest,
) -> std::result::Result<(), ActionError> {
    let dir = data_dir(context)?;
    skills::delete(dir, &request.name).map_err(|error| {
        ActionError::invalid(
            "name",
            format!("the skill `{}` cannot be deleted: {error}", request.name),
        )
    })
}
