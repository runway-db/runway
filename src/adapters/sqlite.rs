//! SQLite, via `rusqlite`.

use crate::DatabaseEngine;
use crate::migrate::adapter::{
    Adapter, CopyStep, DbError, DbResult, HistoryRow, LockError, LockInfo, NewRow, Status,
};
use crate::migrate::csv;
use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use std::time::{Duration, Instant};

const CREATE_TABLES: &str = "
CREATE TABLE IF NOT EXISTS _runway_history (
    id                 INTEGER PRIMARY KEY,
    package            TEXT    NOT NULL,
    name               TEXT    NOT NULL,
    revision           INTEGER NOT NULL,
    type               TEXT    NOT NULL CHECK (type IN ('change', 'plan')),
    hash               TEXT    NOT NULL,
    revert_hash        TEXT    NULL,
    status             TEXT    NOT NULL CHECK (status IN ('pending', 'running', 'success', 'failed')),
    created_at         TEXT    NOT NULL DEFAULT CURRENT_TIMESTAMP,
    started_at         TEXT    NULL,
    finished_at        TEXT    NULL,
    execution_time_ms  INTEGER NULL,
    reverted_at        TEXT    NULL,
    error              TEXT    NULL,
    runner             TEXT    NOT NULL,
    baseline           INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS _runway_history_entry ON _runway_history (package, name, revision);
CREATE TABLE IF NOT EXISTS _runway_lock (
    id            INTEGER PRIMARY KEY CHECK (id = 1),
    token         TEXT    NOT NULL,
    owner_host    TEXT    NOT NULL,
    owner_pid     INTEGER NOT NULL,
    runner        TEXT    NOT NULL,
    acquired_at   TEXT    NOT NULL,
    heartbeat_at  TEXT    NOT NULL
);";

/// A SQLite connection, used for a whole run.
pub struct SqliteAdapter<'c> {
    conn: &'c mut Connection,
}

impl<'c> SqliteAdapter<'c> {
    pub fn new(conn: &'c mut Connection) -> Self {
        Self { conn }
    }

