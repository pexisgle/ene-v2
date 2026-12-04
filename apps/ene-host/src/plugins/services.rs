//! The host services an installed plugin may call.
//!
//! A plugin never holds a database handle, a credential or a file path: it asks
//! for one named service and the host answers. The runtime refuses a request an
//! entrypoint did not declare in `uses`, so this is the second half of the same
//! gate: every arm here does only what its declaration allows, stores nothing
//! larger than its bound, and returns no value another plugin could read.

use crate::store;
use ene_plugin::{Failure, ServiceRequest};
use ene_plugin_runtime::instance::Services;
use futures_util::future::BoxFuture;
use serde_json::Value;
use sqlx::SqlitePool;
use std::sync::Arc;

/// The longest state key one plugin may use, and the largest value it may store.
const MAX_KEY_CHARS: usize = 128;
const MAX_VALUE_BYTES: usize = 64 * 1024;

/// The most log text one call may write to the host log.
const MAX_LOG_BYTES: usize = 4_096;

/// Where plugin-visible records live, apart from the host's own.
const STATE_KIND: &str = "plugin_state";
const CONFIG_KIND: &str = "plugin_config";

/// The services of one plugin, namespaced by its id.
pub(crate) struct PluginServices {
    plugin_id: String,
    db: SqlitePool,
}

/// The host's own storage failed under a plugin call. The guest only learns
/// the code; the database error stays in the host log.
pub(crate) fn state_unavailable(error: impl std::fmt::Display) -> Failure {
    tracing::warn!(%error, "plugin state unavailable");
    Failure::new("state_unavailable")
}

impl PluginServices {
    pub(crate) fn new(plugin_id: impl Into<String>, db: SqlitePool) -> Arc<Self> {
        Arc::new(Self {
            plugin_id: plugin_id.into(),
            db,
        })
    }

    /// Reads the record at `id`, or `None` when nothing was written there.
    async fn read(&self, kind: &str, id: &str) -> Result<Option<Value>, Failure> {
        let mut db = self.db.acquire().await.map_err(state_unavailable)?;
        store::get(&mut db, kind, id)
            .await
            .map_err(state_unavailable)
    }

    /// Stores `value` under `id`. A value over [`MAX_VALUE_BYTES`] is refused
    /// before it reaches the database, so one key cannot grow without bound.
    async fn write(&self, id: &str, value: &Value) -> Result<(), Failure> {
        let body = serde_json::to_string(value).map_err(|_| Failure::new("invalid_value"))?;
        if body.len() > MAX_VALUE_BYTES {
            return Err(Failure::new("invalid_value"));
        }
        let mut db = self.db.acquire().await.map_err(state_unavailable)?;
        sqlx::query(
            "INSERT INTO records(kind,id,revision,body) VALUES(?,?,1,?)
             ON CONFLICT(kind,id) DO UPDATE SET body=excluded.body,revision=revision+1",
        )
        .bind(STATE_KIND)
        .bind(id)
        .bind(body)
        .execute(&mut *db)
        .await
        .map_err(state_unavailable)?;
        Ok(())
    }

    /// The record id of `key` in this plugin's namespace. Plugin ids are
    /// restricted to lowercase ASCII, digits and `-`, so the first `:` always
    /// ends the namespace and no two plugins can name the same record.
    fn record(&self, key: &str) -> Result<String, Failure> {
        let usable = !key.trim().is_empty()
            && key.chars().count() <= MAX_KEY_CHARS
            && !key.chars().any(char::is_control);
        if !usable {
            return Err(Failure::new("invalid_key"));
        }
        Ok(format!("{}:{key}", self.plugin_id))
    }
}

