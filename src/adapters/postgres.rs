//! Postgres, via `postgres` (sync) or `tokio-postgres` (async).
//!
//! Both adapters run the same SQL; a macro generates them from one body.
//! Script steps use the simple query protocol (`batch_execute`), so text is
//! sent exactly as written.
//!
//! Runway's tables live in their own schema, `runway` by default, so roles
//! granted access to the app's schemas (e.g. through `ALTER DEFAULT
//! PRIVILEGES`) can't reach them. Deploying one package into several schemas
//! takes a history schema per deployment (`history_schema`).
//!
//! In the adapter's own SQL, `_runway_history` and `_runway_lock` are
//! qualified with the history schema when run; script steps never are.

/// `pg_advisory_lock` key: "RUNWAY" in ASCII.
pub(crate) const LOCK_KEY: i64 = 0x5255_4E57_4159_0000;

pub(crate) const CREATE_TABLES: &str = "
CREATE TABLE IF NOT EXISTS _runway_history (
    id                 BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    package            TEXT        NOT NULL,
    name               TEXT        NOT NULL,
    revision           INTEGER     NOT NULL,
    type               TEXT        NOT NULL CHECK (type IN ('change', 'plan')),
    hash               TEXT        NOT NULL,
    revert_hash        TEXT        NULL,
    status             TEXT        NOT NULL CHECK (status IN ('pending', 'running', 'success', 'failed')),
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at         TIMESTAMPTZ NULL,
    finished_at        TIMESTAMPTZ NULL,
    execution_time_ms  BIGINT      NULL,
    reverted_at        TIMESTAMPTZ NULL,
    error              TEXT        NULL,
    runner             TEXT        NOT NULL,
    baseline           BOOLEAN     NOT NULL DEFAULT false
);
CREATE INDEX IF NOT EXISTS runway_history_entry ON _runway_history (package, name, revision);
CREATE TABLE IF NOT EXISTS _runway_lock (
    id            INTEGER     PRIMARY KEY CHECK (id = 1),
    token         TEXT        NOT NULL,
    owner_host    TEXT        NOT NULL,
    owner_pid     INTEGER     NOT NULL,
    runner        TEXT        NOT NULL,
    acquired_at   TIMESTAMPTZ NOT NULL,
    heartbeat_at  TIMESTAMPTZ NOT NULL
);";

pub(crate) const SELECT_LOCK: &str = "SELECT token, owner_host, owner_pid, runner,
    acquired_at::text, heartbeat_at::text FROM _runway_lock WHERE id = 1";

pub(crate) const SELECT_HISTORY: &str = "SELECT id, package, name, revision, type, hash,
    revert_hash, status, reverted_at IS NOT NULL, baseline, error,
    COALESCE(finished_at, created_at)::text
    FROM _runway_history ORDER BY id";

/// `COPY … FROM STDIN` for a copy step. Postgres reads the CSV itself.
fn copy_sql(step: &crate::migrate::adapter::CopyStep) -> String {
    let literal = |v: &str| format!("'{}'", v.replace('\'', "''"));
    format!(
        "COPY {} ({}) FROM STDIN WITH (FORMAT csv, HEADER {}, DELIMITER {}, QUOTE {}, NULL {})",
        step.table,
        step.columns.join(", "),
        step.header,
        literal(&step.delimiter),
        literal(&step.quote),
        literal(&step.null),
    )
}

/// Data is sent in chunks of this size.
const COPY_CHUNK: usize = 64 * 1024;

/// The default schema for Runway's tables.
pub const DEFAULT_HISTORY_SCHEMA: &str = "runway";

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Qualify Runway's table names in the adapter's own SQL with `schema`.
/// (No other name in that SQL contains them.)
fn qualify(sql: &str, schema: &str) -> String {
    let schema = quote_ident(schema);
    sql.replace("_runway_history", &format!("{schema}._runway_history"))
        .replace("_runway_lock", &format!("{schema}._runway_lock"))
}

