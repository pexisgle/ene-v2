//! The host-managed key-value storage every host plugin gets, split into
//! conversation-derived data and settings. A history erasure takes the former
//! and keeps the latter.

use crate::db::{CoreStore, Result, escape_like, optional_query};
use ene_domain::id::PluginId;
use rusqlite::params;
use serde_json::Value;

/// The data class of plugin data derived from conversations: erased by a
/// history erasure.
pub const DATA_CLASS_CONVERSATION: &str = "conversation";
/// The data class of plugin settings: kept across a history erasure.
pub const DATA_CLASS_SETTINGS: &str = "settings";

/// One stored plugin value.
#[derive(Clone, Debug, PartialEq)]
pub struct KvEntry {
    /// The plugin the value belongs to.
    pub plugin_id: PluginId,
    /// The key the value is stored under.
    pub key: String,
    /// `conversation` or `settings`.
    pub data_class: String,
    /// The value, as stored JSON.
    pub value_json: String,
    /// When the value was last written.
    pub updated_at: String,
}

/// Every column of one key-value row.
const KV_COLUMNS: &str = "plugin_id, key, data_class, value_json, updated_at";

/// One key-value row.
fn entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<KvEntry> {
    Ok(KvEntry {
        plugin_id: PluginId::from(row.get::<_, String>("plugin_id")?),
        key: row.get("key")?,
        data_class: row.get("data_class")?,
        value_json: row.get("value_json")?,
        updated_at: row.get("updated_at")?,
    })
}

/// The statement one key is written with.
const KV_WRITE: &str = "INSERT INTO plugin_kv (plugin_id, key, data_class, value_json, updated_at)
     VALUES (?1, ?2, ?3, ?4, ?5)
     ON CONFLICT (plugin_id, key) DO UPDATE SET
       data_class = excluded.data_class,
       value_json = excluded.value_json,
       updated_at = excluded.updated_at";

impl CoreStore {
    /// The value stored under `key` for `plugin_id`, when present.
    pub async fn kv_get(&self, plugin_id: &PluginId, key: &str) -> Result<Option<KvEntry>> {
        let plugin = plugin_id.clone();
        let key = key.to_owned();
        self.read(move |connection| {
            optional_query(
                connection,
                &format!("SELECT {KV_COLUMNS} FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2"),
                params![plugin.as_str(), key],
                entry_from_row,
            )
        })
        .await
    }

    /// Stores `value_json` under `key`, tagged with its `data_class`.
    pub async fn kv_set(
        &self,
        plugin_id: &PluginId,
        key: &str,
        data_class: &str,
        value_json: &str,
        now: &str,
    ) -> Result<()> {
        let plugin = plugin_id.clone();
        let key = key.to_owned();
        let data_class = data_class.to_owned();
        let value_json = value_json.to_owned();
        let now = now.to_owned();
        self.write(move |connection| {
            connection.execute(
                KV_WRITE,
                params![plugin.as_str(), key, data_class, value_json, now],
            )?;
            Ok(())
        })
        .await
    }

    /// Forgets one key; forgetting a missing key succeeds.
    pub async fn kv_delete(&self, plugin_id: &PluginId, key: &str) -> Result<()> {
        let plugin = plugin_id.clone();
        let key = key.to_owned();
        self.write(move |connection| {
            connection.execute(
                "DELETE FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2",
                params![plugin.as_str(), key],
            )?;
            Ok(())
        })
        .await
    }

    /// Writes or deletes one key only when it still holds the value
    /// `expected_json` names, and answers whether it applied.
    ///
    /// The read and the write are one `BEGIN IMMEDIATE` transaction on the
    /// writer, so two writers that compared against the same value cannot both
    /// win. The values are compared as parsed JSON, never as strings, so two
    /// spellings of the same value still match. `expected_json: None` means the key
    /// is absent, and `new: None` deletes it.
    pub async fn kv_compare_and_set(
        &self,
        plugin_id: &PluginId,
        key: &str,
        expected_json: Option<&str>,
        new: Option<(&str, &str)>,
        now: &str,
    ) -> Result<bool> {
        let plugin = plugin_id.clone();
        let key = key.to_owned();
        let expected = expected_json.map(parse_value).transpose()?;
        let new =
            new.map(|(data_class, value_json)| (data_class.to_owned(), value_json.to_owned()));
        let now = now.to_owned();
        self.write_tx(move |tx| {
            let stored = optional_query(
                tx,
                "SELECT value_json FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2",
                params![plugin.as_str(), key],
                |row| row.get::<_, String>(0),
            )?;
            if !matches_expected(stored.as_deref(), expected.as_ref())? {
                // A refused comparison writes nothing, so the turn leaves the
                // key as it found it.
                return Ok(false);
            }
            match new {
                Some((data_class, value_json)) => {
                    tx.execute(
                        KV_WRITE,
                        params![plugin.as_str(), key, data_class, value_json, now],
                    )?;
                }
                None => {
                    tx.execute(
                        "DELETE FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2",
                        params![plugin.as_str(), key],
                    )?;
                }
            }
            Ok(true)
        })
        .await
    }

    /// Every key of `plugin_id` starting with `prefix` (all of them when `None`),
    /// in key order.
    pub async fn kv_list(
        &self,
        plugin_id: &PluginId,
        prefix: Option<&str>,
    ) -> Result<Vec<KvEntry>> {
        let plugin = plugin_id.clone();
        let pattern = prefix.map(|prefix| format!("{}%", escape_like(prefix)));
        self.read(move |connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {KV_COLUMNS} FROM plugin_kv
                 WHERE plugin_id = ?1 AND (?2 IS NULL OR key LIKE ?2 ESCAPE '\\')
                 ORDER BY key"
            ))?;
            let rows = statement
                .query_map(params![plugin.as_str(), pattern], entry_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    /// Erases a plugin's KV rows and returns how many were erased. With
    /// `conversation_only`, only `conversation`-class rows go and settings are
    /// kept.
    pub async fn erase_plugin_kv(
        &self,
        plugin_id: &PluginId,
        conversation_only: bool,
    ) -> Result<u64> {
        let plugin = plugin_id.clone();
        self.write(move |connection| {
            let erased = if conversation_only {
                connection.execute(
                    "DELETE FROM plugin_kv WHERE plugin_id = ?1 AND data_class = ?2",
                    params![plugin.as_str(), DATA_CLASS_CONVERSATION],
                )?
            } else {
                connection.execute(
                    "DELETE FROM plugin_kv WHERE plugin_id = ?1",
                    params![plugin.as_str()],
                )?
            };
            Ok(erased as u64)
        })
        .await
    }
}

/// One stored value read back as JSON, so a comparison never depends on how a
/// writer happened to spell it.
fn parse_value(json: &str) -> Result<Value> {
    Ok(serde_json::from_str(json)?)
}

/// Whether one stored value is the one the caller compared against, having read
/// it as JSON. `expected: None` means the key must be absent.
fn matches_expected(stored: Option<&str>, expected: Option<&Value>) -> Result<bool> {
    match (stored, expected) {
        (None, None) => Ok(true),
        (Some(_), None) | (None, Some(_)) => Ok(false),
        (Some(stored), Some(expected)) => Ok(&parse_value(stored)? == expected),
    }
}