    fn read_lock(&self) -> DbResult<Option<LockInfo>> {
        self.conn
            .query_row(
                "SELECT token, owner_host, owner_pid, runner, acquired_at, heartbeat_at
                 FROM _runway_lock WHERE id = 1",
                [],
                |r| {
                    Ok(LockInfo {
                        token: r.get(0)?,
                        owner_host: r.get(1)?,
                        owner_pid: r.get(2)?,
                        runner: r.get(3)?,
                        acquired_at: r.get(4)?,
                        heartbeat_at: r.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(DbError::new)
    }
}

fn is_held(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::ConstraintViolation | ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

impl Adapter for SqliteAdapter<'_> {
    fn engine(&self) -> DatabaseEngine {
        DatabaseEngine::Sqlite
    }

    async fn lock(&mut self, info: &LockInfo, timeout: Duration) -> Result<(), LockError> {
        let busy: i64 = self
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .map_err(DbError::new)?;
        if busy == 0 {
            self.conn
                .busy_timeout(Duration::from_secs(5))
                .map_err(DbError::new)?;
        }
        if self.conn.execute_batch(CREATE_TABLES).is_err() {
            // Another process may have been creating them at the same moment.
            self.conn
                .execute_batch(CREATE_TABLES)
                .map_err(DbError::new)?;
        }

        let start = Instant::now();
        let mut wait = Duration::from_millis(50);
        loop {
            let inserted = self.conn.execute(
                "INSERT INTO _runway_lock
                 (id, token, owner_host, owner_pid, runner, acquired_at, heartbeat_at)
                 VALUES (1, ?1, ?2, ?3, ?4, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
                params![info.token, info.owner_host, info.owner_pid, info.runner],
            );
            match inserted {
                Ok(_) => return Ok(()),
                Err(e) if is_held(&e) => {
                    if start.elapsed() >= timeout {
                        return Err(LockError::Held(self.read_lock().ok().flatten()));
                    }
                    std::thread::sleep(wait.min(timeout.saturating_sub(start.elapsed())));
                    wait = (wait * 2).min(Duration::from_secs(1));
                }
                Err(e) => return Err(DbError::new(e).into()),
            }
        }
    }

    async fn heartbeat(&mut self, token: &str) -> DbResult<bool> {
        let n = self
            .conn
            .execute(
                "UPDATE _runway_lock SET heartbeat_at = CURRENT_TIMESTAMP WHERE id = 1 AND token = ?1",
                [token],
            )
            .map_err(DbError::new)?;
        Ok(n > 0)
    }

    async fn unlock(&mut self, token: &str) -> DbResult<()> {
        self.conn
            .execute(
                "DELETE FROM _runway_lock WHERE id = 1 AND token = ?1",
                [token],
            )
            .map(|_| ())
            .map_err(DbError::new)
    }

    async fn force_unlock(&mut self) -> DbResult<Option<LockInfo>> {
        let held = self.read_lock()?;
        self.conn
            .execute("DELETE FROM _runway_lock", [])
            .map_err(DbError::new)?;
        Ok(held)
    }

    async fn create_tables(&mut self) -> DbResult<()> {
        self.conn.execute_batch(CREATE_TABLES).map_err(DbError::new)
    }

    async fn existing_tables(&mut self, limit: usize) -> DbResult<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' \
                 AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
                 AND name NOT IN ('_runway_history', '_runway_lock') ORDER BY name LIMIT ?1",
            )
            .map_err(DbError::new)?;
        stmt.query_map([limit as i64], |r| r.get(0))
            .map_err(DbError::new)?
            .collect::<Result<_, _>>()
            .map_err(DbError::new)
    }

    async fn history(&mut self) -> DbResult<Vec<HistoryRow>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, package, name, revision, type, hash, revert_hash, status,
                        reverted_at IS NOT NULL, baseline, error,
                        COALESCE(finished_at, created_at)
                 FROM _runway_history ORDER BY id",
            )
            .map_err(DbError::new)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    HistoryRow {
                        id: r.get(0)?,
                        package: r.get(1)?,
                        name: r.get(2)?,
                        revision: r.get(3)?,
                        is_plan: r.get::<_, String>(4)? == "plan",
                        hash: r.get(5)?,
                        revert_hash: r.get(6)?,
                        status: Status::Pending,
                        reverted: r.get(8)?,
                        baseline: r.get(9)?,
                        error: r.get(10)?,
                        at: r.get(11)?,
                    },
                    r.get::<_, String>(7)?,
                ))
            })
            .map_err(DbError::new)?;
        rows.map(|row| {
            let (mut row, status) = row.map_err(DbError::new)?;
            row.status = Status::parse(&status)?;
            Ok(row)
        })
        .collect()
    }

    async fn delete_pending(&mut self) -> DbResult<()> {
        self.conn
            .execute("DELETE FROM _runway_history WHERE status = 'pending'", [])
            .map(|_| ())
            .map_err(DbError::new)
    }

    async fn insert(&mut self, row: &NewRow<'_>) -> DbResult<i64> {
        let done = row.status == Status::Success;
        self.conn
            .execute(
                "INSERT INTO _runway_history
                 (package, name, revision, type, hash, revert_hash, status, runner, baseline,
                  started_at, finished_at, execution_time_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                         CASE WHEN ?10 THEN CURRENT_TIMESTAMP END,
                         CASE WHEN ?10 THEN CURRENT_TIMESTAMP END,
                         CASE WHEN ?10 THEN 0 END)",
                params![
                    row.package,
                    row.name,
                    row.revision,
                    if row.is_plan { "plan" } else { "change" },
                    row.hash,
                    row.revert_hash,
                    row.status.as_str(),
                    row.runner,
                    row.baseline,
                    done,
                ],
            )
            .map_err(DbError::new)?;
        Ok(self.conn.last_insert_rowid())
    }

    async fn set_running(&mut self, id: i64) -> DbResult<()> {
        self.conn
            .execute(
                "UPDATE _runway_history SET status = 'running', started_at = CURRENT_TIMESTAMP
                 WHERE id = ?1",
                [id],
            )
            .map(|_| ())
            .map_err(DbError::new)
    }

    async fn finish(
        &mut self,
        id: i64,
        status: Status,
        elapsed: Duration,
        error: Option<&str>,
    ) -> DbResult<()> {
        self.conn
            .execute(
                "UPDATE _runway_history SET status = ?2, finished_at = CURRENT_TIMESTAMP,
                     execution_time_ms = ?3, error = ?4
                 WHERE id = ?1",
                params![id, status.as_str(), elapsed.as_millis() as i64, error],
            )
            .map(|_| ())
            .map_err(DbError::new)
    }

    async fn mark_reverted(&mut self, id: i64) -> DbResult<()> {
        self.conn
            .execute(
                "UPDATE _runway_history SET reverted_at = CURRENT_TIMESTAMP WHERE id = ?1",
                [id],
            )
            .map(|_| ())
            .map_err(DbError::new)
    }

    async fn execute(&mut self, sql: &str) -> DbResult<()> {
        self.conn.execute_batch(sql).map_err(DbError::new)
    }

    async fn copy(&mut self, step: &CopyStep, data: &[u8]) -> DbResult<()> {
        let rows = csv::rows(step, data).map_err(DbError)?;
        let placeholders = vec!["?"; step.columns.len()].join(", ");
        let sql = format!(
            "INSERT INTO {} ({}) VALUES ({placeholders})",
            step.table,
            step.columns.join(", ")
        );
        // Without a transaction, every row would commit on its own.
        let own = self.conn.is_autocommit();
        if own {
            self.conn.execute_batch("BEGIN").map_err(DbError::new)?;
        }
        let result = (|| {
            let mut insert = self.conn.prepare(&sql).map_err(DbError::new)?;
            for row in &rows {
                insert
                    .execute(rusqlite::params_from_iter(&row.fields))
                    .map_err(|e| {
                        DbError(format!(
                            "{} line {}: {}",
                            step.file,
                            row.line,
                            DbError::new(e)
                        ))
                    })?;
            }
            Ok(())
        })();
        if own {
            let end = if result.is_ok() { "COMMIT" } else { "ROLLBACK" };
            let ended = self.conn.execute_batch(end).map_err(DbError::new);
            result.and(ended)
        } else {
            result
        }
    }

    async fn rollback_quietly(&mut self) {
        if !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }

    async fn in_transaction(&mut self) -> DbResult<bool> {
        Ok(!self.conn.is_autocommit())
    }
}
