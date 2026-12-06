# Runway client library guide, version 2

How a client library (Go, .NET, JVM, Python, the Rust crate itself) applies, reverts and baselines [format 2 packages](package-format.md).

## Scope

A client library:

1. loads one or more packages;
2. connects to the database through the language's native driver;
3. manages two tables: `_runway_history` and `_runway_lock` (on Postgres, in a schema of their own);
4. applies pending changes, and reverts changes, following the rules below.

A client library does **not**:
- parse SQL, compute dependency graphs or compute hashes (all precomputed in the package);
- package projects, rebase, run database tests or lint (Runway CLI only);
- resolve interrupted runs or force-unlock (Runway CLI only, for now).

## Core rules

- **One dedicated connection per run.** Every statement (locking, history, script steps) goes over the same connection, in order. Scripts open and commit their own transactions, so a pooled connection would break them. (Go: take a `*sql.Conn` from `db.Conn(ctx)`, or use a single `pgx.Conn`.)
- **Scripts own their transactions.** Never wrap script steps in a transaction of your own. The one exception is copy steps; see "Copy steps".
- **History and lock statements run in autocommit**, outside any script transaction. A script must not leave a transaction open when it ends (see "Transaction state").
- **Use the database's clock** (`now()`, `CURRENT_TIMESTAMP`) for every timestamp, never the client's.

## Loading packages

- Read packages through one filesystem abstraction, so exploded directories and zip files share a code path. (Go: `fs.FS`; `zip.NewReader` returns something that implements it, and `embed.FS` does too.)
- Check `format == 2`; refuse anything else (`UnsupportedFormat`).
- Check that the engine in use is listed in `engines` (`EngineNotInPackage`).
- Check that every `verify_after` entry and every `requires` entry in a `change.json` names a change `(name, revision)` in that engine's sequence; refuse the package otherwise (`UnknownChange`). An absent `requires` is fine; it isn't the same as an empty one.

## Tables

Create both tables with `CREATE TABLE IF NOT EXISTS` at the start of every run (see the run algorithm for ordering).

### Postgres

The tables live in the **history schema**: `runway` unless the `HistorySchema` option says otherwise. Roles granted access to the app's schemas (for example through `ALTER DEFAULT PRIVILEGES IN SCHEMA public`) then can't write Runway's history or take its lock. Deploying one package into several schemas takes a history schema per deployment: two deployments sharing one share a history.

Qualify every table name with the schema, quoted as an identifier (`"runway"._runway_history`), in all the statements this guide shows unqualified. Script steps are never rewritten. Before creating the tables:

1. If `to_regclass('<schema>._runway_history')` is null but `to_regclass('_runway_history')` (resolved through the `search_path`) finds the table in another schema, fail with a database error naming both schemas. Runway 0.1.0 kept its tables on the `search_path`, and starting a second, empty history would re-run every change. The error should give the fix: `ALTER TABLE <old>._runway_history SET SCHEMA <schema>` (and the same for `_runway_lock`), or use the old schema as the history schema.
2. Create the schema with `CREATE SCHEMA IF NOT EXISTS` **only if it doesn't exist** (`pg_namespace`). The statement needs the `CREATE` privilege on the database even when the schema exists.
3. If the history schema has the name of `current_user` and `current_setting('search_path')` contains `$user`, log a warning once: unqualified tables the migrations create will land in the history schema too.

A deploy role named `runway`, with the default `search_path` (`"$user", public`), meets both of these: every run with the default history schema warns, and once a `runway` history exists, a run with any other history schema finds it through `$user` and is refused by step 1. Both are intended. Such a role should set its own `search_path` (`ALTER ROLE runway SET search_path = public`) or use another history schema from the start.

With `RestrictHistory` set, after creating the tables on every run, revoke every privilege on `_runway_history`, `_runway_lock` and the sequence `_runway_history_id_seq` held by anyone but the table's owner, `PUBLIC` included. The privileges are listed by `aclexplode(pg_class.relacl)`; the Rust adapter does this in one `DO` block.

```sql
CREATE TABLE IF NOT EXISTS _runway_history (
    id                 BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    package            TEXT        NOT NULL,
    name               TEXT        NOT NULL,
    revision           INTEGER     NOT NULL,          -- 0 for plans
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
    runner             TEXT        NOT NULL,          -- e.g. 'runway-go/0.1.0'
    baseline           BOOLEAN     NOT NULL DEFAULT false  -- recorded by baseline, not run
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
);
```

