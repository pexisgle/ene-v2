//! The per-day model usage counters. Increments are summed onto one row per
//! day, slot, companion, connection, model and modality, so the store never
//! has to know what a call was for.

use crate::db::{CoreStore, Result, RowExt, db_int, other};
use ene_domain::id::{CompanionId, ConnectionId};
use ene_domain::types::Modality;
use rusqlite::params;

/// One increment of the usage counters, added onto the stored row.
#[derive(Clone, Debug)]
pub struct UsageIncrement {
    /// The day the calls happened, as an ISO date.
    pub day: String,
    /// The slot the calls are counted in.
    pub slot: String,
    /// The companion the calls were for.
    pub companion_id: CompanionId,
    /// The connection the model was reached through.
    pub connection_id: ConnectionId,
    /// The model that was called.
    pub model_id: String,
    /// What kind of call it was.
    pub modality: Modality,
    /// How many calls were made.
    pub calls: u64,
    /// How many calls the host lost count of.
    pub unknown_calls: u64,
    /// Input tokens spent.
    pub input_tokens: u64,
    /// Input tokens served from a cache.
    pub cached_input_tokens: u64,
    /// Output tokens produced.
    pub output_tokens: u64,
    /// Audio seconds produced or consumed.
    pub audio_seconds: f64,
    /// Characters spoken.
    pub tts_characters: u64,
    /// The cost of the calls, when known.
    pub cost_usd: Option<f64>,
    /// Whether the cost is an estimate.
    pub cost_is_estimate: bool,
}

/// One stored usage row.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageRow {
    /// The day the calls happened.
    pub day: String,
    /// The slot the calls are counted in.
    pub slot: String,
    /// The companion the calls were for.
    pub companion_id: CompanionId,
    /// The connection the model was reached through.
    pub connection_id: ConnectionId,
    /// The model that was called.
    pub model_id: String,
    /// What kind of call it was.
    pub modality: Modality,
    /// How many calls were made.
    pub calls: u64,
    /// How many calls the host lost count of.
    pub unknown_calls: u64,
    /// Input tokens spent.
    pub input_tokens: u64,
    /// Input tokens served from a cache.
    pub cached_input_tokens: u64,
    /// Output tokens produced.
    pub output_tokens: u64,
    /// Audio seconds produced or consumed.
    pub audio_seconds: f64,
    /// Characters spoken.
    pub tts_characters: u64,
    /// The cost of the calls, when known.
    pub cost_usd: Option<f64>,
    /// Whether the cost is an estimate.
    pub cost_is_estimate: bool,
}

/// The stored shape of one usage row.
struct UsageRowDb {
    day: String,
    slot: String,
    companion_id: String,
    connection_id: String,
    model_id: String,
    modality: String,
    calls: u64,
    unknown_calls: u64,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    audio_seconds: f64,
    tts_characters: u64,
    cost_usd: Option<f64>,
    cost_is_estimate: bool,
}

impl UsageRowDb {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            day: row.get("day")?,
            slot: row.get("slot")?,
            companion_id: row.get("companion_id")?,
            connection_id: row.get("connection_id")?,
            model_id: row.get("model_id")?,
            modality: row.get("modality")?,
            calls: row.count("calls")?,
            unknown_calls: row.count("unknown_calls")?,
            input_tokens: row.count("input_tokens")?,
            cached_input_tokens: row.count("cached_input_tokens")?,
            output_tokens: row.count("output_tokens")?,
            audio_seconds: row.get("audio_seconds")?,
            tts_characters: row.count("tts_characters")?,
            cost_usd: row.get("cost_usd")?,
            cost_is_estimate: row.get("cost_is_estimate")?,
        })
    }

    fn into_row(self) -> Result<UsageRow> {
        Ok(UsageRow {
            day: self.day,
            slot: self.slot,
            companion_id: CompanionId::from(self.companion_id),
            connection_id: ConnectionId::from(self.connection_id),
            model_id: self.model_id,
            modality: modality_from_db(&self.modality)?,
            calls: self.calls,
            unknown_calls: self.unknown_calls,
            input_tokens: self.input_tokens,
            cached_input_tokens: self.cached_input_tokens,
            output_tokens: self.output_tokens,
            audio_seconds: self.audio_seconds,
            tts_characters: self.tts_characters,
            cost_usd: self.cost_usd,
            cost_is_estimate: self.cost_is_estimate,
        })
    }
}

