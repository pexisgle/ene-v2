//! Skills: the steps a companion wrote down because they worked.

use crate::{
    actor::Actor,
    error::{invalid, missing, required},
    tools::Arguments,
};
use anyhow::Result;
use schemars::JsonSchema;
use serde::Deserialize;
use sqlx::SqliteConnection;

/// Forgets one companion's skills, or every companion's.
pub(crate) async fn forget(db: &mut SqliteConnection, companion: Option<&str>) -> Result<()> {
    sqlx::query("DELETE FROM skills WHERE ?1 IS NULL OR companion_id=?1")
        .bind(companion)
        .execute(db)
        .await?;
    Ok(())
}

/// What the `skill` tool asks for: one action, and what it needs.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct SkillCall {
    action: Action,
    /// The name of the skill, for `get` and `save`.
    name: Option<String>,
    /// What the skill is for, in one line, for `save`.
    overview: Option<String>,
    /// The steps that worked, for `save`.
    instructions: Option<String>,
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Action {
    List,
    Get,
    Save,
}

impl Arguments for SkillCall {
    /// Listing and reading change nothing, so only saving claims the utterance.
    fn acts(&self) -> bool {
        matches!(self.action, Action::Save)
    }
}

pub(crate) async fn skill(actor: &Actor, companion: &str, call: SkillCall) -> Result<String> {
    match call.action {
        Action::List => {
            let rows = sqlx::query_as::<_, (String, String)>(
                "SELECT name,overview FROM skills WHERE companion_id=? ORDER BY name",
            )
            .bind(companion)
            .fetch_all(&actor.db)
            .await?;
            Ok(serde_json::to_string(&rows)?)
        }
        Action::Get => {
            sqlx::query_scalar("SELECT instructions FROM skills WHERE companion_id=? AND name=?")
                .bind(companion)
                .bind(required(call.name, "skill get requires a name")?)
                .fetch_optional(&actor.db)
                .await?
                .ok_or_else(|| missing("no skill has this name"))
        }
        Action::Save => {
            let name = required(call.name, "skill save requires a name")?;
            let overview = call.overview.unwrap_or_default();
            let instructions = required(call.instructions, "skill save requires instructions")?;
            let (name, overview) = (name.trim(), overview.trim());
            let instructions = instructions.trim();
            if name.is_empty()
                || name.len() > 128
                || overview.len() > 600
                || instructions.is_empty()
                || instructions.len() > 8000
            {
                return Err(invalid("skill exceeds size limits"));
            }
            let result = sqlx::query(
                    "INSERT INTO skills (companion_id,name,overview,instructions)
                    SELECT ?,?,?,? WHERE (SELECT count(*) FROM skills WHERE companion_id=?) < 64
                      OR EXISTS (SELECT 1 FROM skills WHERE companion_id=? AND name=?)
                    ON CONFLICT(companion_id,name) DO UPDATE SET overview=excluded.overview,instructions=excluded.instructions"
                ).bind(companion).bind(name).bind(overview).bind(instructions)
                    .bind(companion).bind(companion).bind(name).execute(&actor.db).await?;
            if result.rows_affected() == 0 {
                return Err(invalid("skill capacity reached"));
            }
            Ok("Skill saved.".into())
        }
    }
}