/// Revoke every privilege on Runway's tables (and the history id sequence)
/// held by anyone but their owner, `PUBLIC` included.
fn revoke_sql(schema: &str) -> String {
    format!(
        "DO $runway$
DECLARE r record;
BEGIN
  FOR r IN
    SELECT DISTINCT c.oid::regclass AS rel,
           CASE c.relkind WHEN 'S' THEN 'SEQUENCE' ELSE 'TABLE' END AS kind,
           CASE a.grantee WHEN 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(a.grantee)) END AS who
    FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    CROSS JOIN LATERAL aclexplode(c.relacl) a
    WHERE n.nspname = {schema}
      AND c.relname IN ('_runway_history', '_runway_lock', '_runway_history_id_seq')
      AND a.grantee <> c.relowner
  LOOP
    EXECUTE format('REVOKE ALL ON %s %s FROM %s', r.kind, r.rel, r.who);
  END LOOP;
END
$runway$",
        schema = quote_literal(schema)
    )
}

macro_rules! maybe_await {
    (sync, $e:expr) => {
        $e
    };
    (async, $e:expr) => {
        $e.await
    };
}

macro_rules! postgres_adapter {
    ($(#[$meta:meta])* $name:ident, $client:ty, $mode:ident) => {
        $(#[$meta])*
        pub struct $name<'c> {
            client: $client,
            schema: String,
            restrict: bool,
            warned: bool,
        }

        impl<'c> $name<'c> {
            /// An adapter keeping Runway's tables in the `runway` schema.
            pub fn new(client: $client) -> Self {
                Self {
                    client,
                    schema: DEFAULT_HISTORY_SCHEMA.to_string(),
                    restrict: false,
                    warned: false,
                }
            }

            /// Keep Runway's tables in `schema` instead (created if missing).
            /// Give each deployment of a package its own: two deployments
            /// sharing a schema share one history.
            pub fn history_schema(mut self, schema: impl Into<String>) -> Self {
                self.schema = schema.into();
                self
            }

            /// Whenever the tables are opened, revoke every privilege on them
            /// held by roles other than their owner, `PUBLIC` included. For
            /// history kept in a schema other roles can use.
            pub fn restrict_history(mut self, restrict: bool) -> Self {
                self.restrict = restrict;
                self
            }

            /// Create the schema and tables if needed. Refuses to start a new
            /// history while an existing one is visible in another schema.
            async fn ensure_tables(&mut self) -> DbResult<()> {
                let row = maybe_await!(
                    $mode,
                    self.client.query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1),
                                to_regclass(format('%I._runway_history', $1::text)) IS NOT NULL,
                                (SELECT n.nspname::text FROM pg_class c
                                 JOIN pg_namespace n ON n.oid = c.relnamespace
                                 WHERE c.oid = to_regclass('_runway_history')),
                                current_user = $1
                                    AND current_setting('search_path') LIKE '%$user%'",
                        &[&self.schema],
                    )
                )
                .map_err(DbError::new)?;
                let (schema_exists, ours, elsewhere, clash): (bool, bool, Option<String>, bool) =
                    (row.get(0), row.get(1), row.get(2), row.get(3));
                if clash && !self.warned {
                    self.warned = true;
                    log::warn!(
                        "the history schema `{s}` has the name of the current role, so with \
                         \"$user\" on the search_path, unqualified tables the migrations create \
                         go into `{s}` as well; choose another history schema, or set the \
                         role's search_path",
                        s = self.schema
                    );
                }
                if let Some(other) = elsewhere.filter(|o| !ours && *o != self.schema) {
                    return Err(DbError(format!(
                        "Runway's history is in schema `{other}`, but this run keeps it in \
                         `{schema}`. Move it (`ALTER TABLE {o}._runway_history SET SCHEMA {s}; \
                         ALTER TABLE {o}._runway_lock SET SCHEMA {s};`) or use `{other}` as \
                         the history schema.",
                        schema = self.schema,
                        o = quote_ident(&other),
                        s = quote_ident(&self.schema),
                    )));
                }
                if !schema_exists {
                    // Only when missing: CREATE SCHEMA needs a privilege that
                    // a role using an existing schema may not have.
                    let sql = format!("CREATE SCHEMA IF NOT EXISTS {}", quote_ident(&self.schema));
                    maybe_await!($mode, self.client.batch_execute(&sql)).map_err(DbError::new)?;
                }
                self.batch(CREATE_TABLES).await?;
                if self.restrict {
                    let sql = revoke_sql(&self.schema);
                    maybe_await!($mode, self.client.batch_execute(&sql)).map_err(DbError::new)?;
                }
                Ok(())
            }

            async fn read_lock(&mut self) -> DbResult<Option<LockInfo>> {
                let sql = qualify(SELECT_LOCK, &self.schema);
                let row = maybe_await!($mode, self.client.query_opt(&sql, &[]))
                    .map_err(DbError::new)?;
                Ok(row.map(|r| LockInfo {
                    token: r.get(0),
                    owner_host: r.get(1),
                    owner_pid: r.get::<_, i32>(2) as u32,
                    runner: r.get(3),
                    acquired_at: r.get(4),
                    heartbeat_at: r.get(5),
                }))
            }

            async fn batch(&mut self, sql: &str) -> DbResult<()> {
                let sql = qualify(sql, &self.schema);
                maybe_await!($mode, self.client.batch_execute(&sql)).map_err(DbError::new)
            }

            async fn exec(
                &mut self,
                sql: &str,
                params: &[&(dyn ToSql + Sync)],
            ) -> DbResult<u64> {
                let sql = qualify(sql, &self.schema);
                maybe_await!($mode, self.client.execute(&sql, params)).map_err(DbError::new)
            }
        }

        impl Adapter for $name<'_> {
            fn engine(&self) -> DatabaseEngine {
                DatabaseEngine::Postgres
            }

            async fn lock(&mut self, info: &LockInfo, timeout: Duration) -> Result<(), LockError> {
                // The server waits for the session lock, bounded by lock_timeout.
                let previous: String = maybe_await!(
                    $mode,
                    self.client.query_one("SELECT current_setting('lock_timeout')", &[])
                )
                .map_err(DbError::new)?
                .get(0);
                let millis = timeout.as_millis().max(1).to_string();
                self.exec("SELECT set_config('lock_timeout', $1, false)", &[&millis])
                    .await?;
                let locked = maybe_await!(
                    $mode,
                    self.client.execute("SELECT pg_advisory_lock($1)", &[&LOCK_KEY])
                );
                self.exec("SELECT set_config('lock_timeout', $1, false)", &[&previous])
                    .await?;
                if let Err(e) = locked {
                    if e.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) {
                        let _ = self.ensure_tables().await;
                        return Err(LockError::Held(self.read_lock().await.ok().flatten()));
                    }
                    return Err(DbError::new(e).into());
                }

                let result: Result<(), LockError> = async {
                    self.ensure_tables().await?;
                    // We hold the session lock, so any row's owner is gone.
                    if let Some(stale) = self.read_lock().await? {
                        log::warn!("removing a stale migration lock held by {stale}");
                        self.exec("DELETE FROM _runway_lock", &[]).await?;
                    }
                    let pid = info.owner_pid as i32;
                    self.exec(
                        "INSERT INTO _runway_lock
                         (id, token, owner_host, owner_pid, runner, acquired_at, heartbeat_at)
                         VALUES (1, $1, $2, $3, $4, now(), now())",
                        &[&info.token, &info.owner_host, &pid, &info.runner],
                    )
                    .await?;
                    Ok(())
                }
                .await;
                if result.is_err() {
                    let _ = self.exec("SELECT pg_advisory_unlock($1)", &[&LOCK_KEY]).await;
                }
                result
            }

            async fn heartbeat(&mut self, token: &str) -> DbResult<bool> {
                let n = self
                    .exec(
                        "UPDATE _runway_lock SET heartbeat_at = now() WHERE id = 1 AND token = $1",
                        &[&token],
                    )
                    .await?;
                Ok(n > 0)
            }

            async fn unlock(&mut self, token: &str) -> DbResult<()> {
                self.exec("DELETE FROM _runway_lock WHERE id = 1 AND token = $1", &[&token])
                    .await?;
                self.exec("SELECT pg_advisory_unlock($1)", &[&LOCK_KEY]).await?;
                Ok(())
            }

            async fn force_unlock(&mut self) -> DbResult<Option<LockInfo>> {
                let held = self.read_lock().await?;
                self.exec("DELETE FROM _runway_lock", &[]).await?;
                Ok(held)
            }

            async fn create_tables(&mut self) -> DbResult<()> {
                self.ensure_tables().await
            }

            async fn history(&mut self) -> DbResult<Vec<HistoryRow>> {
                let sql = qualify(SELECT_HISTORY, &self.schema);
                let rows = maybe_await!($mode, self.client.query(&sql, &[]))
                    .map_err(DbError::new)?;
                rows.iter()
                    .map(|r| {
                        Ok(HistoryRow {
                            id: r.get(0),
                            package: r.get(1),
                            name: r.get(2),
                            revision: r.get::<_, i32>(3) as u32,
                            is_plan: r.get::<_, &str>(4) == "plan",
                            hash: r.get(5),
                            revert_hash: r.get(6),
                            status: Status::parse(r.get(7))?,
                            reverted: r.get(8),
                            baseline: r.get(9),
                            error: r.get(10),
                            at: r.get(11),
                        })
                    })
                    .collect()
            }

            async fn existing_tables(&mut self, limit: usize) -> DbResult<Vec<String>> {
                let limit = limit as i64;
                let rows = maybe_await!(
                    $mode,
                    self.client.query(
                        "SELECT table_schema || '.' || table_name FROM information_schema.tables \
                         WHERE table_schema = ANY (current_schemas(false)) \
                         AND NOT (table_schema = $1 \
                                  AND table_name IN ('_runway_history', '_runway_lock')) \
                         ORDER BY 1 LIMIT $2",
                        &[&self.schema, &limit],
                    )
                )
                .map_err(DbError::new)?;
                Ok(rows.iter().map(|r| r.get(0)).collect())
            }

            async fn delete_pending(&mut self) -> DbResult<()> {
                self.exec("DELETE FROM _runway_history WHERE status = 'pending'", &[])
                    .await
                    .map(|_| ())
            }

            async fn insert(&mut self, row: &NewRow<'_>) -> DbResult<i64> {
                let done = row.status == Status::Success;
                let revision = row.revision as i32;
                let kind = if row.is_plan { "plan" } else { "change" };
                let sql = qualify(
                    "INSERT INTO _runway_history
                         (package, name, revision, type, hash, revert_hash, status, runner,
                          baseline, started_at, finished_at, execution_time_ms)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9,
                                 CASE WHEN $10 THEN now() END,
                                 CASE WHEN $10 THEN now() END,
                                 CASE WHEN $10 THEN 0 END)
                         RETURNING id",
                    &self.schema,
                );
                let r = maybe_await!(
                    $mode,
                    self.client.query_one(
                        &sql,
                        &[
                            &row.package,
                            &row.name,
                            &revision,
                            &kind,
                            &row.hash,
                            &row.revert_hash,
                            &row.status.as_str(),
                            &row.runner,
                            &row.baseline,
                            &done,
                        ],
                    )
                )
                .map_err(DbError::new)?;
                Ok(r.get(0))
            }

            async fn set_running(&mut self, id: i64) -> DbResult<()> {
                self.exec(
                    "UPDATE _runway_history SET status = 'running', started_at = now() WHERE id = $1",
                    &[&id],
                )
                .await
                .map(|_| ())
            }

            async fn finish(
                &mut self,
                id: i64,
                status: Status,
                elapsed: Duration,
                error: Option<&str>,
            ) -> DbResult<()> {
                let millis = elapsed.as_millis() as i64;
                self.exec(
                    "UPDATE _runway_history SET status = $2, finished_at = now(),
                         execution_time_ms = $3, error = $4
                     WHERE id = $1",
                    &[&id, &status.as_str(), &millis, &error],
                )
                .await
                .map(|_| ())
            }

            async fn mark_reverted(&mut self, id: i64) -> DbResult<()> {
                self.exec("UPDATE _runway_history SET reverted_at = now() WHERE id = $1", &[&id])
                    .await
                    .map(|_| ())
            }

            async fn execute(&mut self, sql: &str) -> DbResult<()> {
                // Script text, exactly as written.
                maybe_await!($mode, self.client.batch_execute(sql)).map_err(DbError::new)
            }

            async fn copy(&mut self, step: &CopyStep, data: &[u8]) -> DbResult<()> {
                maybe_await!($mode, copy_in(&mut self.client, &copy_sql(step), data))
            }

            async fn rollback_quietly(&mut self) {
                // Postgres only warns when no transaction is open.
                let _ = maybe_await!($mode, self.client.batch_execute("ROLLBACK"));
            }

            async fn in_transaction(&mut self) -> DbResult<bool> {
                // Outside a transaction, a simple-protocol query is its own
                // transaction, so it starts when the statement does. (Over the
                // extended protocol the two differ by microseconds.) Inside
                // one, now() is when it began. In an aborted one this errors.
                let messages = maybe_await!(
                    $mode,
                    self.client
                        .simple_query("SELECT now() = statement_timestamp()")
                );
                let same = messages.ok().and_then(|messages| {
                    messages.into_iter().find_map(|m| match m {
                        SimpleQueryMessage::Row(row) => row.get(0).map(|v| v == "t"),
                        _ => None,
                    })
                });
                Ok(same != Some(true))
            }

            async fn limit_statements(&mut self, timeout: Duration) -> DbResult<SavedSettings> {
                let row = maybe_await!(
                    $mode,
                    self.client.query_one(
                        "SELECT current_setting('statement_timeout'), current_setting('lock_timeout')",
                        &[],
                    )
                )
                .map_err(DbError::new)?;
                let saved = SavedSettings(vec![
                    ("statement_timeout".to_string(), row.get(0)),
                    ("lock_timeout".to_string(), row.get(1)),
                ]);
                let millis = timeout.as_millis().max(1).to_string();
                for (name, _) in &saved.0 {
                    self.exec("SELECT set_config($1, $2, false)", &[name, &millis])
                        .await?;
                }
                Ok(saved)
            }

            async fn restore_settings(&mut self, saved: SavedSettings) -> DbResult<()> {
                for (name, value) in &saved.0 {
                    self.exec("SELECT set_config($1, $2, false)", &[name, value])
                        .await?;
                }
                Ok(())
            }
        }
    };
}

