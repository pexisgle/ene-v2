//! Opening the database, the store's error type, the online backup, and the
//! physical erasure flush.
//!
//! A file-backed store holds one writer connection, every write inside a
//! `BEGIN IMMEDIATE` transaction, and a small pool of read-only reader
//! connections. In WAL mode the writer never waits for a reader and readers
//! never wait for each other. An in-memory store keeps one connection for
//! both, since every further connection would see a different database.

pub(crate) mod japanese;
mod migrations;

use crate::plugin::index::VectorCache;
use crate::tables::timeline;
use ene_domain::id::PluginId;
use parking_lot::Mutex;
use rusqlite::backup::Backup;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, Type, ValueRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// The file name of the core database inside the state directory.
const DATABASE_FILE: &str = "ene.sqlite";

/// How many read-only connections serve concurrent reads.
const READER_CONNECTIONS: usize = 4;

/// How often an erasure checkpoint is retried before the store reports it.
const ERASURE_ATTEMPTS: u32 = 5;

/// How long a connection waits for a lock held by another process.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);

/// How many pages one backup step copies before it pauses.
const BACKUP_PAGES_PER_STEP: i32 = 128;

/// How long one backup step pauses, so the host keeps answering queries.
const BACKUP_PAUSE: Duration = Duration::from_millis(5);

/// The flags of a reader connection: read-only, and never shared between
/// threads without the caller's own lock.
const READER_FLAGS: OpenFlags =
    OpenFlags::SQLITE_OPEN_READ_ONLY.union(OpenFlags::SQLITE_OPEN_NO_MUTEX);

/// One failure of the store: an optimistic lock that moved, a row that must
/// exist, or an unexpected lower-level error, already translated at this
/// boundary so no rusqlite type leaks into the kernel.
#[derive(Debug)]
pub enum StoreError {
    /// A write based on `expected` met a different stored revision.
    RevisionMismatch {
        /// The revision the writer based its change on.
        expected: u64,
        /// The revision actually stored, or `None` when the row is gone.
        actual: Option<u64>,
    },
    /// The settings file on disk changed outside this host process since it was
    /// last read or written.
    ExternalConflict(String),
    /// A row that must exist does not.
    NotFound(String),
    /// Any other failure.
    Other(anyhow::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RevisionMismatch { expected, actual } => match actual {
                Some(actual) => {
                    write!(f, "revision mismatch: based on {expected}, stored {actual}")
                }
                None => write!(f, "revision mismatch: based on {expected}, row is gone"),
            },
            Self::ExternalConflict(detail) => write!(f, "external settings conflict: {detail}"),
            Self::NotFound(what) => write!(f, "not found: {what}"),
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Other(error.into())
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Other(error.into())
    }
}

impl From<anyhow::Error> for StoreError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

/// The result of one store operation.
pub type Result<T> = std::result::Result<T, StoreError>;

/// Wraps any lower-level error as [`StoreError::Other`].
pub(crate) fn other(error: impl Into<anyhow::Error>) -> StoreError {
    StoreError::Other(error.into())
}

/// The database integer for a counter or revision, which must fit an i64.
pub(crate) fn db_int(value: u64, what: &str) -> Result<i64> {
    i64::try_from(value).map_err(|_| {
        other(anyhow::anyhow!(
            "{what} {value} does not fit a SQLite integer"
        ))
    })
}

/// A stored count or revision, which SQLite keeps signed and this crate keeps
/// unsigned. Reading a negative value as a count is an error, never a wrap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DbCount(pub(crate) u64);

impl FromSql for DbCount {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let raw = i64::column_result(value)?;
        u64::try_from(raw)
            .map(Self)
            .map_err(|_| FromSqlError::OutOfRange(raw))
    }
}

