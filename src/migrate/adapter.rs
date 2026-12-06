//! The database side of migrating: what an engine adapter provides.

use crate::DatabaseEngine;
pub use crate::package::format::CopyStep;
use std::future::Future;
use std::time::Duration;

/// A database error, as text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbError(pub String);

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DbError {}

impl DbError {
    /// The error and its causes. Some drivers keep the server's message in
    /// a cause (`postgres` displays only "db error").
    pub fn new(e: impl std::error::Error) -> Self {
        let mut parts = vec![e.to_string()];
        let mut source = e.source();
        while let Some(cause) = source {
            let text = cause.to_string();
            if !parts.iter().any(|p| p.contains(&text)) {
                parts.push(text);
            }
            source = cause.source();
        }
        if parts.len() > 1 && parts[0] == "db error" {
            parts.remove(0);
        }
        Self(parts.join(": "))
    }
}

pub type DbResult<T> = Result<T, DbError>;

/// `_runway_history.status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pending,
    Running,
    Success,
    Failed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Success => "success",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> DbResult<Self> {
        Ok(match s {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "success" => Self::Success,
            "failed" => Self::Failed,
            other => return Err(DbError(format!("unknown history status `{other}`"))),
        })
    }
}

/// A row of `_runway_history`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryRow {
    pub id: i64,
    pub package: String,
    pub name: String,
    /// 0 for plans.
    pub revision: u32,
    pub is_plan: bool,
    pub hash: String,
    pub revert_hash: Option<String>,
    pub status: Status,
    pub reverted: bool,
    pub baseline: bool,
    pub error: Option<String>,
    /// When it finished (or was created, if it never ran), as the database
    /// printed it.
    pub at: Option<String>,
}

impl HistoryRow {
    /// Counts as applied: succeeded and not reverted.
    pub fn applied(&self) -> bool {
        self.status == Status::Success && !self.reverted
    }

    pub fn kind(&self) -> &'static str {
        if self.is_plan { "plan" } else { "change" }
    }
}

/// A row to insert into `_runway_history`.
#[derive(Clone, Debug)]
pub struct NewRow<'a> {
    pub package: &'a str,
    pub name: &'a str,
    pub revision: u32,
    pub is_plan: bool,
    pub hash: &'a str,
    pub revert_hash: Option<&'a str>,
    pub status: Status,
    pub baseline: bool,
    pub runner: &'a str,
}

/// The row of `_runway_lock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockInfo {
    pub token: String,
    pub owner_host: String,
    pub owner_pid: u32,
    pub runner: String,
    pub acquired_at: Option<String>,
    pub heartbeat_at: Option<String>,
}

impl std::fmt::Display for LockInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (pid {}) via {}, since {}, last heartbeat {}",
            self.owner_host,
            self.owner_pid,
            self.runner,
            self.acquired_at.as_deref().unwrap_or("?"),
            self.heartbeat_at.as_deref().unwrap_or("?")
        )
    }
}

/// Taking the lock went wrong.
#[derive(Debug)]
pub enum LockError {
    /// Someone else holds it (owner details, if known).
    Held(Option<LockInfo>),
    Db(DbError),
}

impl From<DbError> for LockError {
    fn from(e: DbError) -> Self {
        Self::Db(e)
    }
}

/// Saved session settings, restored after re-verifying.
#[derive(Clone, Debug, Default)]
pub struct SavedSettings(pub Vec<(String, String)>);

/// One database connection, used for a whole run. Every method uses the same
/// connection, in order.
///
/// Futures must be `Send`, so the migrator can run on multi-threaded async
/// runtimes. Sync drivers implement the methods with plain blocking code.
pub trait Adapter: Send {
    fn engine(&self) -> DatabaseEngine;

    /// Take the run lock, waiting up to `timeout`: the session lock where the
    /// engine has one, then the `_runway_lock` row. Creates the tables first
    /// (under the session lock, where there is one).
    ///
    /// With a session lock held, an existing lock row is stale (its owner is
    /// gone): replace it and log a warning. Without session locks, never take
    /// over an existing row.
    fn lock(
        &mut self,
        info: &LockInfo,
        timeout: Duration,
    ) -> impl Future<Output = Result<(), LockError>> + Send;

    /// Refresh `heartbeat_at`. Returns false if our row is gone.
    fn heartbeat(&mut self, token: &str) -> impl Future<Output = DbResult<bool>> + Send;

    /// Delete our lock row and release the session lock.
    fn unlock(&mut self, token: &str) -> impl Future<Output = DbResult<()>> + Send;

    /// Delete any lock row, whoever owns it (`runway unlock`). Returns the
    /// removed row.
    fn force_unlock(&mut self) -> impl Future<Output = DbResult<Option<LockInfo>>> + Send;

    /// Create the tables if needed (used on its own by read-only commands).
    fn create_tables(&mut self) -> impl Future<Output = DbResult<()>> + Send;

    /// Every history row, ordered by id.
    fn history(&mut self) -> impl Future<Output = DbResult<Vec<HistoryRow>>> + Send;

    /// Delete rows left `pending` by an earlier run.
    fn delete_pending(&mut self) -> impl Future<Output = DbResult<()>> + Send;

    /// Up to `limit` tables already in the database, other than Runway's
    /// own: on Postgres, those in the schemas on the search path. Apply refuses a database with history empty and tables
    /// here, since another tool probably migrated it.
    fn existing_tables(
        &mut self,
        limit: usize,
    ) -> impl Future<Output = DbResult<Vec<String>>> + Send;

    /// Insert a row; returns its id. `success` rows get start and finish
    /// times of now.
    fn insert(&mut self, row: &NewRow<'_>) -> impl Future<Output = DbResult<i64>> + Send;

    /// Mark a row `running`, with `started_at` now.
    fn set_running(&mut self, id: i64) -> impl Future<Output = DbResult<()>> + Send;

    /// Mark a row `success` or `failed`, with `finished_at` now.
    fn finish(
        &mut self,
        id: i64,
        status: Status,
        elapsed: Duration,
        error: Option<&str>,
    ) -> impl Future<Output = DbResult<()>> + Send;

    /// Set `reverted_at` to now.
    fn mark_reverted(&mut self, id: i64) -> impl Future<Output = DbResult<()>> + Send;

    /// Run one statement, exactly as given.
    fn execute(&mut self, sql: &str) -> impl Future<Output = DbResult<()>> + Send;

    /// Load a copy step's CSV `data` into its table, inside the script's
    /// transaction if one is open. Where the engine has no bulk path that
    /// reads CSV itself, parse it with care for `NULL` (see the client
    /// guide) and insert in a transaction of its own if none is open.
    fn copy(&mut self, step: &CopyStep, data: &[u8]) -> impl Future<Output = DbResult<()>> + Send;

    /// End any open transaction, ignoring errors.
    fn rollback_quietly(&mut self) -> impl Future<Output = ()> + Send;

    /// Whether a transaction is open.
    fn in_transaction(&mut self) -> impl Future<Output = DbResult<bool>> + Send;

    /// Limit statement and lock waits for re-verifying, returning the
    /// previous values to restore. Engines without such settings do nothing.
    fn limit_statements(
        &mut self,
        _timeout: Duration,
    ) -> impl Future<Output = DbResult<SavedSettings>> + Send {
        async { Ok(SavedSettings::default()) }
    }

    fn restore_settings(
        &mut self,
        _saved: SavedSettings,
    ) -> impl Future<Output = DbResult<()>> + Send {
        async { Ok(()) }
    }
}
