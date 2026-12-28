//! The host-managed key-value storage every host plugin gets, split into
//! conversation-derived data and settings. A history erasure takes the former
//! and keeps the latter.

use crate::db::{CoreStore, Result, escape_like};
use ene_domain::id::PluginId;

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

#[derive(sqlx::FromRow)]
struct KvRow {
    plugin_id: String,
    key: String,
    data_class: String,
    value_json: String,
    updated_at: String,
}

impl KvRow {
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
        let row =
            sqlx::query_as::<_, KvRow>("SELECT * FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2")
                .bind(plugin_id.as_str())
                .bind(key)
                .fetch_optional(&self.pool)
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
        sqlx::query(
            "INSERT INTO plugin_kv (plugin_id, key, data_class, value_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (plugin_id, key) DO UPDATE SET
               data_class = excluded.data_class,
               value_json = excluded.value_json,
               updated_at = excluded.updated_at",
        )
        .bind(plugin_id.as_str())
        .bind(key)
        .bind(data_class)
        .bind(value_json)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Forgets one key; forgetting a missing key succeeds.
    pub async fn kv_delete(&self, plugin_id: &PluginId, key: &str) -> Result<()> {
        sqlx::query("DELETE FROM plugin_kv WHERE plugin_id = ?1 AND key = ?2")
            .bind(plugin_id.as_str())
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Every key of `plugin_id` starting with `prefix` (all of them when
    /// `None`), in key order.
    pub async fn kv_list(
        &self,
        plugin_id: &PluginId,
        prefix: Option<&str>,
    ) -> Result<Vec<KvEntry>> {
        let pattern = prefix.map(|prefix| format!("{}%", escape_like(prefix)));
        let rows = sqlx::query_as::<_, KvRow>(
            "SELECT * FROM plugin_kv
             WHERE plugin_id = ?1 AND (?2 IS NULL OR key LIKE ?2 ESCAPE '\\')
             ORDER BY key",
        )
        .bind(plugin_id.as_str())
        .bind(&pattern)
        .fetch_all(&self.pool)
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
        let erased = if conversation_only {
            sqlx::query("DELETE FROM plugin_kv WHERE plugin_id = ?1 AND data_class = ?2")
                .bind(plugin_id.as_str())
                .bind(DATA_CLASS_CONVERSATION)
                .execute(&self.pool)
                .await?
        } else {
            sqlx::query("DELETE FROM plugin_kv WHERE plugin_id = ?1")
                .bind(plugin_id.as_str())
                .execute(&self.pool)
                .await?
        };
        Ok(erased.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            .ok_or_else(|| crate::db::other(anyhow::anyhow!("entry missing")))?;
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
