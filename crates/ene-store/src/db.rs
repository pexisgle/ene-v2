//! Opening the database, the store's error type, and the physical erasure
//! flush. Everything else in this crate is stored procedures over the pool
//! held here.

use ene_domain::id::PluginId;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often an erasure checkpoint is retried before the store reports it.
const ERASURE_ATTEMPTS: u32 = 5;

/// The file name of the core database inside the state directory.
const DATABASE_FILE: &str = "ene.sqlite";

/// One failure of the store: an optimistic lock that moved, a row that must
/// exist, or an unexpected lower-level error, already translated at this
/// boundary so no sqlx type leaks into the kernel.
#[derive(Debug)]
pub enum StoreError {
    /// A write based on `expected` met a different stored revision.
    RevisionMismatch {
        /// The revision the writer based its change on.
        expected: u64,
        /// The revision actually stored, or `None` when the row is gone.
        actual: Option<u64>,
    },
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

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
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

/// `?N, ?N+1, ...` with one numbered placeholder per item, for `IN` lists
/// built at runtime. Placeholders must be numbered: sqlx numbers anonymous
/// `?` only among themselves, so mixing them with `?NNN` would misbind.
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

/// A SQL string assembled at runtime, asserted safe for sqlx 0.9's
/// injection speed bump. Every dynamic string in this crate is built from
/// constant fragments and placeholder counts — never from stored or user
/// data, which always travels as bind parameters — so the assertion holds.
pub(crate) fn safe_sql(text: &str) -> sqlx::AssertSqlSafe<&str> {
    sqlx::AssertSqlSafe(text)
}

/// The core database: one SQLite pool plus the state directory it lives in,
/// when it is file-backed.
#[derive(Clone, Debug)]
pub struct CoreStore {
    pub(crate) pool: SqlitePool,
    state_dir: Option<PathBuf>,
}

impl CoreStore {
    /// Opens (creating when missing) the database in `state_dir` and runs the
    /// migrations. Every connection keeps WAL journaling, FULL synchronous,
    /// foreign keys, secure delete and a 5s busy timeout.
    ///
    /// A single pooled connection serializes in-process writes and ensures
    /// `PRAGMA wal_checkpoint(TRUNCATE)` during erasure never contends with
    /// another pooled reader or a `BEGIN DEFERRED` write-upgrade deadlock.
    pub async fn open(state_dir: &Path) -> Result<Self> {
        let options = base_options(
            SqliteConnectOptions::new()
                .filename(state_dir.join(DATABASE_FILE))
                .create_if_missing(true),
        );
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let store = Self {
            pool,
            state_dir: Some(state_dir.to_owned()),
        };
        store.migrate().await?;
        Ok(store)
    }

    /// A private in-memory database with the same schema and pragmas, for fast
    /// tests. It keeps to one connection: every connection would own a
    /// separate memory database.
    pub async fn open_in_memory() -> Result<Self> {
        let options = base_options(SqliteConnectOptions::new().filename(":memory:"));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let store = Self {
            pool,
            state_dir: None,
        };
        store.migrate().await?;
        Ok(store)
    }

    async fn migrate(&self) -> Result<()> {
        sqlx::migrate!().run(&self.pool).await.map_err(other)?;
        Ok(())
    }

    /// Truncates the WAL so erased rows leave the filesystem too.
    ///
    /// A checkpoint can fail while another connection still holds a read
    /// frame, so it is retried rather than dropped: a silent failure would
    /// leave the erased text on disk indefinitely. An in-memory database has
    /// no WAL and nothing to flush.
    pub async fn flush_erasure(&self) -> Result<()> {
        if self.state_dir.is_none() {
            return Ok(());
        }
        let mut error = anyhow::anyhow!("checkpoint never ran");
        for attempt in 0..ERASURE_ATTEMPTS {
            error = match sqlx::query_scalar::<_, i64>("PRAGMA wal_checkpoint(TRUNCATE)")
                .fetch_one(&self.pool)
                .await
            {
                Ok(0) => return Ok(()),
                Ok(busy) => anyhow::anyhow!("checkpoint still busy ({busy})"),
                Err(error) => error.into(),
            };
            tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
        }
        tracing::warn!(%error, "erased data is still in the write-ahead log");
        Err(StoreError::Other(
            error.context("could not flush erased data"),
        ))
    }

    /// The private data directory of one host plugin, when this store is
    /// file-backed: `<state_dir>/plugins-data/<plugin_id>`.
    pub fn plugin_data_dir(&self, plugin_id: &PluginId) -> Option<PathBuf> {
        self.state_dir
            .as_ref()
            .map(|dir| dir.join("plugins-data").join(plugin_id.as_str()))
    }
}

/// The pragmas every connection of the store keeps, file-backed or not.
fn base_options(options: SqliteConnectOptions) -> SqliteConnectOptions {
    options
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .foreign_keys(true)
        .pragma("secure_delete", "ON")
        .busy_timeout(Duration::from_secs(5))
}
