//! One companion's conversation history, stored only in the SQLite WAL.
//!
//! There is no staged file, no byte-offset index and no cached length: a
//! message, a reflection summary and the memories a prompt injected are rows,
//! and every function here writes them through the caller's connection so a
//! finished turn commits once. A place counts from 1 without gaps, so the place
//! a client reads is the row's own.

use anyhow::{Result, bail};
use ene_core::conversation::{Message, Role};
use ene_rpc as w;
use futures_util::TryStreamExt as _;
use sqlx::SqliteConnection;
use std::{collections::HashMap, ops::RangeInclusive};

/// A message and its place in the companion's conversation. Places count from 1
/// without gaps.
pub(crate) struct Entry {
    pub position: u64,
    pub message: Message,
}

/// What reflection folded the start of a conversation into.
#[derive(Default)]
pub(crate) struct Summary {
    /// The position of the last message it covers, 0 when it covers none.
    pub through: u64,
    pub text: String,
}

/// Appends one message to the end of a companion's conversation and answers the
/// place it took. The place comes from the table, so no caller has to remember
/// how long the history is.
pub(crate) async fn append(
    db: &mut SqliteConnection,
    companion: &str,
    message: &Message,
    client_id: Option<&str>,
) -> Result<u64> {
    let position: i64 = sqlx::query_scalar(
        "INSERT INTO conversation_messages(companion_id,position,id,turn_id,role,text,time,message_id)
         SELECT ?1,coalesce(max(position),0)+1,?2,?3,?4,?5,?6,?7
         FROM conversation_messages WHERE companion_id=?1
         RETURNING position",
    )
    .bind(companion)
    .bind(&message.id)
    .bind(&message.turn_id)
    .bind(role_name(message.role))
    .bind(&message.text)
    .bind(message.time)
    .bind(client_id)
    .fetch_one(&mut *db)
    .await?;
    Ok(u64::try_from(position)?)
}

/// Whether anything of `turn` is in the companion's history yet.
async fn holds_turn(db: &mut SqliteConnection, companion: &str, turn: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE companion_id=? AND turn_id=?)",
    )
    .bind(companion)
    .bind(turn)
    .fetch_one(db)
    .await?)
}

/// Appends one message a turn leaves in the history, with `trigger` before it
/// when nothing of the turn is there yet.
///
/// A turn that answers an event reads as it happened: the event, then what the
/// turn said and did about it. A turn that keeps nothing of itself keeps no
/// trigger either, and a second attempt at the same turn finds the trigger it
/// already wrote.
pub(crate) async fn append_turn(
    db: &mut SqliteConnection,
    companion: &str,
    trigger: Option<Message>,
    message: Message,
) -> Result<Vec<Entry>> {
    let trigger = match trigger {
        Some(trigger) if !holds_turn(&mut *db, companion, &trigger.turn_id).await? => Some(trigger),
        _ => None,
    };
    let mut entries = Vec::with_capacity(2);
    for message in trigger.into_iter().chain([message]) {
        let position = append(&mut *db, companion, &message, None).await?;
        entries.push(Entry { position, message });
    }
    Ok(entries)
}

/// The one summary a companion's history is folded into.
pub(crate) async fn summary(db: &mut SqliteConnection, companion: &str) -> Result<Summary> {
    let stored = sqlx::query_as::<_, (i64, String)>(
        "SELECT through,text FROM conversation_summaries WHERE companion_id=?",
    )
    .bind(companion)
    .fetch_optional(&mut *db)
    .await?;
    Ok(match stored {
        Some((through, text)) => Summary {
            through: u64::try_from(through)?,
            text,
        },
        None => Summary::default(),
    })
}

