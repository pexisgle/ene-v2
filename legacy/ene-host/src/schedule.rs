//! Schedules: what a companion is asked to do later, once or again and again.

use crate::{
    actor::{Actor, id, now},
    error::{invalid, required},
    inbox,
    tools::Arguments,
};
use anyhow::Result;
use croner::{Cron, errors::CronError};
use ene_core::event::Event;
use jiff::{Timestamp, ZonedDateTime, civil::DateTime, tz::TimeZone};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use sqlx::{FromRow, SqliteConnection};

/// The most bytes one instruction may take.
const INSTRUCTION_BYTES: usize = 8_000;

#[derive(FromRow)]
struct Schedule {
    id: String,
    companion_id: String,
    instruction: String,
    cron: Option<String>,
    zone: String,
    due: i64,
}

/// What the `schedule` tool asks for: one action, and what it needs.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ScheduleCall {
    action: Action,
    /// The schedule to delete, for `delete`.
    id: Option<String>,
    /// What the companion should do, for `create`.
    instruction: Option<String>,
    /// A local date and time for a once-only schedule, for `create`.
    at: Option<String>,
    /// A cron expression for a repeating schedule, for `create`.
    cron: Option<String>,
    /// The time zone of `at` or `cron`; the person's own when left out.
    zone: Option<String>,
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Action {
    List,
    Create,
    Delete,
}

impl Arguments for ScheduleCall {
    /// Listing changes nothing, so only creating or deleting claims the
    /// utterance.
    fn acts(&self) -> bool {
        !matches!(self.action, Action::List)
    }
}

pub(crate) async fn schedule_tool(
    actor: &Actor,
    companion: &str,
    call: ScheduleCall,
) -> Result<String> {
    match call.action {
        Action::List => {
            let rows: Vec<Schedule> = sqlx::query_as(
                "SELECT * FROM schedules WHERE companion_id=? ORDER BY due LIMIT 100",
            )
            .bind(companion)
            .fetch_all(&actor.db)
            .await?;
            Ok(serde_json::to_string(&rows.iter().map(|row| json!({
                    "id": row.id, "instruction": row.instruction, "cron": row.cron, "zone": row.zone, "due": row.due,
                })).collect::<Vec<_>>())?)
        }
        Action::Delete => {
            let id = required(call.id, "schedule delete requires an id")?;
            // The entry waiting for this companion goes with the schedule, even
            // when a once-only schedule already left its instruction to it.
            let mut tx = actor.db.begin().await?;
            sqlx::query("DELETE FROM inbox WHERE source=? AND companion_id=?")
                .bind(&id)
                .bind(companion)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM schedules WHERE id=? AND companion_id=?")
                .bind(&id)
                .bind(companion)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok("Schedule removed.".into())
        }
        Action::Create => {
            let instruction =
                required(call.instruction, "schedule create requires an instruction")?;
            if instruction.trim().is_empty() || instruction.len() > INSTRUCTION_BYTES {
                return Err(invalid(format!(
                    "a schedule's instruction must hold 1 to {INSTRUCTION_BYTES} bytes of text"
                )));
            }
            let zone = given(call.zone).unwrap_or_else(own_zone);
            let cron = given(call.cron);
            let due = if let Some(cron) = &cron {
                next(cron, &zone)?
            } else {
                let at = required(given(call.at), "schedule create requires `at` or `cron`")?;
                Some(instant(&at, &zone)?)
            };
            // A cron with no date ahead is refused like a time already past.
            let due = due
                .filter(|due| *due > now())
                .ok_or_else(|| invalid("a schedule must fall due in the future"))?;
            let id = id();
            sqlx::query(
                "INSERT INTO schedules(id,companion_id,instruction,cron,zone,due)
                 VALUES(?,?,?,?,?,?)",
            )
            .bind(&id)
            .bind(companion)
            .bind(&instruction)
            .bind(cron)
            .bind(&zone)
            .bind(due)
            .execute(&actor.db)
            .await?;
            Ok(id)
        }
    }
}

/// A field a model left blank is one it left out.
fn given(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.trim().is_empty())
}

/// Forgets one companion's schedules, or every companion's.
pub(crate) async fn forget(db: &mut SqliteConnection, companion: Option<&str>) -> Result<()> {
    sqlx::query("DELETE FROM schedules WHERE ?1 IS NULL OR companion_id=?1")
        .bind(companion)
        .execute(db)
        .await?;
    Ok(())
}

