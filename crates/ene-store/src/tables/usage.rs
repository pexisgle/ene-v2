//! The per-day model usage counters. Increments are summed onto one row per
//! day, slot, companion, connection, model and modality, so the store never has
//! to know what a call was for.

use crate::db::{CoreStore, EnumWords, Result, RowExt, db_int, enum_column, enum_word};
use ene_domain::id::{CompanionId, ConnectionId};
use ene_domain::types::Modality;
use rusqlite::params;

/// How a modality is stored, which is also how it is read back.
const MODALITIES: EnumWords<Modality> = &[
    ("language", Modality::Language),
    ("embedding", Modality::Embedding),
    ("stt", Modality::Stt),
    ("tts", Modality::Tts),
];

/// One usage row: the counters one increment adds onto the stored ones.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageRow {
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

/// Every column of one usage row.
const USAGE_COLUMNS: &str = "day, slot, companion_id, connection_id, model_id, modality,
    calls, unknown_calls, input_tokens, cached_input_tokens, output_tokens, audio_seconds,
    tts_characters, cost_usd, cost_is_estimate";

/// One usage row.
fn usage_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<UsageRow> {
    Ok(UsageRow {
        day: row.get("day")?,
        slot: row.get("slot")?,
        companion_id: CompanionId::from(row.get::<_, String>("companion_id")?),
        connection_id: ConnectionId::from(row.get::<_, String>("connection_id")?),
        model_id: row.get("model_id")?,
        modality: enum_column(row, "modality", "modality", MODALITIES)?,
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

impl CoreStore {
    /// Adds one increment onto the counters of its row, creating the row when it
    /// is missing. Costs are summed when both sides know one; an increment
    /// without a cost leaves the stored cost alone, and any estimated side makes
    /// the sum an estimate.
    pub async fn record_usage(&self, row: &UsageRow) -> Result<()> {
        let row = row.clone();
        let modality = enum_word("modality", MODALITIES, &row.modality)?;
        let calls = db_int(row.calls, "calls")?;
        let unknown_calls = db_int(row.unknown_calls, "unknown_calls")?;
        let input_tokens = db_int(row.input_tokens, "input_tokens")?;
        let cached_input_tokens = db_int(row.cached_input_tokens, "cached_input_tokens")?;
        let output_tokens = db_int(row.output_tokens, "output_tokens")?;
        let tts_characters = db_int(row.tts_characters, "tts_characters")?;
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
                    row.day.as_str(),
                    row.slot.as_str(),
                    row.companion_id.as_str(),
                    row.connection_id.as_str(),
                    row.model_id.as_str(),
                    modality,
                    calls,
                    unknown_calls,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    row.audio_seconds,
                    tts_characters,
                    row.cost_usd,
                    row.cost_is_estimate,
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
        self.read(move |connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {USAGE_COLUMNS} FROM model_usage
                 WHERE (?1 IS NULL OR day >= ?1) AND (?2 IS NULL OR day <= ?2)
                 ORDER BY day, slot, companion_id, connection_id, model_id, modality"
            ))?;
            let rows = statement
                .query_map(params![from_day, to_day], usage_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }
}