#[cfg(feature = "postgres")]
mod sync {
    use super::*;
    use crate::DatabaseEngine;
    use crate::migrate::adapter::CopyStep;
    use crate::migrate::adapter::{
        Adapter, DbError, DbResult, HistoryRow, LockError, LockInfo, NewRow, SavedSettings, Status,
    };
    use postgres::SimpleQueryMessage;
    use postgres::error::SqlState;
    use postgres::types::ToSql;
    use std::time::Duration;

    fn copy_in(client: &mut &mut postgres::Client, sql: &str, data: &[u8]) -> DbResult<()> {
        use std::io::Write;
        let mut writer = client.copy_in(sql).map_err(DbError::new)?;
        for chunk in data.chunks(COPY_CHUNK) {
            writer.write_all(chunk).map_err(DbError::new)?;
        }
        writer.finish().map(|_| ()).map_err(DbError::new)
    }

    postgres_adapter!(
        /// A Postgres connection via the sync `postgres` crate.
        PostgresAdapter,
        &'c mut postgres::Client,
        sync
    );
}

#[cfg(feature = "tokio-postgres")]
mod nonblocking {
    use super::*;
    use crate::DatabaseEngine;
    use crate::migrate::adapter::CopyStep;
    use crate::migrate::adapter::{
        Adapter, DbError, DbResult, HistoryRow, LockError, LockInfo, NewRow, SavedSettings, Status,
    };
    use std::time::Duration;
    use tokio_postgres::SimpleQueryMessage;
    use tokio_postgres::error::SqlState;
    use tokio_postgres::types::ToSql;

    async fn copy_in(client: &mut &tokio_postgres::Client, sql: &str, data: &[u8]) -> DbResult<()> {
        use futures_util::SinkExt;
        let sink = client
            .copy_in::<_, bytes::Bytes>(sql)
            .await
            .map_err(DbError::new)?;
        let mut sink = std::pin::pin!(sink);
        for chunk in data.chunks(COPY_CHUNK) {
            sink.send(bytes::Bytes::copy_from_slice(chunk))
                .await
                .map_err(DbError::new)?;
        }
        sink.as_mut()
            .finish()
            .await
            .map(|_| ())
            .map_err(DbError::new)
    }

    postgres_adapter!(
        /// A Postgres connection via `tokio-postgres`. Drive its connection
        /// future on your runtime as usual.
        TokioPostgresAdapter,
        &'c tokio_postgres::Client,
        async
    );
}

#[cfg(feature = "postgres")]
pub use sync::PostgresAdapter;

#[cfg(feature = "tokio-postgres")]
pub use nonblocking::TokioPostgresAdapter;
