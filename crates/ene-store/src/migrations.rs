//! The ordered SQL migrations of the core database.
//!
//! Each migration is one file under `migrations/`, applied once in its own
//! `BEGIN IMMEDIATE ... COMMIT` transaction and recorded in `_ene_migrations`,
//! so a database that is opened again only runs what it is still missing.

use crate::db::{Result, other};
use rusqlite::{Connection, TransactionBehavior};

/// One migration: the version it is recorded under, its file name for
/// diagnostics, and its SQL.
struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

/// Every migration, oldest first. A new file is added at the end; an applied
/// one is never edited.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_init",
        sql: include_str!("../migrations/0001_init.sql"),
    },
    Migration {
        version: 2,
        name: "0002_utterance_id",
        sql: include_str!("../migrations/0002_utterance_id.sql"),
    },
    Migration {
        version: 3,
        name: "0003_japanese_fts_and_plugin_index",
        sql: include_str!("../migrations/0003_japanese_fts_and_plugin_index.sql"),
    },
    Migration {
        version: 4,
        name: "0004_turn_order",
        sql: include_str!("../migrations/0004_turn_order.sql"),
    },
    Migration {
        version: 5,
        name: "0005_fts_phrase_and_clients",
        sql: include_str!("../migrations/0005_fts_phrase_and_clients.sql"),
    },
];

/// The table the applied versions are kept in.
const LEDGER: &str = "CREATE TABLE IF NOT EXISTS _ene_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL
) STRICT";

/// The ledger of the earlier `sqlx`-managed migrations, which a database
/// created before this store managed its own schema still carries.
const LEGACY_LEDGER: &str = "_sqlx_migrations";

/// Applies every migration the database does not have yet, oldest first.
pub(crate) fn run(connection: &mut Connection) -> Result<()> {
    connection.execute_batch(LEDGER)?;
    adopt_legacy_ledger(connection)?;
    let applied = applied_versions(connection)?;
    for migration in MIGRATIONS {
        if !applied.contains(&migration.version) {
            apply(connection, migration)?;
        }
    }
    Ok(())
}