/// Records a summary that covers more than the stored one: a later window never
/// shortens what reflection already folded.
pub(crate) async fn summarize(
    db: &mut SqliteConnection,
    companion: &str,
    summary: &Summary,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO conversation_summaries(companion_id,through,text) VALUES(?,?,?)
         ON CONFLICT(companion_id) DO UPDATE SET through=excluded.through,text=excluded.text
         WHERE excluded.through > conversation_summaries.through",
    )
    .bind(companion)
    .bind(i64::try_from(summary.through)?)
    .bind(&summary.text)
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// The messages a prompt replays, oldest first: everything after the summary
/// that fits `budget`, without the person's own message for `turn`.
///
/// The first message past the budget stays, so prompt fitting still sees where
/// the history was cut. A tool call of `turn` is kept: the prompt of a later
/// attempt at the same turn must show what that attempt already did.
pub(crate) async fn prompt_history(
    db: &mut SqliteConnection,
    companion: &str,
    turn: &str,
    budget: usize,
) -> Result<Vec<Message>> {
    let mut rows = sqlx::query_as::<_, Row>(
        "SELECT position,id,turn_id,role,text,time FROM conversation_messages
         WHERE companion_id=?1
           AND position > coalesce((SELECT through FROM conversation_summaries
                                    WHERE companion_id=?1),0)
           AND NOT (turn_id=?2 AND role='user')
         ORDER BY position DESC",
    )
    .bind(companion)
    .bind(turn)
    .fetch(&mut *db);
    let mut remaining = budget;
    let mut history = Vec::new();
    while let Some(row) = rows.try_next().await? {
        let message = entry_of(row)?.message;
        let Some(left) = remaining.checked_sub(message.prompt_tokens()) else {
            history.push(message);
            break;
        };
        remaining = left;
        history.push(message);
    }
    history.reverse();
    Ok(history)
}

/// The messages after the summary, oldest first: what reflection has still to
/// fold.
pub(crate) async fn unsummarized(
    db: &mut SqliteConnection,
    companion: &str,
    limit: u32,
) -> Result<Vec<Entry>> {
    let rows = sqlx::query_as::<_, Row>(
        "SELECT position,id,turn_id,role,text,time FROM conversation_messages
         WHERE companion_id=?1
           AND position > coalesce((SELECT through FROM conversation_summaries
                                    WHERE companion_id=?1),0)
         ORDER BY position LIMIT ?2",
    )
    .bind(companion)
    .bind(i64::from(limit))
    .fetch_all(&mut *db)
    .await?;
    rows.into_iter().map(entry_of).collect()
}

/// One page of the history, oldest first, ending before `before`: the newest
/// page when there is none.
pub(crate) async fn page(
    db: &mut SqliteConnection,
    companion: &str,
    before: Option<u64>,
    limit: u32,
) -> Result<Vec<Entry>> {
    let rows = sqlx::query_as::<_, Row>(
        "SELECT position,id,turn_id,role,text,time FROM conversation_messages
         WHERE companion_id=?1 AND (?2 IS NULL OR position < ?2)
         ORDER BY position DESC LIMIT ?3",
    )
    .bind(companion)
    .bind(before.map(i64::try_from).transpose()?)
    .bind(i64::from(limit))
    .fetch_all(&mut *db)
    .await?;
    let mut entries = rows
        .into_iter()
        .map(entry_of)
        .collect::<Result<Vec<Entry>>>()?;
    entries.reverse();
    Ok(entries)
}

/// The id of the message a client already sent as `client_id`.
pub(crate) async fn sent(
    db: &mut SqliteConnection,
    companion: &str,
    client_id: &str,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM conversation_messages WHERE companion_id=? AND message_id=?",
    )
    .bind(companion)
    .bind(client_id)
    .fetch_optional(&mut *db)
    .await?)
}

/// Replaces the last message when it is the user message of `turn`, which is
/// how a spoken input nobody answered yet takes in what the speaker went on to
/// say. Answers the place it kept, or `None` when the last message is anything
/// else: a reply, a tool call, a newer message, or a message the summary already
/// covers.
pub(crate) async fn rewrite_last(
    db: &mut SqliteConnection,
    companion: &str,
    turn: &str,
    message: &Message,
) -> Result<Option<u64>> {
    let position: Option<i64> = sqlx::query_scalar(
        "UPDATE conversation_messages SET id=?1,turn_id=?2,text=?3,time=?4
         WHERE companion_id=?5
           AND position=(SELECT max(position) FROM conversation_messages WHERE companion_id=?5)
           AND turn_id=?6 AND role='user'
           AND position > coalesce((SELECT through FROM conversation_summaries
                                    WHERE companion_id=?5),0)
         RETURNING position",
    )
    .bind(&message.id)
    .bind(&message.turn_id)
    .bind(&message.text)
    .bind(message.time)
    .bind(companion)
    .bind(turn)
    .fetch_optional(&mut *db)
    .await?;
    position.map(u64::try_from).transpose().map_err(Into::into)
}