/// `?N, ?N+1, ...` with one numbered placeholder per item, for `IN` lists
/// built at runtime.
pub(crate) fn placeholders_from(start: usize, count: usize) -> String {
    (start..start + count)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Escapes the `LIKE` wildcards in `value` so it matches literally.
pub(crate) fn escape_like(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Wraps a failed background task as a store failure.
fn join_error(error: tokio::task::JoinError) -> StoreError {
    other(anyhow::Error::new(error).context("the database worker stopped"))
}

/// The core database: one writer connection, a pool of readers when it is
/// file-backed, and the cached embeddings over `plugin_index`.
#[derive(Clone)]
pub struct CoreStore {
    inner: Arc<Inner>,
}

/// Everything the clones of one [`CoreStore`] share.
struct Inner {
    /// The one connection that writes; every write is a `BEGIN IMMEDIATE`
    /// transaction on it, so two writers never wait on each other.
    writer: Mutex<Connection>,
    /// The read-only connections, `None` for an in-memory database, whose one
    /// connection serves reads too.
    readers: Option<Arc<Readers>>,
    /// The directory the database file lives in, when it is file-backed.
    state_dir: Option<PathBuf>,
    /// The embeddings of `plugin_index`, loaded on their first vector search.
    vectors: VectorCache,
}

impl fmt::Debug for CoreStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreStore")
            .field("state_dir", &self.inner.state_dir)
            .field("pooled_readers", &self.inner.readers.is_some())
            .finish()
    }
}

/// The pool of read-only connections: as many idle connections as permits, so
/// a reader always takes one without waiting for a slot it may not need.
struct Readers {
    idle: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
}

impl Readers {
    /// Opens `count` read-only connections to the database at `path`.
    fn open(path: &Path, count: usize) -> Result<Self> {
        let mut idle = Vec::with_capacity(count);
        for _ in 0..count {
            let connection = Connection::open_with_flags(path, READER_FLAGS)?;
            configure_reader(&connection)?;
            idle.push(connection);
        }
        Ok(Self {
            idle: Mutex::new(idle),
            permits: Arc::new(Semaphore::new(count)),
        })
    }

    /// Takes the one connection the caller holds a permit for.
    fn take(&self) -> Result<Connection> {
        self.idle
            .lock()
            .pop()
            .ok_or_else(|| other(anyhow::anyhow!("no reader connection is idle")))
    }

    /// Returns a connection after its query ran.
    fn put(&self, connection: Connection) {
        self.idle.lock().push(connection);
    }
}

impl CoreStore {
    /// Opens (creating when missing) the database in `state_dir` and runs the
    /// migrations.
    pub async fn open(state_dir: &Path) -> Result<Self> {
        let dir = state_dir.to_owned();
        let inner = tokio::task::spawn_blocking(move || open_file(&dir))
            .await
            .map_err(join_error)??;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// A private in-memory database with the same schema and pragmas, for fast
    /// tests.
    pub async fn open_in_memory() -> Result<Self> {
        let inner = tokio::task::spawn_blocking(open_memory)
            .await
            .map_err(join_error)??;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Runs one read job on a reader connection, off the async worker threads.
    ///
    /// An in-memory database reads over its one writer connection instead.
    pub(crate) async fn read<T, F>(&self, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let Some(readers) = self.inner.readers.as_ref().map(Arc::clone) else {
            let inner = Arc::clone(&self.inner);
            return tokio::task::spawn_blocking(move || {
                let mut connection = inner.writer.lock();
                job(&mut connection)
            })
            .await
            .map_err(join_error)?;
        };
        // The permit holds one reader reserved for this job until it ends, so
        // a burst of reads queues here and not on a missing connection.
        let _permit = Arc::clone(&readers.permits)
            .acquire_owned()
            .await
            .map_err(|error| other(anyhow::Error::new(error)))?;
        tokio::task::spawn_blocking(move || {
            let mut connection = readers.take()?;
            let outcome = job(&mut connection);
            readers.put(connection);
            outcome
        })
        .await
        .map_err(join_error)?
    }

    /// Runs one write job on the writer connection, off the async worker
    /// threads.
    pub(crate) async fn write<T, F>(&self, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let mut connection = inner.writer.lock();
            job(&mut connection)
        })
        .await
        .map_err(join_error)?
    }

    /// Runs one write job as a single `BEGIN IMMEDIATE` transaction: a job that
    /// fails leaves the database as it was.
    pub(crate) async fn write_tx<T, F>(&self, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    {
        self.write(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = job(&transaction)?;
            transaction.commit()?;
            Ok(value)
        })
        .await
    }

    /// The cached embeddings of `plugin_index`.
    pub(crate) fn vectors(&self) -> &VectorCache {
        &self.inner.vectors
    }