/// Turns every due schedule into an inbox entry, which is then the only copy of
/// the instruction: an entry still waiting keeps its schedule from firing again.
pub(crate) async fn queue_due(db: &sqlx::SqlitePool) -> Result<()> {
    let mut tx = db.begin().await?;
    let rows: Vec<Schedule> = sqlx::query_as(
        "SELECT s.* FROM schedules s WHERE s.due<=?
         AND NOT EXISTS(SELECT 1 FROM inbox i WHERE i.source=s.id)
         ORDER BY s.due LIMIT 32",
    )
    .bind(now())
    .fetch_all(&mut *tx)
    .await?;
    for row in rows {
        let due = match row.cron.as_deref() {
            Some(cron) => next(cron, &row.zone)?,
            None => None,
        };
        match due {
            Some(due) => {
                sqlx::query("UPDATE schedules SET due=? WHERE id=?")
                    .bind(due)
                    .bind(&row.id)
                    .execute(&mut *tx)
                    .await?;
            }
            // A schedule with no time left has said what it had to: its entry
            // carries it.
            None => {
                sqlx::query("DELETE FROM schedules WHERE id=?")
                    .bind(&row.id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        inbox::push(
            &mut tx,
            &row.companion_id,
            &row.id,
            &Event::ScheduleDue {
                instruction: row.instruction,
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The zone this machine keeps its own time in.
fn own_zone() -> String {
    TimeZone::system().iana_name().unwrap_or("UTC").to_owned()
}

fn time_zone(name: &str) -> Result<TimeZone> {
    TimeZone::get(name).map_err(|_| invalid("`zone` must be an IANA time zone, like Asia/Tokyo"))
}

/// The moment `at` names: a time with its own offset, or a local date and time
/// read in `zone`, so a companion can say "tomorrow at nine" without naming an
/// offset.
fn instant(at: &str, zone: &str) -> Result<i64> {
    let refused =
        || invalid("`at` must be a local date and time, like 2026-04-01T09:00, or RFC 3339");
    let at = at.trim();
    if let Ok(at) = at.parse::<Timestamp>() {
        return Ok(at.as_second());
    }
    // A date alone would mean midnight, which nobody asks for by leaving it out.
    if !at.contains(['T', 't', ' ']) {
        return Err(refused());
    }
    let local: DateTime = at.parse().map_err(|_| refused())?;
    let at = time_zone(zone)?
        .to_zoned_datetime(local)
        .map_err(|_| refused())?;
    Ok(at.timestamp().as_second())
}

/// When `cron` falls due next, or nothing once its dates have run out.
fn next(cron: &str, zone: &str) -> Result<Option<i64>> {
    let now = ZonedDateTime::new(Timestamp::from_second(now())?, time_zone(zone)?);
    let cron: Cron = cron
        .parse()
        .map_err(|_| invalid("`cron` must be a cron expression, like 0 9 * * 1"))?;
    match cron.find_next_occurrence(&now, false) {
        Ok(next) => Ok(Some(next.timestamp().as_second())),
        Err(CronError::TimeSearchLimitExceeded) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestActor;

    #[test]
    fn a_local_time_without_an_offset_is_read_in_the_named_zone() -> Result<()> {
        let local = instant("2099-06-01T09:00:00", "Asia/Tokyo")?;
        assert_eq!(local, instant("2099-06-01T09:00:00+09:00", "UTC")?);
        assert_eq!(
            local,
            "2099-06-01T00:00:00Z".parse::<Timestamp>()?.as_second()
        );
        Ok(())
    }

    /// A model that asks for something wrong reads what to correct, in the
    /// names of the arguments it wrote.
    #[tokio::test]
    async fn a_schedule_that_cannot_be_kept_says_what_is_wrong_with_it() -> Result<()> {
        let actor = TestActor::new().await?;
        let ahead = "2099-06-01T09:00";
        for (asked, named) in [
            (json!({}), "`at` or `cron`"),
            (json!({"at": "2099-06-01"}), "`at`"),
            (json!({"at": "tomorrow at nine"}), "`at`"),
            (json!({"at": "2001-06-01T09:00"}), "future"),
            (json!({"cron": "every day"}), "`cron`"),
            (json!({"cron": "0 0 30 2 *"}), "future"),
            (json!({"at": ahead, "zone": "Mars"}), "`zone`"),
            (json!({"at": ahead, "instruction": " "}), "instruction"),
        ] {
            let mut call = json!({"action": "create", "instruction": "water the plants"});
            for (key, value) in asked.as_object().into_iter().flatten() {
                call[key] = value.clone();
            }
            let refused = schedule_tool(&actor, "ene", serde_json::from_value(call)?).await;
            let refused = crate::error::tool_failure(&refused.expect_err("refused"));
            assert!(refused.contains(named), "{asked}: {refused}");
        }
        let call = json!({"action": "create", "instruction": "water the plants", "at": ahead});
        schedule_tool(&actor, "ene", serde_json::from_value(call)?).await?;
        Ok(())
    }
}