fn modality_to_db(modality: Modality) -> &'static str {
    match modality {
        Modality::Language => "language",
        Modality::Embedding => "embedding",
        Modality::Stt => "stt",
        Modality::Tts => "tts",
    }
}

fn modality_from_db(value: &str) -> Result<Modality> {
    match value {
        "language" => Ok(Modality::Language),
        "embedding" => Ok(Modality::Embedding),
        "stt" => Ok(Modality::Stt),
        "tts" => Ok(Modality::Tts),
        found => Err(other(anyhow::anyhow!("unknown modality {found:?}"))),
    }
}

impl CoreStore {
    /// Adds one increment onto the counters of its row, creating the row when
    /// it is missing. Costs are summed when both sides know one; an increment
    /// without a cost leaves the stored cost alone, and any estimated side
    /// makes the sum an estimate.
    pub async fn record_usage(&self, inc: &UsageIncrement) -> Result<()> {
        let values = UsageRowWrite::new(inc)?;
        self.write(move |connection| {
            connection.execute(
                "INSERT INTO model_usage (day, slot, companion_id, connection_id, model_id,
                     modality, calls, unknown_calls, input_tokens, cached_input_tokens,
                     output_tokens, audio_seconds, tts_characters, cost_usd, cost_is_estimate)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                 ON CONFLICT (day, slot, companion_id, connection_id, model_id, modality)
                 DO UPDATE SET
                   calls = model_usage.calls + excluded.calls,
                   unknown_calls = model_usage.unknown_calls + excluded.unknown_calls,
                   input_tokens = model_usage.input_tokens + excluded.input_tokens,
                   cached_input_tokens = model_usage.cached_input_tokens
                     + excluded.cached_input_tokens,
                   output_tokens = model_usage.output_tokens + excluded.output_tokens,
                   audio_seconds = model_usage.audio_seconds + excluded.audio_seconds,
                   tts_characters = model_usage.tts_characters + excluded.tts_characters,
                   cost_usd = CASE
                     WHEN excluded.cost_usd IS NULL THEN model_usage.cost_usd
                     WHEN model_usage.cost_usd IS NULL THEN excluded.cost_usd
                     ELSE model_usage.cost_usd + excluded.cost_usd END,
                   cost_is_estimate = CASE
                     WHEN excluded.cost_usd IS NULL THEN model_usage.cost_is_estimate
                     ELSE MAX(model_usage.cost_is_estimate, excluded.cost_is_estimate) END",
                params![
                    values.day.as_str(),
                    values.slot.as_str(),
                    values.companion_id.as_str(),
                    values.connection_id.as_str(),
                    values.model_id.as_str(),
                    values.modality,
                    values.calls,
                    values.unknown_calls,
                    values.input_tokens,
                    values.cached_input_tokens,
                    values.output_tokens,
                    values.audio_seconds,
                    values.tts_characters,
                    values.cost_usd,
                    values.cost_is_estimate,
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Every usage row in the day range, inclusive; unbounded when a bound is
    /// `None`. Oldest day first.
    pub async fn query_usage(
        &self,
        from_day: Option<&str>,
        to_day: Option<&str>,
    ) -> Result<Vec<UsageRow>> {
        let from_day = from_day.map(str::to_owned);
        let to_day = to_day.map(str::to_owned);
        let rows = self
            .read(move |connection| {
                let mut statement = connection.prepare(
                    "SELECT day, slot, companion_id, connection_id, model_id, modality,
                         calls, unknown_calls, input_tokens, cached_input_tokens,
                         output_tokens, audio_seconds, tts_characters, cost_usd,
                         cost_is_estimate
                     FROM model_usage
                     WHERE (?1 IS NULL OR day >= ?1) AND (?2 IS NULL OR day <= ?2)
                     ORDER BY day, slot, companion_id, connection_id, model_id, modality",
                )?;
                let rows = statement
                    .query_map(params![from_day, to_day], UsageRowDb::from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        rows.into_iter().map(UsageRowDb::into_row).collect()
    }
}

/// One increment as the numbers the statement binds: the counters lifted to
/// SQLite's signed integers, and the text kept alive for the call.
struct UsageRowWrite {
    day: String,
    slot: String,
    companion_id: String,
    connection_id: String,
    model_id: String,
    modality: &'static str,
    calls: i64,
    unknown_calls: i64,
    input_tokens: i64,
    cached_input_tokens: i64,
    output_tokens: i64,
    audio_seconds: f64,
    tts_characters: i64,
    cost_usd: Option<f64>,
    cost_is_estimate: bool,
}

impl UsageRowWrite {
    fn new(inc: &UsageIncrement) -> Result<Self> {
        Ok(Self {
            day: inc.day.clone(),
            slot: inc.slot.clone(),
            companion_id: inc.companion_id.as_str().to_owned(),
            connection_id: inc.connection_id.as_str().to_owned(),
            model_id: inc.model_id.clone(),
            modality: modality_to_db(inc.modality),
            calls: db_int(inc.calls, "calls")?,
            unknown_calls: db_int(inc.unknown_calls, "unknown_calls")?,
            input_tokens: db_int(inc.input_tokens, "input_tokens")?,
            cached_input_tokens: db_int(inc.cached_input_tokens, "cached_input_tokens")?,
            output_tokens: db_int(inc.output_tokens, "output_tokens")?,
            audio_seconds: inc.audio_seconds,
            tts_characters: db_int(inc.tts_characters, "tts_characters")?,
            cost_usd: inc.cost_usd,
            cost_is_estimate: inc.cost_is_estimate,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn increment(day: &str, calls: u64, cost_usd: Option<f64>, estimated: bool) -> UsageIncrement {
        UsageIncrement {
            day: day.to_owned(),
            slot: "head".to_owned(),
            companion_id: CompanionId::from("ene"),
            connection_id: ConnectionId::from("openai"),
            model_id: "gpt-4o".to_owned(),
            modality: Modality::Language,
            calls,
            unknown_calls: 0,
            input_tokens: calls * 10,
            cached_input_tokens: 0,
            output_tokens: calls * 5,
            audio_seconds: 0.0,
            tts_characters: 0,
            cost_usd,
            cost_is_estimate: estimated,
        }
    }

    #[tokio::test]
    async fn increments_sum_onto_one_row() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        store
            .record_usage(&increment("2026-01-01", 2, Some(0.02), false))
            .await?;
        store
            .record_usage(&increment("2026-01-01", 3, Some(0.03), true))
            .await?;
        store
            .record_usage(&increment("2026-01-02", 1, None, false))
            .await?;
        let rows = store.query_usage(None, None).await?;
        assert_eq!(rows.len(), 2);
        let first = &rows[0];
        assert_eq!(first.day, "2026-01-01");
        assert_eq!(first.calls, 5);
        assert_eq!(first.input_tokens, 50);
        assert_eq!(first.output_tokens, 25);
        assert_eq!(first.cost_usd, Some(0.05));
        // One estimated side makes the sum an estimate.
        assert!(first.cost_is_estimate);
        // An increment without a cost leaves the stored cost alone.
        assert_eq!(rows[1].cost_usd, None);
        assert!(!rows[1].cost_is_estimate);
        Ok(())
    }

    #[tokio::test]
    async fn the_day_range_filters_inclusively() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        for day in ["2026-01-01", "2026-01-02", "2026-01-03"] {
            store.record_usage(&increment(day, 1, None, false)).await?;
        }
        assert_eq!(store.query_usage(None, None).await?.len(), 3);
        assert_eq!(
            store
                .query_usage(Some("2026-01-02"), Some("2026-01-03"))
                .await?
                .len(),
            2
        );
        assert_eq!(store.query_usage(Some("2026-01-04"), None).await?.len(), 0);
        Ok(())
    }
}
