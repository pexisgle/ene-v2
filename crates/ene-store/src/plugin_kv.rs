//! The host-managed key-value storage every host plugin gets, split into
//! conversation-derived data and settings. A history erasure takes the former
//! and keeps the latter.

use crate::db::{CoreStore, Result, escape_like, optional_query};
use ene_domain::id::PluginId;
use rusqlite::{TransactionBehavior, params};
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

/// The stored shape of one key-value row.
struct KvRow {
    plugin_id: String,
    key: String,
    data_class: String,
    value_json: String,
    updated_at: String,
}

impl KvRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            plugin_id: row.get("plugin_id")?,
            key: row.get("key")?,
            data_class: row.get("data_class")?,
            value_json: row.get("value_json")?,
            updated_at: row.get("updated_at")?,
        })
    }

    fn into_entry(self) -> KvEntry {
        KvEntry {
            plugin_id: PluginId::from(self.plugin_id),
            key: self.key,
            data_class: self.data_class,
            value_json: self.value_json,
            updated_at: self.updated_at,
        }
    }
}

impl CoreStore {
    /// The value stored under `key` for `plugin_id`, when present.
    pub async fn kv_get(&self, plugin_id: &PluginId, key: &str) -> Result<Option<KvEntry>> {
        let plugin = plugin_id.clone();
        let key = key.to_owned();
        let row = self
            .read(move |connection| {
                crate::db::optional_query(
                    connection,
                    "SELECT plugin_id, key, data_class, value_json, updated_at
                     FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2",
                    params![plugin.as_str(), key],
                    KvRow::from_row,
                )
            })
            .await?;
        Ok(row.map(KvRow::into_entry))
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
                "INSERT INTO plugin_kv (plugin_id, key, data_class, value_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (plugin_id, key) DO UPDATE SET
                   data_class = excluded.data_class,
                   value_json = excluded.value_json,
                   updated_at = excluded.updated_at",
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
    /// spellings of the same value still match. `expected_json: None` means the
    /// key is absent, and `new: None` deletes it.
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
        self.write(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let stored = optional_query(
                &transaction,
                "SELECT value_json FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2",
                params![plugin.as_str(), key],
                |row| row.get::<_, String>(0),
            )?;
            // Dropping the transaction without committing rolls the read back,
            // which is what a comparison that did not hold must do.
            if !matches_expected(stored.as_deref(), expected.as_ref())? {
                return Ok(false);
            }
            match new {
                Some((data_class, value_json)) => {
                    transaction.execute(
                        "INSERT INTO plugin_kv (plugin_id, key, data_class, value_json, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT (plugin_id, key) DO UPDATE SET
                           data_class = excluded.data_class,
                           value_json = excluded.value_json,
                           updated_at = excluded.updated_at",
                        params![plugin.as_str(), key, data_class, value_json, now],
                    )?;
                }
                None => {
                    transaction.execute(
                        "DELETE FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2",
                        params![plugin.as_str(), key],
                    )?;
                }
            }
            transaction.commit()?;
            Ok(true)
        })
        .await
    }

    /// Every key of `plugin_id` starting with `prefix` (all of them when
    /// `None`), in key order.
    pub async fn kv_list(
        &self,
        plugin_id: &PluginId,
        prefix: Option<&str>,
    ) -> Result<Vec<KvEntry>> {
        let plugin = plugin_id.clone();
        let pattern = prefix.map(|prefix| format!("{}%", escape_like(prefix)));
        let rows = self
            .read(move |connection| {
                let mut statement = connection.prepare(
                    "SELECT plugin_id, key, data_class, value_json, updated_at
                     FROM plugin_kv
                     WHERE plugin_id = ?1 AND (?2 IS NULL OR key LIKE ?2 ESCAPE '\\')
                     ORDER BY key",
                )?;
                let rows = statement
                    .query_map(params![plugin.as_str(), pattern], KvRow::from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        Ok(rows.into_iter().map(KvRow::into_entry).collect())
    }

    /// Erases a plugin's KV rows and returns how many were erased. With
    /// `conversation_only`, only `conversation`-class rows go and settings
    /// are kept.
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

/// Whether one stored value is the one the caller compared against, having
/// read it as JSON. `expected: None` means the key must be absent.
fn matches_expected(stored: Option<&str>, expected: Option<&Value>) -> Result<bool> {
    match (stored, expected) {
        (None, None) => Ok(true),
        (Some(_), None) | (None, Some(_)) => Ok(false),
        (Some(stored), Some(expected)) => Ok(&parse_value(stored)? == expected),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::other;

    const NOW: &str = "2026-01-01T00:00:00Z";

    #[tokio::test]
    async fn values_roundtrip_and_list_by_prefix() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let plugin = PluginId::from("ene.memory");
        store
            .kv_set(
                &plugin,
                "mind/current",
                DATA_CLASS_CONVERSATION,
                "\"calm\"",
                NOW,
            )
            .await?;
        store
            .kv_set(&plugin, "mind/growth", DATA_CLASS_CONVERSATION, "{}", NOW)
            .await?;
        store
            .kv_set(&plugin, "settings/volume", DATA_CLASS_SETTINGS, "3", NOW)
            .await?;
        let entry = store
            .kv_get(&plugin, "mind/current")
            .await?
            .ok_or_else(|| other(anyhow::anyhow!("entry missing")))?;
        assert_eq!(entry.value_json, "\"calm\"");
        assert_eq!(entry.data_class, DATA_CLASS_CONVERSATION);
        assert_eq!(store.kv_list(&plugin, None).await?.len(), 3);
        let mind = store.kv_list(&plugin, Some("mind/")).await?;
        assert_eq!(mind.len(), 2);
        assert_eq!(mind[0].key, "mind/current");
        // A prefix with a LIKE wildcard matches literally.
        store
            .kv_set(&plugin, "100%|done", DATA_CLASS_SETTINGS, "1", NOW)
            .await?;
        assert_eq!(store.kv_list(&plugin, Some("100%")).await?.len(), 1);
        // Plugins are isolated from each other.
        assert_eq!(
            store
                .kv_list(&PluginId::from("ene.other"), None)
                .await?
                .len(),
            0
        );
        store.kv_delete(&plugin, "mind/current").await?;
        store.kv_delete(&plugin, "mind/current").await?;
        assert!(store.kv_get(&plugin, "mind/current").await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_compare_and_set_applies_only_when_the_value_still_holds() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let plugin = PluginId::from("ene.memory");

        // Absent: the write applies when the key is expected to be absent.
        assert!(
            store
                .kv_compare_and_set(
                    &plugin,
                    "mind",
                    None,
                    Some(("settings", "{\"mood\":1}")),
                    NOW
                )
                .await?,
            "an absent key matches an absent expectation"
        );
        assert_eq!(
            store
                .kv_get(&plugin, "mind")
                .await?
                .map(|entry| entry.value_json),
            Some("{\"mood\":1}".to_owned())
        );
        assert_eq!(
            store
                .kv_get(&plugin, "mind")
                .await?
                .map(|entry| entry.data_class),
            Some(DATA_CLASS_SETTINGS.to_owned()),
            "the data class the caller named is the one stored"
        );

        // Present: a different value loses and writes nothing.
        assert!(
            !store
                .kv_compare_and_set(
                    &plugin,
                    "mind",
                    Some("{\"mood\":2}"),
                    Some(("settings", "{\"mood\":3}")),
                    NOW
                )
                .await?,
            "a mismatch applies nothing"
        );
        assert_eq!(
            store
                .kv_get(&plugin, "mind")
                .await?
                .map(|entry| entry.value_json),
            Some("{\"mood\":1}".to_owned())
        );

        // The same value, spelled another way, still matches: the comparison
        // is over parsed JSON, never over the stored text.
        assert!(
            store
                .kv_compare_and_set(
                    &plugin,
                    "mind",
                    Some("{ \"mood\" : 1 }"),
                    Some(("conversation", "{\"mood\":9}")),
                    NOW
                )
                .await?,
            "a differently spelled equal value still matches"
        );
        assert_eq!(
            store
                .kv_get(&plugin, "mind")
                .await?
                .map(|entry| entry.value_json),
            Some("{\"mood\":9}".to_owned())
        );

        // Deleting needs the same comparison, and forgetting it twice fails
        // the second time because the key is then absent.
        assert!(
            store
                .kv_compare_and_set(&plugin, "mind", Some("{\"mood\":9}"), None, NOW)
                .await?,
            "a matched delete applies"
        );
        assert!(store.kv_get(&plugin, "mind").await?.is_none());
        assert!(
            !store
                .kv_compare_and_set(&plugin, "mind", Some("{\"mood\":9}"), None, NOW)
                .await?,
            "a delete of a key that is already gone changes nothing"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_writers_of_one_key_answer_exactly_one_winner() -> Result<()> {
        let state = tempfile::tempdir().map_err(|error| other(anyhow::Error::new(error)))?;
        let store = CoreStore::open(state.path()).await?;
        let plugin = PluginId::from("ene.memory");

        // Both compare against the absent key, so only one may create it.
        let first = store.clone();
        let second = store.clone();
        let left = plugin.clone();
        let right = plugin.clone();
        let (left, right) = tokio::join!(
            first.kv_compare_and_set(&left, "mind", None, Some(("settings", "\"left\"")), NOW),
            second.kv_compare_and_set(&right, "mind", None, Some(("settings", "\"right\"")), NOW)
        );
        let winners = [left?, right?]
            .into_iter()
            .filter(|applied| *applied)
            .count();
        assert_eq!(winners, 1, "exactly one writer created the key");

        // The stored value is the winner's, so a third writer that compared
        // against the absent key still loses.
        assert!(
            !store
                .kv_compare_and_set(&plugin, "mind", None, Some(("settings", "\"third\"")), NOW)
                .await?,
            "the key exists now, so an absent expectation no longer holds"
        );
        let stored = store
            .kv_get(&plugin, "mind")
            .await?
            .map_or_else(|| "nothing was stored".to_owned(), |entry| entry.value_json);
        assert!(
            stored == "\"left\"" || stored == "\"right\"",
            "the stored value is one of the two winners': {stored}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn erasing_conversation_data_keeps_settings() -> Result<()> {
        let store = CoreStore::open_in_memory().await?;
        let plugin = PluginId::from("ene.memory");
        store
            .kv_set(&plugin, "mind", DATA_CLASS_CONVERSATION, "{}", NOW)
            .await?;
        store
            .kv_set(&plugin, "volume", DATA_CLASS_SETTINGS, "3", NOW)
            .await?;
        assert_eq!(store.erase_plugin_kv(&plugin, true).await?, 1);
        assert!(store.kv_get(&plugin, "mind").await?.is_none());
        assert!(store.kv_get(&plugin, "volume").await?.is_some());
        assert_eq!(store.erase_plugin_kv(&plugin, false).await?, 1);
        assert_eq!(store.kv_list(&plugin, None).await?.len(), 0);
        Ok(())
    }
}