### SQLite

```sql
CREATE TABLE IF NOT EXISTS _runway_history (
    id                 INTEGER PRIMARY KEY,               -- SQLite row id, increases
    package            TEXT    NOT NULL,
    name               TEXT    NOT NULL,
    revision           INTEGER NOT NULL,                  -- 0 for plans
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
    baseline           INTEGER NOT NULL DEFAULT 0     -- 1: recorded by baseline, not run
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
);
```

Timestamps are text in `CURRENT_TIMESTAMP` format (UTC, second precision). Nothing orders by them.

### MySQL, MSSQL

Not specified yet. They come with the Rust adapters for those engines.

Plans are stored with `revision = 0`. There is no migration path from the format 1 history table (`success` column): format 1 was never released, and runway 0.1.0 already uses this table.

### What "applied" means

An entry `(package, name, revision, type)` is **applied** if a row exists with `status = 'success'` and `reverted_at IS NULL`. Rows are always ordered by `id`, never by timestamp.

## Locking

One lock covers the whole run, for all packages.

### Engines with session locks (Postgres)

1. Wait for the session lock: `SELECT pg_try_advisory_lock(5932734220795969536)` in a retry loop with backoff, until `LockTimeout` (`LockHeld` error, including the current lock row's owner details if any). The key is `0x52554E5741590000` ("RUNWAY" in ASCII).
2. Once the session lock is held, any existing `_runway_lock` row is **stale** (a live owner would still hold the session lock). Delete it, log a warning naming the old owner, and insert your own row.

### Engines without session locks (SQLite)

1. `INSERT INTO _runway_lock (id, token, owner_host, owner_pid, runner, acquired_at, heartbeat_at) VALUES (1, …, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)` in autocommit.
2. A unique or primary-key violation, or `SQLITE_BUSY` ("database is locked", when two processes insert at once), means the lock is held: retry with backoff until `LockTimeout`, then fail with `LockHeld` (owner host, PID, runner, `acquired_at`, and how old `heartbeat_at` is).
3. **Never take over a stale lock automatically.** That's what `runway unlock` is for.

### Both

- `token` is a random 128-bit value (hex), generated per run.
- **Heartbeat** before each change: `UPDATE _runway_lock SET heartbeat_at = <now> WHERE id = 1 AND token = $token`. If it affects 0 rows, the lock was taken away (e.g. `runway unlock`): stop before the next change with `LockLost`.
- **Release** at the end (also after errors): `DELETE FROM _runway_lock WHERE id = 1 AND token = $token`, then `pg_advisory_unlock(…)` where applicable.

## Executing `sql` steps

Build the statement first if `sql` is an array of parts (see the package format's "Variables"). Then send it as-is, with no parameters, so nothing rewrites it. On Postgres use the simple query protocol (pgx: `conn.PgConn().Exec(ctx, sql).ReadAll()`); the extended protocol can't run some statements and treats `$1` specially. On SQLite, set a busy timeout (e.g. 5 s) on the connection.

## Transaction state

After a failed step, the connection may be stuck inside a transaction the script opened. Before writing history, **end it**:

- Execute `ROLLBACK` and **ignore any error** it returns. (Postgres only warns when no transaction is open; SQLite errors with "no transaction is active", which is harmless.)

After a script **succeeds**, check that it didn't leave a transaction open. If it did, that's a script bug: roll back and fail the change with `TransactionLeftOpen`.
- **Postgres:** use the driver's transaction status if it exposes one (pgx: `conn.PgConn().TxStatus()`, where `'I'` means idle, not in a transaction). Otherwise run `SELECT now() = statement_timestamp()`: it returns `true` only outside a transaction.
- **SQLite:** use `sqlite3_get_autocommit` if the driver exposes it. Otherwise probe with `BEGIN`: if it errors ("cannot start a transaction within a transaction"), a transaction is open; if it succeeds, immediately `ROLLBACK`.

## Applying (`apply`)

Inputs: a list of packages, an optional target, and options (see "Options").

### 1. Setup

1. Open the dedicated connection.
2. Postgres: take the session lock (see Locking). This also protects the `CREATE TABLE IF NOT EXISTS` statements from racing each other.
3. Create the tables if they don't exist. On SQLite, if creation fails because another process created them at the same moment, retry once.
4. Take the lock row.

### 2. Validate everything before running anything

1. **Packages:**
   - two packages with the same `name` → `DuplicatePackage`;
   - a dependency missing from the list → `MissingDependency`;
   - a required item (from `dependencies[].requires`) missing from the dependency's sequence for this engine → `RequirementNotMet`;
   - packages that depend on each other in a cycle → `DependencyCycle`.
2. **Order packages** so that every dependency comes before its dependents (topological sort), breaking ties by package name.
3. **History:**
   - any row with `status = 'running'` → `ResolveRequired` (a run was interrupted mid-script, or left a deployed change unverified; it needs `runway resolve`);
   - delete rows with `status = 'pending'` (left over from a run that stopped before starting them; harmless).
4. **Per package, compare history with the sequence:**
   - an applied change whose `hash` differs from `change.json`'s, or an applied plan whose `hash` differs from `plan.json`'s → `HashMismatch` (include `released` from the sequence entry, so the message can say "released change was modified" or "unreleased change was modified; run `runway rebase`");
   - an applied entry for this package that isn't in the sequence → `DatabaseAhead`.
5. **Development packages:** if any package has `release: false` **and** history contains any applied plan (`type = 'plan'`) from any package (a released app plan marks a database that matters, whichever package is in development), apply `DevPackagePolicy`: `warn` (default), `refuse` (`DevPackageRefused`), or `allow`.
6. **Variables:** every variable in each package's `vars` must have a value from the `Vars` option or a `default`, else `MissingVariable` (naming the package and variable). Check this before running anything.
7. **Untracked database:** unless `AllowExistingTables` is on, if history has no rows left (after deleting `pending` ones) but the database already has tables, stop with `UntrackedDatabase`, naming a few of them. Such a database was usually migrated by another tool and should be baselined; applying would run every change again, and a change written with `IF NOT EXISTS` or `CREATE OR REPLACE` would run a second time without failing. Runway's own tables don't count. Which tables count:
   - **SQLite:** every table in `sqlite_master` except `sqlite_*` and Runway's own.
   - **Postgres:** every table in `information_schema.tables` in a schema on the search path (`current_schemas(false)`), except Runway's own two in the history schema.
8. **Target (optional):** a `(package, entry)` pair. A change entry names the change, and means its newest revision in the sequence; there's no way to target an earlier revision. Apply that package's dependencies (transitively) in full, and that package up to and including the entry. Other packages are not touched, even if they sort earlier. An unknown target → `TargetNotFound`.

### 3. Run

1. Collect the pending entries, in order: every entry, in package order then sequence order, that isn't applied (stopping at the target, if any).
2. Insert one `pending` row per entry (`hash`, `revert_hash`, `type`, `runner`; `revision = 0` for plans, with the plan's `hash`).
3. For each pending entry, in order:
   1. Heartbeat the lock.
   2. `UPDATE … SET status = 'running', started_at = <now> WHERE id = $row`.
   3. **Plan:** set `status = 'success'`, `finished_at`. Done.
   4. **Change:** run every step of `deploy.json`, then every step of `verify.json` if present. Then check transaction state (see above).
   5. **If the deploy succeeded but the verify failed,** the deploy has committed, so recording `failed` alone would leave a change the next run can't deploy again. `ROLLBACK` (ignore errors), then:
      - if the change has a revert script, run it. If it succeeds, record `failed` as below (the error can add that the deploy was reverted) and return the verify's `StepFailed`. The next run deploys the change from scratch.
      - if there's no revert script, or the revert fails too (`ROLLBACK` again, ignoring errors): `UPDATE … SET status = 'running', finished_at, execution_time_ms, error = <message>`, leaving the row for `runway resolve`, and return `UnverifiedDeploy` (package, change, the verify error, and the revert error if there was one). The next run stops with `ResolveRequired`.
   6. **On any other error** (a failed step, or `TransactionLeftOpen`): `ROLLBACK` (ignore errors), then `UPDATE … SET status = 'failed', finished_at, execution_time_ms, error = <message>`. Release the lock and return the error (`StepFailed`, or `TransactionLeftOpen` as its own error) (package, change, revision, script, step index, `source`, the database error). Nothing after this entry runs.
   7. **On success:** `UPDATE … SET status = 'success', finished_at, execution_time_ms`.

### 4. Re-verify

For each package, in package order, run the verify steps of every change listed in `verify_after` that's applied. This also runs when nothing was pending.

- Changes verified earlier in the same run are verified again: later changes in the run may have broken them, which is the point.
- Run the verify steps like any other steps, including the transaction checks. Verify scripts are read-only by contract (they usually look like `BEGIN; … ROLLBACK;`).
- On failure, apply `VerifyFailurePolicy`: `warn` (default for libraries embedded in apps) or `error` (`VerifyFailed`). Migrations have already been committed either way; nothing is rolled back.

### 5. Finish

Release the lock (always, including after errors).

## Baselining (`baseline`)

For a database another tool (e.g. Sqitch) already brought up to some point: record entries as applied without running their deploy steps.

Inputs: the packages, a **required** target `(package, entry)`, and options.

1. Setup, locking and validation as for `apply` (including `ResolveRequired`, `HashMismatch`, `DatabaseAhead`, `MissingVariable` and the target scope: the target package's transitive dependencies in full, then the target package up to and including the entry).
2. Collect the entries in scope that aren't applied. Skip entries already applied.
3. Unless `BaselineVerify` is off, run the verify steps of the collected changes' **end points**, in order, with the usual transaction checks. If any fails, stop with `VerifyFailed` and **record nothing**. An end point is a collected change that no other collected change comes after, following `requires` in `change.json` transitively through all of the package's changes, collected or not; as with re-verifying, a later change may legitimately undo what an earlier one's verify checks. If any collected change has no `requires` (a package from runway 0.1.x), verify every collected change that has verify steps.
4. Insert one row per collected entry, in order, with `status = 'success'`, `baseline = true`, `started_at = finished_at = <now>`, `execution_time_ms = 0`.
5. Release the lock.

Baselined rows count as applied everywhere else. Reverting them runs their revert scripts as usual.

## Reverting (`revert`)

Inputs: one package name, an optional target entry (exclusive: revert everything applied after it), and options.

1. Setup and locking as for `apply`, including `MissingVariable` for the reverted package's variables (revert scripts may use them), refusing on `running` rows (`ResolveRequired`) and deleting `pending` rows.
2. If another supplied package depends on this one and has applied rows → `RevertBlockedByDependents`. Reverting dependents first is a CLI feature for later.
3. If a target is given and it isn't currently applied → `TargetNotFound`. Collect this package's applied rows, **newest first by `id`**, stopping at the target. Ordering by history, not by the sequence, matters: it's the order this database actually used.
   Then **check every collected row before reverting any**: each row must be in the package (`DatabaseAhead`), each change's hash must match (`HashMismatch`) and must have a `revert.json` (`NoRevertScript`). Failing any check reverts nothing.
4. For each row:
   - **Plan:** set `reverted_at` .
   - **Change:** if the package has no `revert.json` for it, stop with `NoRevertScript` . Otherwise run the steps, check transaction state, then set `reverted_at` on the row.
   - If the change's hash in the package differs from the row's hash, stop with `HashMismatch`: never run a revert script for a different version of a change.
   - **On error:** `ROLLBACK` (ignore errors), release the lock, and return `StepFailed`. The row stays applied.
5. Release the lock.

## Copy steps

Load the CSV file's rows into `table (columns)`. Values are text; let the database cast them.

### Postgres

Stream the file as-is with `COPY`; don't parse it:

```sql
COPY <table> (<columns>) FROM STDIN WITH (FORMAT csv, HEADER <true|false>, DELIMITER '<d>', QUOTE '<q>', NULL '<null>')
```

Escape `'` in the option values by doubling it. (Go with pgx: `conn.PgConn().CopyFrom(ctx, reader, sql)` streams raw CSV text. pgx's higher-level `CopyFrom` uses the binary protocol with typed values, which is not what you want here.)

### SQLite

1. Parse the CSV yourself. **Careful:** the parser must tell a quoted empty field (`""`, an empty string) from an unquoted empty field (which equals the default `null` value, meaning `NULL`). Go's `encoding/csv` can't tell them apart, so you need a small RFC 4180 parser that tracks quoting.
2. Insert with one prepared `INSERT INTO <table> (<columns>) VALUES (?, ?, …)`, reused for every row.
3. If no transaction is open (see "Transaction state"), wrap **this copy step alone** in `BEGIN`/`COMMIT`. Without it, every row commits on its own, which is very slow on SQLite. This is the only time a client opens a transaction itself.

### Other engines

Use the engine's bulk path when available (MSSQL: TDS bulk load; MySQL: `LOAD DATA LOCAL INFILE` if `local_infile` is enabled on both sides). Otherwise use batched multi-row `INSERT`s (around 500 rows per statement), applying the same rules about `NULL` and transactions as SQLite.

## Options

| Option | Default | Meaning |
|---|---|---|
| `LockTimeout` | 5 minutes | How long to wait for the lock. |
| `DevPackagePolicy` | `warn` | `warn`, `refuse`, `allow`: development packages heading to a database that already has a plan applied. |
| `VerifyFailurePolicy` | `warn` | `warn` or `error` after re-verify failures. |
| `Vars` | none | Values for the package's run-time variables, by name, shared by all packages in the run. |
| `BaselineVerify` | `true` | Run verify steps before recording a baseline. |
| `AllowExistingTables` | `false` | Apply even though history is empty and the database already has tables (see "Untracked database"). |
| `Runner` | `<library>/<version>` | Recorded in history and the lock row. |
| `HistorySchema` | `runway` | Postgres: the schema for Runway's tables (see "Tables"). |
| `RestrictHistory` | `false` | Postgres: revoke other roles' privileges on Runway's tables on every run. |
| `StatementTimeout` for verify steps | 30 seconds | Set before re-verify (Postgres: `SET statement_timeout`, plus `lock_timeout`) so a verify never hangs behind a waiting `ALTER`. Afterwards restore the previous values (`SHOW` before, `SET` after), not `RESET`, which would discard a value the application set. |

## Errors

Use these names (adapted to the language's conventions), so messages and documentation line up across clients:

| Error | When |
|---|---|
| `UnsupportedFormat` | `package.json` `format` isn't 2 |
| `EngineNotInPackage` | the package wasn't compiled for this engine |
| `UnknownChange` | `verify_after` or a `requires` names a change that isn't in the sequence |
| `DuplicatePackage`, `MissingDependency`, `RequirementNotMet`, `DependencyCycle` | package validation |
| `LockHeld` | lock not acquired within `LockTimeout`; includes owner details |
| `ResolveRequired` | a `running` row exists (interrupted run, or an unverified deploy) |
| `UntrackedDatabase` | history is empty but the database already has tables, and `AllowExistingTables` is off; includes some table names |
| `UnverifiedDeploy` | a change deployed, its verify failed, and it couldn't be reverted (no revert script, or the revert failed); the row is left `running` |
| `HashMismatch` | an applied change differs from the package; includes `released` |
| `DatabaseAhead` | history has applied entries the package doesn't contain |
| `DevPackageRefused` | `DevPackagePolicy = refuse` |
| `TargetNotFound` | unknown target |
| `MissingVariable` | a package uses a variable with no value given and no default |
| `StepFailed` | a step errored; includes package, change, revision, script, step index, `source`, database error |
| `TransactionLeftOpen` | a script finished inside a transaction |
| `VerifyFailed` | re-verify failed with `VerifyFailurePolicy = error` |
| `RevertBlockedByDependents`, `NoRevertScript` | revert preconditions (checked for all rows before reverting any) |
| `LockLost` | the heartbeat found the lock row gone or owned by another token |

## Conformance tests

The Rust repository will host a shared conformance suite (planned): exploded packages built by the CLI, each with a `case.json` describing setup SQL, one or more runs, and the expected result and history rows, for example:

```json
{
  "engine": "postgres",
  "runs": [
    { "packages": ["core", "app"], "expect": { "result": "ok",
      "history": [ { "package": "core", "name": "create_users", "revision": 1, "type": "change", "status": "success" } ] } },
    { "packages": ["app-modified"], "expect": { "error": "HashMismatch" } }
  ]
}
```

Until that exists, client authors write packages by hand following [the package format](package-format.md). Writing them in this layout makes them easy to move into the shared suite later.

## Open points (feedback welcome)

- Whether `revert` should support cascading into dependents in clients, or stay CLI-only.
- Whether `Resolve` and `Unlock` should also be library APIs, or stay CLI-only.
- Default for `VerifyFailurePolicy` when used from a CLI wrapper versus embedded in an app.