impl Services for PluginServices {
    fn handle(&self, request: ServiceRequest) -> BoxFuture<'_, Result<Value, Failure>> {
        Box::pin(async move {
            match request {
                // The line is clipped and attributed; no other field of the
                // request, and no stored value, is ever logged.
                ServiceRequest::Log { message } => {
                    tracing::info!(plugin = %self.plugin_id, "{}", crate::model::truncate(&message, MAX_LOG_BYTES));
                    Ok(Value::Null)
                }
                ServiceRequest::Configuration => Ok(self
                    .read(CONFIG_KIND, &self.plugin_id)
                    .await?
                    .unwrap_or_else(|| serde_json::json!({}))),
                ServiceRequest::StateRead { key } => {
                    let record = self.record(&key)?;
                    Ok(self.read(STATE_KIND, &record).await?.unwrap_or(Value::Null))
                }
                ServiceRequest::StateWrite { key, value } => {
                    let record = self.record(&key)?;
                    self.write(&record, &value).await?;
                    Ok(Value::Null)
                }
                // An exchange goes through the broker of the provider the
                // plugin serves, which only a provider entrypoint has.
                ServiceRequest::HttpOpen { .. }
                | ServiceRequest::HttpWait { .. }
                | ServiceRequest::HttpRead { .. }
                | ServiceRequest::HttpClose { .. }
                | ServiceRequest::AudioRead { .. } => Err(Failure::new("undeclared_service")),
                // A host tool is published only with an approval bound to its
                // exact receiver, normalized arguments and device, and a
                // plugin request carries none of them. The `uses: ["tools"]`
                // declaration is where a bound call would start.
                ServiceRequest::Tool { .. } => Err(Failure::new("permission_required")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use serde_json::json;

    /// Two plugins sharing one database, the way two installed packages do.
    async fn installed(
        dir: &std::path::Path,
    ) -> Result<(SqlitePool, Arc<PluginServices>, Arc<PluginServices>)> {
        let db = store::open(dir).await?;
        Ok((
            db.clone(),
            PluginServices::new("demo", db.clone()),
            PluginServices::new("other", db),
        ))
    }

    /// The value a read returned, or the code that refused it.
    async fn read(services: &PluginServices, key: &str) -> std::result::Result<Value, String> {
        services
            .handle(ServiceRequest::StateRead { key: key.into() })
            .await
            .map_err(|failure| failure.code)
    }

    /// The reply to a write, or the code that refused it.
    async fn write(
        services: &PluginServices,
        key: &str,
        value: Value,
    ) -> std::result::Result<Value, String> {
        services
            .handle(ServiceRequest::StateWrite {
                key: key.into(),
                value,
            })
            .await
            .map_err(|failure| failure.code)
    }

    /// The configuration document a plugin reads, or the code that refused it.
    async fn configuration(services: &PluginServices) -> std::result::Result<Value, String> {
        services
            .handle(ServiceRequest::Configuration)
            .await
            .map_err(|failure| failure.code)
    }

    #[tokio::test]
    async fn a_stored_value_round_trips_and_stays_inside_its_plugin() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (db, demo, other) = installed(state.path()).await?;
        assert_eq!(write(&demo, "visits", json!(2)).await, Ok(Value::Null));
        assert_eq!(read(&demo, "visits").await, Ok(json!(2)));
        // Another plugin asking for the same key reads a different record.
        assert_eq!(read(&other, "visits").await, Ok(Value::Null));
        // The documented record id holds it, so nothing else can overwrite it.
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT id FROM records WHERE kind='plugin_state' ORDER BY id")
                .fetch_all(&db)
                .await?;
        assert_eq!(stored, ["demo:visits"]);
        // A second write updates the record instead of adding one.
        assert_eq!(write(&demo, "visits", json!(3)).await, Ok(Value::Null));
        assert_eq!(read(&demo, "visits").await, Ok(json!(3)));
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM records WHERE kind='plugin_state'")
                .fetch_one(&db)
                .await?;
        assert_eq!(count, 1);
        // A log line longer than the clip is accepted, not refused.
        let logged = demo
            .handle(ServiceRequest::Log {
                message: "x".repeat(MAX_LOG_BYTES * 4),
            })
            .await
            .map_err(|failure| failure.code);
        assert_eq!(logged, Ok(Value::Null));
        Ok(())
    }

    #[tokio::test]
    async fn an_unset_configuration_is_empty_and_a_stored_one_is_returned() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (db, demo, _) = installed(state.path()).await?;
        assert_eq!(configuration(&demo).await, Ok(json!({})));
        let mut conn = db.acquire().await?;
        store::put(
            &mut conn,
            CONFIG_KIND,
            "demo",
            0,
            &json!({"mode": "strict"}),
        )
        .await?;
        drop(conn);
        assert_eq!(configuration(&demo).await, Ok(json!({"mode": "strict"})));
        Ok(())
    }

    #[tokio::test]
    async fn a_key_or_a_value_outside_its_bounds_is_refused() -> Result<()> {
        let state = tempfile::tempdir()?;
        let (_, demo, _) = installed(state.path()).await?;
        for key in ["", "   ", "a\nb", &"k".repeat(MAX_KEY_CHARS + 1)] {
            assert_eq!(
                write(&demo, key, json!(1)).await,
                Err("invalid_key".to_owned()),
                "{key:?}"
            );
        }
        assert_eq!(
            write(&demo, "big", json!("x".repeat(MAX_VALUE_BYTES))).await,
            Err("invalid_value".to_owned())
        );
        // A service this surface does not serve is refused, not answered.
        let refused = [
            (
                ServiceRequest::HttpClose { handle: "h".into() },
                "undeclared_service",
            ),
            (
                ServiceRequest::AudioRead { handle: "h".into() },
                "undeclared_service",
            ),
            (
                ServiceRequest::Tool {
                    name: "read".into(),
                    arguments: json!({}),
                },
                "permission_required",
            ),
        ];
        for (request, code) in refused {
            assert_eq!(
                demo.handle(request).await.map_err(|failure| failure.code),
                Err(code.to_owned()),
                "{code}"
            );
        }
        Ok(())
    }
}
