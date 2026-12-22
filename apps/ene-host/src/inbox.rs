//! The one durable inbox of the events a companion must be told about.
//!
//! An entry is written inside the transaction of the state change it reports
//! and removed only by the turn that answers it, so an interruption, a failed
//! model or a restart leaves it waiting for another attempt. Each entry is its
//! own turn, and its id is that turn's id on every attempt.

use crate::actor::{Actor, now};
use anyhow::Result;
use ene_core::{event::Event, mind::Role};
use sqlx::{FromRow, SqliteConnection, types::Json};

/// How many ready entries one tick looks at.
const BATCH: i64 = 32;

#[derive(FromRow)]
struct Entry {
    id: String,
    companion_id: String,
    source: String,
    event: Json<Event>,
}

/// Writes an event into the caller's transaction, ready now.
pub(crate) async fn push(
    db: &mut SqliteConnection,
    companion: &str,
    source: &str,
    event: &Event,
) -> Result<()> {
    sqlx::query("INSERT INTO inbox(id,companion_id,source,event,ready_at) VALUES(?,?,?,?,?)")
        .bind(crate::actor::id())
        .bind(companion)
        .bind(source)
        .bind(Json(event))
        .bind(now())
        .execute(db)
        .await?;
    Ok(())
}

/// Delivers the ready entries of the companions with no turn in flight, each
/// into a turn of its own.
///
/// One entry that cannot be delivered is logged and never holds back the
/// others.
pub(crate) async fn deliver(actor: &mut Actor) -> Result<()> {
    let entries: Vec<Entry> = sqlx::query_as(
        "SELECT id,companion_id,source,event FROM inbox
         WHERE ready_at<=? AND companion_id NOT IN (SELECT value FROM json_each(?))
         ORDER BY ready_at, position LIMIT ?",
    )
    .bind(now())
    .bind(serde_json::to_string(
        &actor.conversations.turns.keys().collect::<Vec<_>>(),
    )?)
    .bind(BATCH)
    .fetch_all(&actor.db)
    .await?;
    for entry in entries {
        // An earlier entry may have started this companion's turn.
        if actor.conversations.turns.contains_key(&entry.companion_id) {
            continue;
        }
        if deliver_one(actor, entry).await.is_err() {
            tracing::warn!("an inbox entry was not delivered");
        }
    }
    Ok(())
}

/// Starts the turn that answers one entry, or drops an entry that needs none.
async fn deliver_one(actor: &mut Actor, entry: Entry) -> Result<()> {
    let event = entry.event.0;
    // A card lives in memory only, so one answered, withdrawn or from before
    // the last start can never be delivered: it goes instead of waiting.
    if matches!(event, Event::ApprovalPending { .. })
        && !actor.approvals.pending.contains_key(&entry.source)
    {
        return acknowledge(&mut *actor.db.acquire().await?, &entry.id).await;
    }
    let answered = actor
        .journal(&entry.companion_id)
        .await?
        .has_message(&entry.id, Role::Assistant)
        .await?;
    if answered {
        // The host stopped between journalling the reply and acknowledging it.
        return acknowledge(&mut *actor.db.acquire().await?, &entry.id).await;
    }
    defer(&mut *actor.db.acquire().await?, &entry.id).await?;
    actor
        .answer_event(&entry.companion_id, entry.id, &event)
        .await
}

/// Removes the entry a finished turn answered; a turn that came from nowhere in
/// the inbox has none, and removing none succeeds.
pub(crate) async fn acknowledge(db: &mut SqliteConnection, turn: &str) -> Result<()> {
    take(db, turn).await?;
    Ok(())
}

/// Removes the entry `turn` answers and answers whether it was still waiting.
pub(crate) async fn take(db: &mut SqliteConnection, turn: &str) -> Result<bool> {
    Ok(sqlx::query("DELETE FROM inbox WHERE id=?")
        .bind(turn)
        .execute(db)
        .await?
        .rows_affected()
        > 0)
}

/// Whether this turn is a second or later attempt, which has already told the
/// person why it failed.
pub(crate) async fn retried(db: &mut SqliteConnection, turn: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM inbox WHERE id=? AND attempts>1)")
            .bind(turn)
            .fetch_one(db)
            .await?,
    )
}

/// Pushes the next attempt back before the turn starts, so a turn that fails or
/// is cut off waits instead of starting again at once.
async fn defer(db: &mut SqliteConnection, turn: &str) -> Result<()> {
    sqlx::query(
        "UPDATE inbox SET ready_at=?+min(300,5*(1<<min(attempts,6))), attempts=attempts+1
         WHERE id=?",
    )
    .bind(now())
    .bind(turn)
    .execute(db)
    .await?;
    Ok(())
}
