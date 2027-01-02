//! The ordered SQL migrations of the core database.
//!
//! Each migration is one file under `migrations/`, applied once in its own
//! `BEGIN IMMEDIATE ... COMMIT` transaction and recorded in `_ene_migrations`, so
//! a database that is opened again only runs what it is still missing.

use crate::db::{Result, other};
use rusqlite::Connection;

/// Every migration, oldest first: its file name and its SQL. A migration's
/// version is its place in the list, so a new file is added at the end and an
/// applied one is never edited.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init", include_str!("../../migrations/0001_init.sql")),
    (
        "0002_utterance_id",
        include_str!("../../migrations/0002_utterance_id.sql"),
    ),
    (
        "0003_japanese_fts_and_plugin_index",
        include_str!("../../migrations/0003_japanese_fts_and_plugin_index.sql"),
    ),
    (
        "0004_turn_order",
        include_str!("../../migrations/0004_turn_order.sql"),
    ),
    (
        "0005_fts_phrase_and_clients",
        include_str!("../../migrations/0005_fts_phrase_and_clients.sql"),
    ),
    (
        "0006_drop_unused",
        include_str!("../../migrations/0006_drop_unused.sql"),
    ),
];

/// The table the applied versions are kept in.
const LEDGER: &str = "CREATE TABLE IF NOT EXISTS _ene_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL
) STRICT";

/// The ledger of the earlier `sqlx`-managed migrations, which a database created
/// before this store managed its own schema still carries.
const LEGACY_LEDGER: &str = "_sqlx_migrations";

/// Applies every migration the database does not have yet, oldest first.
/// Applies every migration the database does not have yet, oldest first.
pub(crate) fn run(connection: &mut Connection) -> Result<()> {
    connection.execute_batch(LEDGER)?;
    adopt_legacy_ledger(connection)?;
    let applied = applied_versions(connection)?;
    for (index, (name, sql)) in MIGRATIONS.iter().enumerate() {
        let version = index as i64 + 1;
        if !applied.contains(&version) {
            apply(connection, version, name, sql)?;
        }
    }
    Ok(())
}

/// Takes over the versions the earlier migration ledger recorded, so a database
/// created before this store managed its own schema is migrated once and not
/// again. Versions this store does not know are ignored.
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
        if version as usize <= MIGRATIONS.len() && version > 0 {
            record(connection, version)?;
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

/// Records one applied migration.
fn record(connection: &Connection, version: i64) -> Result<()> {
    connection.execute(
        "INSERT OR IGNORE INTO _ene_migrations (version, applied_at)
         VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        [version],
    )?;
    Ok(())
}

/// Runs one migration and records it, both inside one transaction, so a failed
/// migration leaves the database at the previous version.
fn apply(connection: &mut Connection, version: i64, name: &str, sql: &str) -> Result<()> {
    crate::db::transaction(connection, |tx| {
        tx.execute_batch(sql).map_err(|error| {
            other(anyhow::Error::new(error).context(format!("migration {name} failed")))
        })?;
        record(tx, version)
    })
}