/// Takes back the last message when it is the user message of `turn`, which is
/// how a turn that failed before anything answered frees its words to be sent
/// again. The words come back, or `None` when anything else is last: a reply, a
/// tool call, a newer message, or a message the summary already covers.
pub(crate) async fn retract(
    db: &mut SqliteConnection,
    companion: &str,
    turn: &str,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "DELETE FROM conversation_messages
         WHERE companion_id=?1
           AND position=(SELECT max(position) FROM conversation_messages WHERE companion_id=?1)
           AND turn_id=?2 AND role='user'
           AND position > coalesce((SELECT through FROM conversation_summaries
                                    WHERE companion_id=?1),0)
         RETURNING text",
    )
    .bind(companion)
    .bind(turn)
    .fetch_optional(&mut *db)
    .await?)
}

/// Records the memories a turn's prompt carried, so a later turn can tell what
/// the reply actually saw. A corrected memory replaces the revision recorded.
pub(crate) async fn inject(
    db: &mut SqliteConnection,
    companion: &str,
    turn: &str,
    memories: &[w::Memory],
) -> Result<()> {
    for memory in memories {
        sqlx::query(
            "INSERT INTO conversation_injections(companion_id,turn_id,memory_id,revision)
             VALUES(?,?,?,?)
             ON CONFLICT(companion_id,turn_id,memory_id)
             DO UPDATE SET revision=excluded.revision",
        )
        .bind(companion)
        .bind(turn)
        .bind(&memory.id)
        .bind(memory.revision)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

/// The memories the prompts of the messages in `positions` injected, by memory
/// id: one row per memory, so a corrected one replaces its revision.
pub(crate) async fn injected(
    db: &mut SqliteConnection,
    companion: &str,
    positions: RangeInclusive<u64>,
) -> Result<HashMap<String, i64>> {
    let rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT memory_id,revision FROM conversation_injections
         WHERE companion_id=?1 AND turn_id IN (
             SELECT turn_id FROM conversation_messages
             WHERE companion_id=?1 AND position BETWEEN ?2 AND ?3)",
    )
    .bind(companion)
    .bind(i64::try_from(*positions.start())?)
    .bind(i64::try_from(*positions.end())?)
    .fetch_all(&mut *db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Forgets one companion's conversation, or every companion's.
pub(crate) async fn forget(db: &mut SqliteConnection, companion: Option<&str>) -> Result<()> {
    for statement in [
        "DELETE FROM conversation_messages WHERE ?1 IS NULL OR companion_id=?1",
        "DELETE FROM conversation_summaries WHERE ?1 IS NULL OR companion_id=?1",
        "DELETE FROM conversation_injections WHERE ?1 IS NULL OR companion_id=?1",
    ] {
        sqlx::query(statement)
            .bind(companion)
            .execute(&mut *db)
            .await?;
    }
    Ok(())
}

/// `position,id,turn_id,role,text,time` of one message.
type Row = (i64, String, String, String, String, i64);

fn entry_of((position, id, turn_id, role, text, time): Row) -> Result<Entry> {
    Ok(Entry {
        position: u64::try_from(position)?,
        message: Message {
            id,
            turn_id,
            role: parse_role(&role)?,
            text,
            time,
        },
    })
}

const fn role_name(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Trigger => "trigger",
        Role::Action => "action",
    }
}

fn parse_role(name: &str) -> Result<Role> {
    match name {
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        "trigger" => Ok(Role::Trigger),
        "action" => Ok(Role::Action),
        other => bail!("invalid conversation role {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestActor, column};

    fn message(index: usize) -> Message {
        Message {
            id: format!("message-{index}"),
            turn_id: format!("turn-{index}"),
            role: Role::User,
            text: format!("entry {index}"),
            time: 0,
        }
    }

    /// The tool call one turn made, which only the prompt history replays.
    fn call(turn: &str) -> Message {
        Message {
            id: format!("call-{turn}"),
            turn_id: turn.into(),
            role: Role::Action,
            text: r#"{"call":"call-1","tool":"work","arguments":{},"output":"started"}"#.into(),
            time: 0,
        }
    }

    /// What the first `through` messages were folded into.
    fn folded(through: u64) -> Summary {
        Summary {
            through,
            text: format!("the first {through}"),
        }
    }

    #[tokio::test]
    async fn history_pages_keep_their_order_and_their_places() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        for index in 0..200 {
            assert_eq!(
                append(&mut db, "ene", &message(index), None).await?,
                index as u64 + 1,
                "a place counts from one"
            );
        }
        let newest = page(&mut db, "ene", None, 10).await?;
        assert_eq!(
            newest
                .iter()
                .map(|entry| entry.position)
                .collect::<Vec<_>>(),
            (191..=200).collect::<Vec<_>>()
        );
        assert_eq!(newest[0].message.text, "entry 190");
        let older = page(&mut db, "ene", Some(191), 10).await?;
        assert_eq!(
            older.iter().map(|entry| entry.position).collect::<Vec<_>>(),
            (181..=190).collect::<Vec<_>>()
        );
        assert!(page(&mut db, "ene", Some(1), 10).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_prompt_history_stops_at_its_budget_and_keeps_what_crossed_it() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        for index in 0..5 {
            append(&mut db, "ene", &message(index), None).await?;
        }
        // Room for two messages and a little of the third.
        let history = prompt_history(&mut db, "ene", "unknown", 2 * 23 + 1).await?;
        assert_eq!(
            history
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            ["entry 2", "entry 3", "entry 4"],
            "the message past the budget stays, so fitting sees the cut"
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_current_turn_is_left_out_of_its_own_prompt_history() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        append(&mut db, "ene", &message(0), None).await?;
        assert!(
            prompt_history(&mut db, "ene", "turn-0", 10_000)
                .await?
                .is_empty(),
            "a turn never re-reads its own message"
        );
        assert_eq!(
            prompt_history(&mut db, "ene", "other", 10_000).await?.len(),
            1
        );
        Ok(())
    }

    /// A retried turn reads what its earlier attempt already did: the call is
    /// part of the history, the input it answers is not.
    #[tokio::test]
    async fn a_prompt_history_keeps_the_calls_of_the_turn_it_answers() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        append(&mut db, "ene", &message(0), None).await?;
        append(&mut db, "ene", &call("turn-0"), None).await?;
        let history = prompt_history(&mut db, "ene", "turn-0", 10_000).await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, Role::Action);
        Ok(())
    }

    #[tokio::test]
    async fn every_committed_message_and_client_id_is_a_row() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        append(&mut db, "ene", &message(0), Some("client-message")).await?;
        for index in 1..5 {
            append(&mut db, "ene", &message(index), None).await?;
        }
        assert_eq!(
            sent(&mut db, "ene", "client-message").await?.as_deref(),
            Some("message-0")
        );
        assert_eq!(sent(&mut db, "ene", "never-sent").await?, None);
        // A second connection reads the very same rows: nothing is cached.
        let mut other = actor.db.acquire().await?;
        assert_eq!(page(&mut other, "ene", None, 10).await?.len(), 5);
        assert_eq!(
            sent(&mut other, "ene", "client-message").await?.as_deref(),
            Some("message-0")
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_a_message_the_summary_does_not_cover_is_rewritten() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        append(&mut db, "ene", &message(0), None).await?;
        let more = message(1);
        assert_eq!(
            rewrite_last(&mut db, "ene", "turn-0", &more).await?,
            Some(1)
        );
        summarize(&mut db, "ene", &folded(1)).await?;
        assert_eq!(
            rewrite_last(&mut db, "ene", "turn-1", &message(2)).await?,
            None
        );
        assert_eq!(page(&mut db, "ene", None, 10).await?[0].message.id, more.id);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_turns_message_is_taken_back_with_its_client_id() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        append(&mut db, "ene", &message(0), None).await?;
        append(&mut db, "ene", &message(1), None).await?;
        summarize(&mut db, "ene", &folded(2)).await?;
        append(&mut db, "ene", &message(2), Some("client-2")).await?;

        assert_eq!(
            retract(&mut db, "ene", "turn-2").await?.as_deref(),
            Some("entry 2")
        );
        assert_eq!(page(&mut db, "ene", None, 10).await?.len(), 2);
        assert!(unsummarized(&mut db, "ene", 10).await?.is_empty());
        assert_eq!(sent(&mut db, "ene", "client-2").await?, None);
        // The summarized start is not a turn's to take back.
        assert_eq!(retract(&mut db, "ene", "turn-1").await?, None);
        assert_eq!(page(&mut db, "ene", None, 10).await?.len(), 2);

        // The place the message left is free again, the same client id too.
        assert_eq!(
            append(&mut db, "ene", &message(2), Some("client-2")).await?,
            3
        );
        assert_eq!(
            sent(&mut db, "ene", "client-2").await?.as_deref(),
            Some("message-2")
        );
        Ok(())
    }

    /// Anything a turn put after its message keeps that message: the host only
    /// takes back what nothing of the turn answered.
    #[tokio::test]
    async fn a_message_a_reply_or_a_call_follows_stays() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        append(&mut db, "ene", &message(0), None).await?;
        append(&mut db, "ene", &call("turn-0"), None).await?;
        assert_eq!(retract(&mut db, "ene", "turn-0").await?, None);
        assert_eq!(page(&mut db, "ene", None, 10).await?.len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_summary_survives_a_restart_and_never_shortens() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        for index in 0..5 {
            append(&mut db, "ene", &message(index), None).await?;
        }
        // An older fold of the same conversation is already covered.
        for through in [4, 2] {
            summarize(&mut db, "ene", &folded(through)).await?;
        }
        let mut other = actor.db.acquire().await?;
        let stored = summary(&mut other, "ene").await?;
        assert_eq!((stored.through, stored.text), (4, folded(4).text));
        let left = unsummarized(&mut other, "ene", 10).await?;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].position, 5);
        Ok(())
    }

    #[tokio::test]
    async fn injections_are_read_back_per_turn_and_follow_a_correction() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        for index in 0..2 {
            append(&mut db, "ene", &message(index), None).await?;
        }
        let memory = |revision| w::Memory {
            id: "memory-a".into(),
            revision,
            ..Default::default()
        };
        inject(&mut db, "ene", "turn-0", &[memory(1)]).await?;
        assert_eq!(
            injected(&mut db, "ene", 1..=2).await?,
            HashMap::from([("memory-a".to_owned(), 1)])
        );
        inject(&mut db, "ene", "turn-0", &[memory(2)]).await?;
        assert_eq!(
            injected(&mut db, "ene", 1..=2).await?,
            HashMap::from([("memory-a".to_owned(), 2)]),
            "a corrected memory replaces the recorded revision"
        );
        assert!(injected(&mut db, "ene", 2..=2).await?.is_empty());
        Ok(())
    }

    /// A turn reads as it happened: the event it answers, then what it did, and
    /// the event is written once however often the turn is attempted.
    #[tokio::test]
    async fn a_turns_event_comes_first_and_is_written_once() -> Result<()> {
        let actor = TestActor::new().await?;
        let mut db = actor.db.acquire().await?;
        let event = Message {
            role: Role::Trigger,
            ..message(0)
        };
        let answer = Message {
            turn_id: event.turn_id.clone(),
            role: Role::Assistant,
            ..message(1)
        };
        for message in [call("turn-0"), answer] {
            append_turn(&mut db, "ene", Some(event.clone()), message).await?;
        }
        drop(db);
        let roles: Vec<String> = column(
            &actor.db,
            "SELECT role FROM conversation_messages ORDER BY position",
        )
        .await?;
        assert_eq!(roles, ["trigger", "action", "assistant"]);
        Ok(())
    }
}
