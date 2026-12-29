//! The host-managed key-value storage every host plugin gets, split into
//! conversation-derived data and settings. A history erasure takes the former
//! and keeps the latter.

use crate::db::{CoreStore, Result, escape_like};
use ene_domain::id::PluginId;
use rusqlite::params;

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