    /// Rewrites the search indexes and truncates the WAL, so erased rows leave
    /// the filesystem too.
    ///
    /// FTS5 only marks a deleted row and keeps its words in the old segments
    /// until they are merged, which `optimize` does at once.
    ///
    /// A checkpoint can fail while a reader still holds a frame of the log, so
    /// it is retried rather than dropped: a silent failure would leave the
    /// erased text on disk. An in-memory database has no WAL to flush.
    pub(crate) async fn flush_erasure(&self) -> Result<()> {
        if self.inner.state_dir.is_none() {
            return Ok(());
        }
        self.write_tx(|tx| {
            for table in ["messages_fts", "plugin_index_fts"] {
                tx.execute(
                    &format!("INSERT INTO {table} ({table}) VALUES ('optimize')"),
                    [],
                )?;
            }
            Ok(())
        })
        .await?;
        for attempt in 0..ERASURE_ATTEMPTS {
            let busy = self.write(checkpoint_wal).await?;
            if busy == 0 {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
        }
        Err(other(anyhow::anyhow!(
            "could not flush erased data: the write-ahead log is still busy"
        )))
    }

    /// Copies the whole database to `dest` and returns how many bytes it holds.
    ///
    /// For a file-backed database the backup runs on its own read-only
    /// connection so writes never wait for it. The file appears at `dest` only
    /// once it is complete: it is written next to it and renamed into place.
    pub async fn backup_to(&self, dest: &Path) -> Result<u64> {
        let dest = dest.to_owned();
        if let Some(dir) = self.inner.state_dir.clone() {
            return tokio::task::spawn_blocking(move || {
                let mut source =
                    Connection::open_with_flags(dir.join(DATABASE_FILE), READER_FLAGS)?;
                configure_reader(&source)?;
                backup_to_file(&mut source, &dest)
            })
            .await
            .map_err(join_error)?;
        }
        self.write(move |connection| backup_to_file(connection, &dest))
            .await
    }

    /// The private data directory of one host plugin, when this store is
    /// file-backed and the plugin id is a usable name:
    /// `<state_dir>/plugins-data/<plugin_id>`.
    ///
    /// A malformed id answers `None` rather than a path, so no separator or
    /// `..` can walk out of `plugins-data/`.
    pub fn plugin_data_dir(&self, plugin_id: &PluginId) -> Option<PathBuf> {
        if ene_domain::id::validate_plugin_id(plugin_id.as_str()).is_err() {
            return None;
        }
        self.inner
            .state_dir
            .as_ref()
            .map(|dir| dir.join("plugins-data").join(plugin_id.as_str()))
    }
}

/// Opens the file-backed store: the writer connection, which also runs the
/// migrations, and the reader pool over the same file.
fn open_file(dir: &Path) -> Result<Inner> {
    let path = dir.join(DATABASE_FILE);
    let mut connection = Connection::open(&path)?;
    prepare(&mut connection)?;
    let readers = Readers::open(&path, READER_CONNECTIONS)?;
    Ok(Inner {
        writer: Mutex::new(connection),
        readers: Some(Arc::new(readers)),
        state_dir: Some(dir.to_owned()),
        vectors: VectorCache::default(),
    })
}

/// Opens the in-memory store: one connection for reads and writes alike.
fn open_memory() -> Result<Inner> {
    let mut connection = Connection::open_in_memory()?;
    prepare(&mut connection)?;
    Ok(Inner {
        writer: Mutex::new(connection),
        readers: None,
        state_dir: None,
        vectors: VectorCache::default(),
    })
}

/// Sets the writer pragmas, runs the migrations, and rebuilds a search index
/// that no longer covers the stored rows.
fn prepare(connection: &mut Connection) -> Result<()> {
    configure_writer(connection)?;
    migrations::run(connection)?;
    timeline::rebuild_message_index_if_needed(connection)?;
    crate::plugin::index::rebuild_plugin_index_if_needed(connection)
}

/// The pragmas of the one connection that writes.
fn configure_writer(connection: &Connection) -> Result<()> {
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.pragma_update(None, "secure_delete", "ON")?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    Ok(())
}

/// The pragmas of a read-only connection: it never writes, and waits for the
/// same timeout the writer does.
fn configure_reader(connection: &Connection) -> Result<()> {
    connection.pragma_update(None, "query_only", "ON")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    Ok(())
}

/// Truncates the write-ahead log and reports how busy the checkpoint was: 0
/// means the log is empty and the erased bytes are gone from the file.
fn checkpoint_wal(connection: &mut Connection) -> Result<i64> {
    let busy = connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        row.get::<_, i64>(0)
    })?;
    Ok(busy)
}