/// Takes over the versions the earlier migration ledger recorded, so a
/// database created before this store managed its own schema is migrated once
/// and not again. Versions this store does not know are ignored.
fn adopt_legacy_ledger(connection: &Connection) -> Result<()> {
    if !applied_versions(connection)?.is_empty() || !table_exists(connection, LEGACY_LEDGER)? {
        return Ok(());
    }
    let versions = {
        let mut statement =
            connection.prepare("SELECT version FROM _sqlx_migrations WHERE success = 1")?;
        statement
            .query_map([], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for version in versions {
        if MIGRATIONS.iter().any(|known| known.version == version) {
            connection.execute(
                "INSERT OR IGNORE INTO _ene_migrations (version, applied_at)
                 VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                [version],
            )?;
        }
    }
    Ok(())
}

/// Whether the database has a table of that name.
fn table_exists(connection: &Connection, name: &str) -> Result<bool> {
    let found = connection.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get::<_, i64>(0),
    );
    match found {
        Ok(_) => Ok(true),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The versions this database already has.
fn applied_versions(connection: &Connection) -> Result<Vec<i64>> {
    let mut statement = connection.prepare("SELECT version FROM _ene_migrations")?;
    let versions = statement
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(versions)
}

/// Runs one migration and records it, both inside one transaction.
fn apply(connection: &mut Connection, migration: &Migration) -> Result<()> {
    let outcome = apply_in_transaction(connection, migration);
    if let Err(error) = &outcome {
        tracing::error!(migration = migration.name, %error, "migration failed");
    }
    outcome
}

/// The body of [`apply`], so a failure is logged with its migration name.
fn apply_in_transaction(connection: &mut Connection, migration: &Migration) -> Result<()> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(migration.sql).map_err(|error| {
        other(anyhow::Error::new(error).context(format!("migration {} failed", migration.name)))
    })?;
    tx.execute(
        "INSERT INTO _ene_migrations (version, applied_at)
         VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        [migration.version],
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database carrying the earlier `sqlx` ledger is migrated once more,
    /// from where that ledger left off.
    #[test]
    fn a_legacy_ledger_is_adopted_before_migrating() -> Result<()> {
        let mut connection = Connection::open_in_memory()?;
        legacy_database(&connection)?;
        run(&mut connection)?;
        assert_eq!(applied_versions(&connection)?, vec![1, 2, 3, 4, 5]);
        // The search index now stores column-separated unigrams and bigrams.
        let fts_cols = column_names(&connection, "messages_fts")?;
        assert!(fts_cols.contains(&"unigrams".to_owned()));
        assert!(fts_cols.contains(&"bigrams".to_owned()));
        // The plugin index arrived with the third migration.
        assert!(table_exists(&connection, "plugin_index")?);
        assert!(table_exists(&connection, "plugin_index_fts")?);
        // The turn order arrived with the fourth one.
        assert!(column_names(&connection, "turns")?.contains(&"after_seq".to_owned()));
        // The normalized clients table arrived with the fifth one.
        assert!(table_exists(&connection, "clients")?);
        // Running again applies nothing.
        run(&mut connection)?;
        assert_eq!(applied_versions(&connection)?.len(), 5);
        Ok(())
    }

    /// An inbox row that used to keep a stimulus beside the bytes of its images
    /// is rewritten to the stimulus alone, and a row of another kind is left as
    /// it is.
    #[test]
    fn an_old_inbox_row_keeps_only_its_stimulus() -> Result<()> {
        let mut connection = Connection::open_in_memory()?;
        let stimulus = serde_json::json!({
            "id": "m-1",
            "kind": "user.text",
            "urgency": "interrupt",
            "text": "これ見て",
            "blob_ids": ["b-1"],
        });
        // The old shape: the stimulus and the bytes of every image, as a list.
        let old = serde_json::json!([
            stimulus,
            [{ "media_type": "image/png", "data": [1, 2, 3] }],
        ])
        .to_string();
        legacy_database(&connection)?;
        connection.execute(
            "INSERT INTO inbox (id, companion_id, kind, payload_json, created_at)
             VALUES ('m-1:ene', 'ene', 'stimulus', ?1, '2026-01-01T00:00:00Z'),
                    ('w-1:ene', 'ene', 'work', ?1, '2026-01-01T00:00:00Z'),
                    ('m-2:ene', 'ene', 'stimulus', '[]', '2026-01-01T00:00:00Z'),
                    ('m-3:ene', 'ene', 'stimulus', 'not json', '2026-01-01T00:00:00Z')",
            [&old],
        )?;

        run(&mut connection)?;

        let rewritten = inbox_payload(&connection, "m-1:ene")?;
        let decoded: ene_domain::safety::Stimulus = serde_json::from_str(&rewritten)?;
        assert_eq!(decoded.text.as_deref(), Some("これ見て"));
        assert_eq!(decoded.blob_ids, vec![ene_domain::id::BlobId::from("b-1")]);
        assert!(
            !rewritten.contains("[1,2,3]"),
            "the image bytes are gone: {rewritten}"
        );
        assert_eq!(
            inbox_payload(&connection, "w-1:ene")?,
            old,
            "another kind of row is not touched"
        );
        // A broken row must not keep the host from starting; the loop drops it.
        assert_eq!(inbox_payload(&connection, "m-2:ene")?, "[]");
        assert_eq!(inbox_payload(&connection, "m-3:ene")?, "not json");
        Ok(())
    }

    /// The shape a database has just before the fourth migration: the tables
    /// the earlier ones made, and nothing of that one yet.
    fn legacy_database(connection: &Connection) -> Result<()> {
        connection.execute_batch(
            "CREATE TABLE _sqlx_migrations (
                 version INTEGER PRIMARY KEY,
                 description TEXT NOT NULL,
                 success INTEGER NOT NULL
             );
             INSERT INTO _sqlx_migrations (version, description, success) VALUES
                 (1, 'init', 1), (2, 'utterance_id', 1), (99, 'unknown', 1);
             CREATE TABLE messages_fts (message_id TEXT, text TEXT);
             CREATE TABLE turns (
                 id TEXT PRIMARY KEY,
                 companion_id TEXT NOT NULL,
                 cause_kind TEXT NOT NULL,
                 cause_label TEXT,
                 cause_text TEXT,
                 utterance_id TEXT,
                 client_id TEXT,
                 state TEXT NOT NULL,
                 failure_reason TEXT,
                 started_at TEXT NOT NULL,
                 ended_at TEXT
             ) STRICT;
             CREATE INDEX turns_companion_started ON turns (companion_id, started_at);
             CREATE TABLE turn_steps (
                 turn_id TEXT NOT NULL,
                 position INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 parts_json TEXT NOT NULL,
                 connection_id TEXT,
                 model TEXT,
                 PRIMARY KEY (turn_id, position)
             ) STRICT;
             CREATE TABLE inbox (
                 id TEXT PRIMARY KEY,
                 companion_id TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 payload_json TEXT NOT NULL,
                 ttl_at TEXT,
                 attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
                 next_attempt_at TEXT,
                 created_at TEXT NOT NULL
             ) STRICT;
             CREATE TABLE records (
                 kind TEXT NOT NULL,
                 id TEXT NOT NULL,
                 revision INTEGER NOT NULL CHECK (revision > 0),
                 body_json TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 PRIMARY KEY (kind, id)
             ) STRICT;",
        )?;
        Ok(())
    }

    /// One inbox row's payload, as it is stored now.
    fn inbox_payload(connection: &Connection, id: &str) -> Result<String> {
        Ok(connection.query_row(
            "SELECT payload_json FROM inbox WHERE id = ?1",
            [id],
            |row| row.get::<_, String>(0),
        )?)
    }

    /// A fresh database runs every migration in order.
    #[test]
    fn a_fresh_database_runs_every_migration() -> Result<()> {
        let mut connection = Connection::open_in_memory()?;
        run(&mut connection)?;
        assert_eq!(
            applied_versions(&connection)?,
            MIGRATIONS.iter().map(|m| m.version).collect::<Vec<_>>()
        );
        Ok(())
    }

    /// The columns of one table, through the `table_info` pragma function.
    fn column_names(connection: &Connection, table: &str) -> Result<Vec<String>> {
        let mut statement = connection.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let names = statement
            .query_map([table], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(names)
    }
}
