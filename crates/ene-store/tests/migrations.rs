//! Opening a database: a fresh one runs every migration, and an old one is
//! adopted and upgraded without losing what it holds.

mod support;

use ene_domain::id::CompanionId;
use ene_store::CoreStore;
use rusqlite::Connection;
use support::TestResult;

/// A database created before this store managed its own schema: the earlier
/// ledger records the first two versions, and their own SQL made the tables.
fn legacy_database(connection: &Connection) -> TestResult {
    connection.execute_batch(
        "CREATE TABLE _sqlx_migrations (
             version INTEGER PRIMARY KEY,
             description TEXT NOT NULL,
             success INTEGER NOT NULL
         );
         INSERT INTO _sqlx_migrations (version, description, success) VALUES
             (1, 'init', 1), (2, 'utterance_id', 1), (99, 'unknown', 1);",
    )?;
    for sql in [
        include_str!("../migrations/0001_init.sql"),
        include_str!("../migrations/0002_utterance_id.sql"),
    ] {
        connection.execute_batch(sql)?;
    }
    Ok(())
}

/// The stimulus an old inbox row kept, and the bytes of its images that it kept
/// beside it.
fn old_payload() -> String {
    let stimulus = serde_json::json!({
        "id": "m-1",
        "kind": "user.text",
        "urgency": "interrupt",
        "text": "これ見て",
        "blob_ids": ["b-1"],
    });
    serde_json::json!([
        stimulus,
        [{ "media_type": "image/png", "data": [1, 2, 3] }],
    ])
    .to_string()
}

/// The versions the file records, read with a connection of its own.
fn applied_versions(path: &std::path::Path) -> TestResult<Vec<i64>> {
    let connection = Connection::open(path)?;
    let mut statement =
        connection.prepare("SELECT version FROM _ene_migrations ORDER BY version")?;
    let versions = statement
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(versions)
}

fn table_exists(connection: &Connection, name: &str) -> TestResult<bool> {
    let found = connection.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get::<_, i64>(0),
    );
    Ok(found.is_ok())
}

fn column_exists(connection: &Connection, table: &str, column: &str) -> TestResult<bool> {
    let found = connection.query_row(
        "SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2",
        [table, column],
        |row| row.get::<_, i64>(0),
    );
    Ok(found.is_ok())
}

#[tokio::test]
async fn a_fresh_database_runs_every_migration() -> TestResult {
    let state = tempfile::tempdir()?;
    CoreStore::open(state.path()).await?;
    assert_eq!(
        applied_versions(&state.path().join("ene.sqlite"))?,
        [1, 2, 3, 4, 5, 6]
    );
    Ok(())
}

#[tokio::test]
async fn a_legacy_ledger_is_adopted_and_an_old_inbox_row_still_opens() -> TestResult {
    let state = tempfile::tempdir()?;
    let path = state.path().join("ene.sqlite");
    let connection = Connection::open(&path)?;
    legacy_database(&connection)?;
    connection.execute(
        "INSERT INTO inbox (id, companion_id, kind, payload_json, created_at)
         VALUES ('m-1:ene', 'ene', 'stimulus', ?1, '2026-01-01T00:00:00Z'),
                ('w-1:ene', 'ene', 'work', ?1, '2026-01-01T00:00:00Z'),
                ('m-3:ene', 'ene', 'stimulus', 'not json', '2026-01-01T00:00:01Z')",
        [old_payload()],
    )?;
    // A companion the earlier schema held, which the later migrations keep.
    connection.execute(
        "INSERT INTO companions (id, revision, avatar_sha256, profile_json, voices_json,
             created_at, updated_at)
         VALUES ('ene', 1, NULL, '{\"name\":\"ene\",\"persona\":\"\",\"speech\":\"\"}', '[]', 't', 't')",
        [],
    )?;
    drop(connection);

    // Opening the file adopts the earlier versions and applies the rest.
    let store = CoreStore::open(state.path()).await?;
    let items = store.list_inbox(&CompanionId::from("ene")).await?;
    let stimulus = &items[0].payload_json;
    assert!(
        !stimulus.contains("[1,2,3]"),
        "the image bytes are gone: {stimulus}"
    );
    let decoded: ene_domain::safety::Stimulus = serde_json::from_str(stimulus)?;
    assert_eq!(decoded.text.as_deref(), Some("これ見て"));
    assert_eq!(decoded.blob_ids, vec![ene_domain::id::BlobId::from("b-1")]);
    // Another kind of row is left as it was, a broken one does not stop the host.
    assert_eq!(items[1].payload_json, old_payload());
    assert_eq!(items[2].payload_json, "not json");
    let companion = store.get_companion(&CompanionId::from("ene")).await?;
    assert_eq!(
        companion
            .ok_or("the companion must survive the migrations")?
            .profile
            .name,
        "ene"
    );
    drop(store);

    assert_eq!(applied_versions(&path)?, [1, 2, 3, 4, 5, 6]);
    let connection = Connection::open(&path)?;
    for table in ["plugin_index", "plugin_index_fts", "clients"] {
        assert!(table_exists(&connection, table)?, "{table} arrived");
    }
    for table in ["work_sessions", "work_runs", "interactions"] {
        assert!(!table_exists(&connection, table)?, "{table} was dropped");
    }
    assert!(!column_exists(&connection, "companions", "voices_json")?);
    Ok(())
}

#[tokio::test]
async fn an_unknown_stored_word_is_an_error_not_a_default() -> TestResult {
    let state = tempfile::tempdir()?;
    let path = state.path().join("ene.sqlite");
    let store = CoreStore::open(state.path()).await?;
    support::add_companion(&store, "ene").await?;
    support::say(&store, "hello", &["ene"]).await?;
    store
        .record_usage(&support::usage_row("2026-01-01"))
        .await?;
    drop(store);
    // A stored word a later build does not know, written behind the store.
    let connection = Connection::open(&path)?;
    connection.execute("UPDATE messages SET speaker_kind = 'ghost'", [])?;
    connection.execute("UPDATE model_usage SET modality = 'ghost'", [])?;
    drop(connection);

    let store = CoreStore::open(state.path()).await?;
    assert!(
        store.list_history(None, None, None, 10).await.is_err(),
        "an unknown speaker kind is an error, never a guessed default"
    );
    assert!(
        store.query_usage(None, None).await.is_err(),
        "an unknown modality is an error, never a guessed default"
    );
    Ok(())
}