/// Copies the database to `dest` through the online backup API and returns its
/// size in bytes.
fn backup_to_file(source: &mut Connection, dest: &Path) -> Result<u64> {
    let temporary = partial_path(dest);
    let copied = copy_database(source, &temporary);
    if copied.is_err()
        && let Err(error) = std::fs::remove_file(&temporary)
    {
        tracing::debug!(%error, path = %temporary.display(), "could not remove a partial backup");
    }
    copied?;
    if dest.exists() {
        std::fs::remove_file(dest).map_err(io_error)?;
    }
    std::fs::rename(&temporary, dest).map_err(io_error)?;
    let size = std::fs::metadata(dest).map_err(io_error)?.len();
    Ok(size)
}

/// The file the copy is built in, next to `dest` so the rename stays on one
/// filesystem.
fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".partial");
    PathBuf::from(name)
}

/// Copies every page of `source` into a new database at `path`.
fn copy_database(source: &mut Connection, path: &Path) -> Result<()> {
    if path.exists() {
        std::fs::remove_file(path).map_err(io_error)?;
    }
    let mut target = Connection::open(path)?;
    let backup = Backup::new(source, &mut target)?;
    backup.run_to_completion(BACKUP_PAGES_PER_STEP, BACKUP_PAUSE, None)?;
    Ok(())
}

/// Wraps a filesystem failure as a store failure.
fn io_error(error: std::io::Error) -> StoreError {
    other(anyhow::Error::new(error))
}

/// The stored words of one enum, with the value each stands for.
pub(crate) type EnumWords<E> = &'static [(&'static str, E)];

/// The word a value is stored as.
pub(crate) fn enum_word<E: fmt::Debug + PartialEq>(
    what: &str,
    words: EnumWords<E>,
    value: &E,
) -> Result<&'static str> {
    words
        .iter()
        .find(|&(_, listed)| listed == value)
        .map(|(word, _)| *word)
        .ok_or_else(|| other(anyhow::anyhow!("{what} {value:?} has no stored word")))
}

/// One stored enum word of a row. A word no build knows is an error, never a
/// guessed default.
pub(crate) fn enum_column<E: Copy>(
    row: &rusqlite::Row<'_>,
    what: &str,
    column: &str,
    words: EnumWords<E>,
) -> rusqlite::Result<E> {
    let stored: String = row.get(column)?;
    words
        .iter()
        .find(|(word, _)| *word == stored)
        .map(|(_, value)| *value)
        .ok_or_else(|| {
            let error = other(anyhow::anyhow!("unknown {what} {stored:?}"));
            rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error))
        })
}

/// Reads one JSON column into its value; a stored value that no longer parses
/// is an error, not a default.
pub(crate) fn json_column<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    column: &str,
) -> rusqlite::Result<T> {
    let text: String = row.get(column)?;
    serde_json::from_str(&text)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(error)))
}

/// One stored integer of a row, read where it is needed.
pub(crate) trait RowExt {
    /// Reads a non-negative count or revision stored as a SQLite integer.
    fn count(&self, column: &str) -> rusqlite::Result<u64>;
    /// Reads an optional string column.
    fn text(&self, column: &str) -> rusqlite::Result<Option<String>>;
}

impl RowExt for rusqlite::Row<'_> {
    fn count(&self, column: &str) -> rusqlite::Result<u64> {
        Ok(self.get::<_, DbCount>(column)?.0)
    }

    fn text(&self, column: &str) -> rusqlite::Result<Option<String>> {
        self.get::<_, Option<String>>(column)
    }
}

/// How many rows one of this crate's own tables holds.
pub(crate) fn row_count(connection: &Connection, table: &str) -> Result<i64> {
    let count = connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get::<_, i64>(0)
    })?;
    Ok(count)
}

/// Runs at most one row, keeping the call site free of the "no such row" error
/// dance SQLite would otherwise report as a failure.
pub(crate) fn optional_query<T>(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    decode: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Option<T>> {
    let row = connection.query_row(sql, params, decode).optional()?;
    Ok(row)
}

/// Runs `job` as one `BEGIN IMMEDIATE` transaction on a connection the caller
/// already holds.
pub(crate) fn transaction<T>(
    connection: &mut Connection,
    job: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let open = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let value = job(&open)?;
    open.commit()?;
    Ok(value)
}
