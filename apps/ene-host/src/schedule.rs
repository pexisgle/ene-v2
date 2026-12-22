use crate::{
    actor::{Actor, id, now},
    error::invalid,
    inbox,
    model::truncate,
};
use anyhow::Result;
use croner::{Cron, errors::CronError};
use ene_core::event::Event;
use serde_json::{Map, Value, json};
use sqlx::FromRow;

#[derive(FromRow)]
struct Schedule {
    id: String,
    companion_id: String,
    instruction: String,
    cron: Option<String>,
    zone: String,
    due: i64,
}

pub(crate) async fn schedule_tool(
    actor: &Actor,
    companion: &str,
    args: &Map<String, Value>,
) -> Result<String> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
    match text("action") {
        "list" => {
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
        "delete" => {
            // The entry waiting for this companion goes with the schedule, even
            // when a once-only schedule already left its instruction to it.
            let mut tx = actor.db.begin().await?;
            sqlx::query("DELETE FROM inbox WHERE source=? AND companion_id=?")
                .bind(text("id"))
                .bind(companion)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM schedules WHERE id=? AND companion_id=?")
                .bind(text("id"))
                .bind(companion)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok("Schedule removed.".into())
        }
        "create" => {
            let instruction = text("instruction");
            let cron = (!text("cron").is_empty()).then_some(text("cron"));
            let local = jiff::ZonedDateTime::now();
            let zone = if text("zone").is_empty() {
                local.time_zone().iana_name().unwrap_or("UTC")
            } else {
                text("zone")
            };
            // A cron with no date ahead is refused like a time already past.
            let due = match cron {
                Some(cron) => next(cron, zone, now())?.unwrap_or_default(),
                None => parse_run_at(text("at"), zone)?,
            };
            if due <= now() || instruction.trim().is_empty() || instruction.len() > 8_000 {
                return Err(invalid(
                    "schedule requires a future date and an instruction",
                ));
            }
            let id = id();
            sqlx::query("INSERT INTO schedules VALUES(?,?,?,?,?,?)")
                .bind(&id)
                .bind(companion)
                .bind(instruction)
                .bind(cron)
                .bind(zone)
                .bind(due)
                .execute(&actor.db)
                .await?;
            Ok(id)
        }
        _ => Err(invalid("invalid schedule action")),
    }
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
            Some(cron) => next(cron, &row.zone, now())?,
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
                instruction: truncate(&row.instruction, 8000).into(),
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Resolves a one-shot time given either as an offset instant or as a local date
/// and time read in `zone`, so a companion can say "tomorrow at nine" without
/// naming a UTC offset.
fn parse_run_at(text: &str, zone: &str) -> Result<i64> {
    let text = text.trim();
    if let Ok(at) = text.parse::<jiff::Timestamp>() {
        return Ok(at.as_second());
    }
    if !text.contains(['T', 't', ' ']) {
        return Err(invalid(
            "run_at must be an RFC 3339 time or a local date and time",
        ));
    }
    let local: jiff::civil::DateTime = text
        .parse()
        .map_err(|_| invalid("run_at must be an RFC 3339 time or a local date and time"))?;
    let zone = if zone.trim().is_empty() {
        jiff::tz::TimeZone::system()
    } else {
        jiff::tz::TimeZone::get(zone)?
    };
    zone.to_zoned_datetime(local)
        .map(|at| at.timestamp().as_second())
        .map_err(|_| invalid("run_at is outside the supported range"))
}

/// When `cron` falls due after `now`, or nothing once its dates have run out.
fn next(cron: &str, zone: &str, now: i64) -> Result<Option<i64>> {
    let date = jiff::ZonedDateTime::new(
        jiff::Timestamp::from_second(now)?,
        jiff::tz::TimeZone::get(zone)?,
    );
    match cron.parse::<Cron>()?.find_next_occurrence(&date, false) {
        Ok(next) => Ok(Some(next.timestamp().as_second())),
        Err(CronError::TimeSearchLimitExceeded) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_time_without_an_offset_is_read_in_the_named_zone() -> Result<()> {
        let local = parse_run_at("2099-06-01T09:00:00", "Asia/Tokyo")?;
        let offset = parse_run_at("2099-06-01T09:00:00+09:00", "Asia/Tokyo")?;
        assert_eq!(local, offset);
        assert_eq!(
            local,
            "2099-06-01T00:00:00Z"
                .parse::<jiff::Timestamp>()?
                .as_second()
        );
        Ok(())
    }

    #[test]
    fn a_date_without_a_time_is_rejected() {
        assert!(parse_run_at("2099-06-01", "Asia/Tokyo").is_err());
        assert!(parse_run_at("tomorrow at nine", "Asia/Tokyo").is_err());
    }
}
