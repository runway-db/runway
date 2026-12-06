//! The migrator, end to end. SQLite always; Postgres when DATABASE_URL is set,
//! or in a container with the `integration-tests` feature.

mod common;

use common::{project, write};
use runway::Package;
use runway::adapters::SqliteAdapter;
use runway::build::{Project, build_in_memory};
use runway::migrate::adapter::{HistoryRow, Status};
use runway::migrate::{
    DevPackagePolicy, MigrateError, Migrator, Options, Target, VerifyFailurePolicy,
};
use std::path::Path;
use std::time::Duration;

fn app() -> tempfile::TempDir {
    project(&[
        (
            "runway.toml",
            "name = \"app\"\nengines = [\"postgres\", \"sqlite\"]\n",
        ),
        ("changes/users/change.toml", ""),
        (
            "changes/users/deploy.sql",
            "BEGIN;\nCREATE TABLE users (id int);\nCOMMIT;\n",
        ),
        ("changes/users/revert.sql", "DROP TABLE users;\n"),
        (
            "changes/users/verify.sql",
            "SELECT id FROM users WHERE 1 = 0;\n",
        ),
        ("changes/posts/change.toml", "requires = [\"users\"]\n"),
        ("changes/posts/deploy.sql", "CREATE TABLE posts (id int);\n"),
        ("changes/posts/revert.sql", "DROP TABLE posts;\n"),
        (
            "changes/posts/verify.sql",
            "SELECT id FROM posts WHERE 1 = 0;\n",
        ),
    ])
}

fn built(root: &Path) -> Package {
    build_in_memory(&Project::load(root).unwrap(), false).unwrap()
}

fn options() -> Options {
    Options {
        lock_timeout: Duration::from_millis(200),
        ..Options::default()
    }
}

/// Run `f` against a migrator over `conn` with the given packages.
fn with<R>(
    conn: &mut rusqlite::Connection,
    packages: &[&Package],
    options: Options,
    f: impl FnOnce(&mut Migrator<'_, SqliteAdapter<'_>>) -> R,
) -> R {
    let mut m =
        Migrator::new(SqliteAdapter::new(conn), packages.iter().copied()).with_options(options);
    f(&mut m)
}

fn apply(
    conn: &mut rusqlite::Connection,
    packages: &[&Package],
) -> Result<Vec<String>, MigrateError> {
    with(conn, packages, options(), |m| m.blocking().apply(None)).map(|r| r.entries)
}

fn history(conn: &mut rusqlite::Connection) -> Vec<HistoryRow> {
    with(conn, &[], options(), |m| m.blocking().history()).unwrap()
}

fn table_exists(conn: &rusqlite::Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |r| r.get::<_, i64>(0),
    )
    .unwrap()
        > 0
}

#[test]
fn applies_once_in_order() {
    let dir = app();
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    assert_eq!(
        apply(&mut conn, &[&pkg]).unwrap(),
        ["app:users", "app:posts"]
    );
    assert!(apply(&mut conn, &[&pkg]).unwrap().is_empty());
    let rows = history(&mut conn);
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| r.status == Status::Success && !r.baseline)
    );
}

#[test]
fn applies_up_to_a_target() {
    let dir = app();
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    let target = Target::new("app", "users");
    let entries = with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().apply(Some(&target))
    })
    .unwrap()
    .entries;
    assert_eq!(entries, ["app:users"]);
    assert!(!table_exists(&conn, "posts"));
    let err = with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().apply(Some(&Target::new("app", "nope")))
    })
    .unwrap_err();
    assert!(matches!(err, MigrateError::TargetNotFound { .. }), "{err}");
}

#[test]
fn a_failing_step_stops_the_run_and_is_recorded() {
    let dir = app();
    write(
        dir.path(),
        "changes/posts/deploy.sql",
        "CREATE TABLE posts (id int);\nSELECT * FROM missing;\n",
    );
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    let err = apply(&mut conn, &[&pkg]).unwrap_err();
    match &err {
        MigrateError::StepFailed(failure) => {
            assert_eq!((failure.change.as_str(), failure.step), ("posts", 2));
            assert_eq!(failure.source_location, "changes/posts/deploy.sql:2");
        }
        other => panic!("{other}"),
    }
    let rows = history(&mut conn);
    assert_eq!(rows[1].status, Status::Failed);
    assert!(rows[1].error.as_deref().unwrap().contains("missing"));

    // Fix it (unreleased, so editing is fine) and carry on.
    write(
        dir.path(),
        "changes/posts/deploy.sql",
        "DROP TABLE IF EXISTS posts;\nCREATE TABLE posts (id int);\n",
    );
    assert_eq!(
        apply(&mut conn, &[&built(dir.path())]).unwrap(),
        ["app:posts"]
    );
}

#[test]
fn a_script_leaving_a_transaction_open_fails() {
    let dir = app();
    write(
        dir.path(),
        "changes/posts/deploy.sql",
        "BEGIN;\nCREATE TABLE posts (id int);\n",
    );
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    let err = apply(&mut conn, &[&built(dir.path())]).unwrap_err();
    assert!(
        matches!(err, MigrateError::TransactionLeftOpen { .. }),
        "{err}"
    );
    assert!(!table_exists(&conn, "posts"), "rolled back");
    assert_eq!(history(&mut conn)[1].status, Status::Failed);
}

#[test]
fn modified_and_missing_changes_are_detected() {
    let dir = app();
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    apply(&mut conn, &[&built(dir.path())]).unwrap();

    write(
        dir.path(),
        "changes/users/deploy.sql",
        "CREATE TABLE users (id bigint);\n",
    );
    let err = apply(&mut conn, &[&built(dir.path())]).unwrap_err();
    assert!(err.to_string().contains("runway rebase"), "{err}");

    let dir = app();
    std::fs::remove_dir_all(dir.path().join("changes/posts")).unwrap();
    let err = apply(&mut conn, &[&built(dir.path())]).unwrap_err();
    assert!(matches!(err, MigrateError::DatabaseAhead { .. }), "{err}");
}

#[test]
fn reverts_newest_first_and_checks_before_reverting() {
    let dir = app();
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    apply(&mut conn, &[&pkg]).unwrap();

    let entries = with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().revert("app", Some("users"))
    })
    .unwrap()
    .entries;
    assert_eq!(entries, ["app:posts"]);
    assert!(!table_exists(&conn, "posts") && table_exists(&conn, "users"));

    // Re-apply, then remove a revert script: nothing may be reverted.
    apply(&mut conn, &[&pkg]).unwrap();
    std::fs::remove_file(dir.path().join("changes/users/revert.sql")).unwrap();
    let no_revert = built(dir.path());
    let err = with(&mut conn, &[&no_revert], options(), |m| {
        m.blocking().revert("app", None)
    })
    .unwrap_err();
    // The hash changed too, which is caught first; either way nothing ran.
    assert!(
        matches!(
            err,
            MigrateError::HashMismatch { .. } | MigrateError::NoRevertScript { .. }
        ),
        "{err}"
    );
    assert!(table_exists(&conn, "posts"));

    let entries = with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().revert("app", None)
    })
    .unwrap()
    .entries;
    assert_eq!(entries, ["app:posts", "app:users"]);
    assert!(!table_exists(&conn, "users"));
}

#[test]
fn interrupted_runs_need_resolving() {
    let dir = app();
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    apply(&mut conn, &[&pkg]).unwrap();
    conn.execute(
        "UPDATE _runway_history SET status = 'running' WHERE name = 'posts'",
        [],
    )
    .unwrap();
    let err = apply(&mut conn, &[&pkg]).unwrap_err();
    assert!(matches!(err, MigrateError::ResolveRequired { .. }), "{err}");

    with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().resolve("app", "posts", true)
    })
    .unwrap();
    assert!(apply(&mut conn, &[&pkg]).unwrap().is_empty());
}

#[test]
fn a_held_lock_blocks_and_can_be_removed() {
    let dir = app();
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    history(&mut conn); // creates the tables
    conn.execute(
        "INSERT INTO _runway_lock VALUES (1, 't', 'elsewhere', 42, 'test', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        [],
    )
    .unwrap();
    let err = apply(&mut conn, &[&pkg]).unwrap_err();
    assert!(err.to_string().contains("elsewhere (pid 42)"), "{err}");

    let held = with(&mut conn, &[], options(), |m| m.blocking().force_unlock()).unwrap();
    assert_eq!(held.unwrap().owner_host, "elsewhere");
    apply(&mut conn, &[&pkg]).unwrap();
}

#[test]
fn variables_come_from_options_or_defaults() {
    let dir = app();
    write(
        dir.path(),
        "changes/posts/deploy.sql",
        "CREATE TABLE posts (id int, who text DEFAULT :'who');\n",
    );
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    let err = apply(&mut conn, &[&pkg]).unwrap_err();
    assert!(matches!(err, MigrateError::MissingVariable { .. }), "{err}");
    assert!(
        history(&mut conn).is_empty(),
        "checked before running anything"
    );

    let mut opts = options();
    opts.vars.insert("who".into(), "it's me".into());
    with(&mut conn, &[&pkg], opts, |m| m.blocking().apply(None)).unwrap();
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'posts'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(sql.contains("DEFAULT 'it''s me'"), "{sql}");

    // A default in [vars] also works.
    let dir2 = app();
    write(
        dir2.path(),
        "runway.toml",
        "name = \"app\"\nengines = [\"sqlite\"]\n[vars]\nwho = \"nobody\"\n",
    );
    write(
        dir2.path(),
        "changes/posts/deploy.sql",
        "CREATE TABLE posts (id int, who text DEFAULT :'who');\n",
    );
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    apply(&mut conn, &[&built(dir2.path())]).unwrap();
}

#[test]
fn baseline_records_without_running() {
    let dir = app();
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    let target = Target::new("app", "users");

    // Verify fails on an empty database: nothing is recorded.
    let err = with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().baseline(&target)
    })
    .unwrap_err();
    assert!(matches!(err, MigrateError::VerifyFailed(_)), "{err}");
    assert!(history(&mut conn).is_empty());

    conn.execute_batch("CREATE TABLE users (id int)").unwrap();
    with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().baseline(&target)
    })
    .unwrap();
    let rows = history(&mut conn);
    assert!(rows.len() == 1 && rows[0].baseline && rows[0].applied());

    // The rest applies normally.
    assert_eq!(apply(&mut conn, &[&pkg]).unwrap(), ["app:posts"]);
}

#[test]
fn baseline_verifies_only_end_points() {
    // `rename` undoes what `users`' verify checks, as a later change may.
    let dir = app();
    write(
        dir.path(),
        "changes/rename/change.toml",
        "requires = [\"posts\"]\n",
    );
    write(
        dir.path(),
        "changes/rename/deploy.sql",
        "ALTER TABLE users RENAME COLUMN id TO user_id;\n",
    );
    write(
        dir.path(),
        "changes/rename/verify.sql",
        "SELECT user_id FROM users WHERE 1 = 0;\n",
    );
    let pkg = built(dir.path());
    let rename = pkg
        .engine(&runway::DatabaseEngine::Sqlite)
        .unwrap()
        .change("rename", 1)
        .unwrap();
    let requires: Vec<_> = rename
        .manifest
        .requires
        .iter()
        .flatten()
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(requires, ["posts"]);

    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE users (user_id int); CREATE TABLE posts (id int)")
        .unwrap();
    with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().baseline(&Target::new("app", "rename"))
    })
    .unwrap();
    assert_eq!(history(&mut conn).len(), 3);

    // The end point's own verify still runs.
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE users (id int); CREATE TABLE posts (id int)")
        .unwrap();
    let err = with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().baseline(&Target::new("app", "rename"))
    })
    .unwrap_err();
    assert!(matches!(err, MigrateError::VerifyFailed(_)), "{err}");
}

#[test]
fn change_requires_look_through_plans() {
    let dir = app();
    write(dir.path(), "plans/v1/plan.toml", "targets = [\"posts\"]\n");
    write(
        dir.path(),
        "changes/likes/change.toml",
        "requires = [\"@v1\"]\n",
    );
    write(
        dir.path(),
        "changes/likes/deploy.sql",
        "CREATE TABLE likes (id int);\n",
    );
    let pkg = built(dir.path());
    let likes = pkg
        .engine(&runway::DatabaseEngine::Sqlite)
        .unwrap()
        .change("likes", 1)
        .unwrap();
    let requires: Vec<_> = likes
        .manifest
        .requires
        .iter()
        .flatten()
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(requires, ["posts"]);
}

#[test]
fn reverify_reports_broken_end_points() {
    let dir = app();
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    apply(&mut conn, &[&pkg]).unwrap();
    conn.execute_batch("DROP TABLE posts").unwrap();

    let report = with(&mut conn, &[&pkg], options(), |m| m.blocking().apply(None)).unwrap();
    assert_eq!(report.verify_failures.len(), 1);

    let mut strict = options();
    strict.verify_failure_policy = VerifyFailurePolicy::Error;
    let err = with(&mut conn, &[&pkg], strict, |m| m.blocking().apply(None)).unwrap_err();
    assert!(matches!(err, MigrateError::VerifyFailed(_)), "{err}");
}

fn library(root: &Path) {
    write(
        root,
        "runway.toml",
        "name = \"auth\"\nengines = [\"postgres\", \"sqlite\"]\n",
    );
    write(root, "changes/accounts/change.toml", "");
    write(
        root,
        "changes/accounts/deploy.sql",
        "CREATE TABLE accounts (id int);",
    );
    write(root, "changes/accounts/revert.sql", "DROP TABLE accounts;");
}

#[test]
fn dependencies_run_first_and_block_reverts() {
    let dir = app();
    let root = dir.path();
    library(&root.join("auth"));
    write(
        root,
        "runway.toml",
        "name = \"app\"\nengines = [\"sqlite\"]\n[dependencies]\nauth = { path = \"auth\" }\n",
    );
    write(
        root,
        "changes/users/change.toml",
        "requires = [\"auth:accounts\"]\n",
    );
    let packages = runway::build::load_with_dependencies(&Project::load(root).unwrap()).unwrap();
    let refs: Vec<&Package> = packages.iter().collect();
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();

    let err = apply(&mut conn, &refs[..1]).unwrap_err();
    assert!(
        matches!(err, MigrateError::MissingDependency { .. }),
        "{err}"
    );

    // Targeting the library leaves the app alone.
    let entries = with(&mut conn, &refs, options(), |m| {
        m.blocking().apply(Some(&Target::new("auth", "accounts")))
    })
    .unwrap()
    .entries;
    assert_eq!(entries, ["auth:accounts"]);

    assert_eq!(apply(&mut conn, &refs).unwrap(), ["app:users", "app:posts"]);
    let err = with(&mut conn, &refs, options(), |m| {
        m.blocking().revert("auth", None)
    })
    .unwrap_err();
    assert!(
        matches!(err, MigrateError::RevertBlockedByDependents { .. }),
        "{err}"
    );
}

#[test]
fn dev_packages_can_be_refused_once_a_plan_is_applied() {
    let dir = app();
    write(dir.path(), "plans/v1/plan.toml", "targets = [\"users\"]\n");
    let mut project = Project::load(dir.path()).unwrap();
    project.lock_plan("v1").unwrap();
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    apply(&mut conn, &[&pkg]).unwrap();

    let mut refuse = options();
    refuse.dev_package_policy = DevPackagePolicy::Refuse;
    let err = with(&mut conn, &[&pkg], refuse, |m| m.blocking().apply(None)).unwrap_err();
    assert!(matches!(err, MigrateError::DevPackageRefused(_)), "{err}");
    let report = with(&mut conn, &[&pkg], options(), |m| m.blocking().apply(None)).unwrap();
    assert_eq!(report.warnings.len(), 1);
}

// --- Postgres --------------------------------------------------------------

fn pg_url() -> Option<String> {
    common::postgres_url()
}

/// The migration lock is database-wide, so Postgres tests take turns.
static PG: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn pg_turn() -> std::sync::MutexGuard<'static, ()> {
    PG.lock().unwrap_or_else(|e| e.into_inner())
}

/// A fresh schema per test, so tests don't see each other's tables.
fn pg_schema(client: &mut postgres::Client) -> String {
    let schema = format!(
        "runway_test_{}",
        std::process::id() as u64 * 1000 + rand_suffix()
    );
    client
        .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; SET search_path TO {schema}"))
        .unwrap();
    schema
}

fn rand_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

#[test]
fn postgres_apply_fail_revert() {
    let Some(url) = pg_url() else {
        eprintln!("no Postgres (DATABASE_URL or integration-tests); skipping");
        return;
    };
    let _turn = pg_turn();
    let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let schema = pg_schema(&mut client);
    let dir = app();
    write(
        dir.path(),
        "changes/posts/deploy.sql",
        "BEGIN;\nCREATE TABLE posts (id int);\nGRANT SELECT ON posts TO :\"role\";\nCOMMIT;\n",
    );
    let pkg = built(dir.path());

    let run = |client: &mut postgres::Client,
               opts: Options,
               f: &dyn Fn(
        &mut Migrator<'_, runway::adapters::PostgresAdapter<'_>>,
    ) -> Result<runway::migrate::Report, MigrateError>| {
        let adapter = runway::adapters::PostgresAdapter::new(client).history_schema(&schema);
        let mut m = Migrator::new(adapter, [&pkg]).with_options(opts);
        f(&mut m)
    };

    // The role doesn't exist: the GRANT fails inside the script's transaction.
    let mut opts = options();
    opts.vars.insert("role".into(), "no_such_role_xyz".into());
    let err = run(&mut client, opts, &|m| m.blocking().apply(None)).unwrap_err();
    assert!(
        matches!(&err, MigrateError::StepFailed(f) if f.step == 3),
        "{err}"
    );
    let exists: bool = client
        .query_one("SELECT to_regclass('posts') IS NOT NULL", &[])
        .unwrap()
        .get(0);
    assert!(!exists, "the failed transaction was rolled back");

    let mut opts = options();
    opts.vars.insert("role".into(), "PUBLIC".into());
    // "PUBLIC" quoted is a role name, not the keyword; use the current user.
    let me: String = client.query_one("SELECT current_user", &[]).unwrap().get(0);
    opts.vars.insert("role".into(), me);
    let report = run(&mut client, opts.clone(), &|m| m.blocking().apply(None)).unwrap();
    assert_eq!(report.entries, ["app:posts"]);

    let report = run(&mut client, opts, &|m| m.blocking().revert("app", None)).unwrap();
    assert_eq!(report.entries, ["app:posts", "app:users"]);
    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .unwrap();
}

#[test]
fn postgres_history_schema_is_created_and_kept_apart() {
    let Some(url) = pg_url() else { return };
    let _turn = pg_turn();
    let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let schema = pg_schema(&mut client);
    let history = format!("{schema}_history");
    let pkg = built(app().path());

    let adapter = runway::adapters::PostgresAdapter::new(&mut client).history_schema(&history);
    let mut m = Migrator::new(adapter, [&pkg]).with_options(options());
    m.blocking().apply(None).unwrap();
    let row = client
        .query_one(
            "SELECT to_regclass(format('%I._runway_history', $1::text)) IS NOT NULL,
                    to_regclass('_runway_history') IS NULL,
                    to_regclass('users') IS NOT NULL",
            &[&history],
        )
        .unwrap();
    assert_eq!(
        (
            row.get::<_, bool>(0),
            row.get::<_, bool>(1),
            row.get::<_, bool>(2)
        ),
        (true, true, true),
        "history in its own schema; the app's tables in the app's"
    );

    // A history visible on the search_path (e.g. from runway 0.1.0, which kept
    // it there) stops a run that would start a second one elsewhere.
    client
        .batch_execute(&format!(
            "ALTER TABLE \"{history}\"._runway_history SET SCHEMA {schema};
             ALTER TABLE \"{history}\"._runway_lock SET SCHEMA {schema};"
        ))
        .unwrap();
    let adapter = runway::adapters::PostgresAdapter::new(&mut client).history_schema(&history);
    let mut m = Migrator::new(adapter, [&pkg]).with_options(options());
    let err = m.blocking().apply(None).unwrap_err().to_string();
    assert!(
        err.contains(&format!("history is in schema `{schema}`")),
        "{err}"
    );
    // Pointing at it carries on where it left off.
    let adapter = runway::adapters::PostgresAdapter::new(&mut client).history_schema(&schema);
    let mut m = Migrator::new(adapter, [&pkg]).with_options(options());
    assert!(m.blocking().apply(None).unwrap().entries.is_empty());

    client
        .batch_execute(&format!(
            "DROP SCHEMA {schema} CASCADE; DROP SCHEMA \"{history}\" CASCADE"
        ))
        .unwrap();
}

#[test]
fn postgres_restrict_history_revokes_default_privileges() {
    let Some(url) = pg_url() else { return };
    let _turn = pg_turn();
    let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let schema = pg_schema(&mut client);
    let role = format!("{schema}_app");
    // What an app's migrations often do: give its role every new table.
    client
        .batch_execute(&format!(
            "CREATE ROLE {role};
             ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT ALL ON TABLES TO {role};
             ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} GRANT ALL ON SEQUENCES TO {role};
             GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO PUBLIC;"
        ))
        .unwrap();
    let pkg = built(app().path());
    let can = |client: &mut postgres::Client| -> (bool, bool, bool) {
        let row = client
            .query_one(
                &format!(
                    "SELECT has_table_privilege('{role}', '{schema}._runway_history', 'INSERT'),
                            has_table_privilege('{role}', '{schema}._runway_lock', 'DELETE'),
                            has_sequence_privilege('{role}', '{schema}._runway_history_id_seq', 'USAGE')"
                ),
                &[],
            )
            .unwrap();
        (row.get(0), row.get(1), row.get(2))
    };

    // History in the app's schema, unrestricted: the app's role can write it.
    let adapter = runway::adapters::PostgresAdapter::new(&mut client).history_schema(&schema);
    Migrator::new(adapter, [&pkg])
        .with_options(options())
        .blocking()
        .apply(None)
        .unwrap();
    assert_eq!(can(&mut client), (true, true, true));

    // Restricted: every run takes those privileges away again.
    let adapter = runway::adapters::PostgresAdapter::new(&mut client)
        .history_schema(&schema)
        .restrict_history(true);
    Migrator::new(adapter, [&pkg])
        .with_options(options())
        .blocking()
        .apply(None)
        .unwrap();
    assert_eq!(can(&mut client), (false, false, false));
    let public: bool = client
        .query_one(
            &format!("SELECT has_table_privilege('public', '{schema}._runway_history', 'SELECT')"),
            &[],
        )
        .map(|r| r.get(0))
        .unwrap_or(false);
    assert!(!public);

    client
        .batch_execute(&format!(
            "DROP SCHEMA {schema} CASCADE; DROP OWNED BY {role}; DROP ROLE {role}"
        ))
        .unwrap();
}

#[test]
fn postgres_lock_is_exclusive() {
    let Some(url) = pg_url() else { return };
    let _turn = pg_turn();
    let mut holder = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let mut other = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let schema = pg_schema(&mut holder);
    other
        .batch_execute(&format!("SET search_path TO {schema}"))
        .unwrap();
    let dir = app();
    let pkg = built(dir.path());

    holder
        .batch_execute(&format!(
            "SELECT pg_advisory_lock({})",
            0x5255_4E57_4159_0000_i64
        ))
        .unwrap();
    let adapter = runway::adapters::PostgresAdapter::new(&mut other).history_schema(&schema);
    let mut m = Migrator::new(adapter, [&pkg]).with_options(options());
    let err = m.blocking().apply(None).unwrap_err();
    assert!(matches!(err, MigrateError::LockHeld(_)), "{err}");
    holder
        .batch_execute(&format!(
            "SELECT pg_advisory_unlock({})",
            0x5255_4E57_4159_0000_i64
        ))
        .unwrap();
    m.blocking().apply(None).unwrap();
    drop(m);
    holder
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
// The guard only makes Postgres tests take turns; nothing else awaits it.
#[allow(clippy::await_holding_lock)]
async fn tokio_postgres_runs_on_a_multithreaded_runtime() {
    let Some(url) = pg_url() else { return };
    let _turn = pg_turn();
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let schema = format!("runway_test_tokio_{}", std::process::id());
    client
        .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; SET search_path TO {schema}"))
        .await
        .unwrap();
    let dir = app();
    let pkg = built(dir.path());

    // Spawning requires the migrator's futures to be Send.
    let entries = tokio::spawn(async move {
        let adapter = runway::adapters::TokioPostgresAdapter::new(&client).history_schema(&schema);
        let mut m = Migrator::new(adapter, [&pkg]).with_options(options());
        let entries = m.apply(None).await.unwrap().entries;
        client
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
        entries
    })
    .await
    .unwrap();
    assert_eq!(entries, ["app:users", "app:posts"]);
}

/// A project whose one change bulk-loads `rows` rows with `\\copy`, from a
/// script without `BEGIN`, so the client wraps the copy itself.
fn copy_project(rows: usize, bad_row: Option<usize>) -> tempfile::TempDir {
    let mut csv = String::from("id,label\n");
    for i in 1..=rows {
        if Some(i) == bad_row {
            csv.push_str(&format!("{i},\n")); // NULL into a NOT NULL column
        } else {
            csv.push_str(&format!("{i},\"label, number {i}\"\n"));
        }
    }
    let dir = project(&[
        (
            "runway.toml",
            "name = \"bulk\"\nengines = [\"postgres\", \"sqlite\"]\n",
        ),
        ("changes/items/change.toml", ""),
        (
            "changes/items/deploy.sql",
            "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL);\n\\copy items (id, label) from 'data/items.csv' with (format csv, header true)\n",
        ),
        ("changes/items/revert.sql", "DROP TABLE items;\n"),
    ]);
    write(dir.path(), "changes/items/data/items.csv", &csv);
    dir
}

#[test]
fn copy_loads_rows_and_a_bad_row_loads_nothing() {
    let dir = copy_project(2000, None);
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    apply(&mut conn, &[&built(dir.path())]).unwrap();
    let (count, label): (i64, String) = conn
        .query_row(
            "SELECT count(*), max(label) FROM items WHERE id = 2000",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((count, label.as_str()), (1, "label, number 2000"));
    assert_eq!(
        conn.query_row("SELECT count(*) FROM items", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2000
    );

    let dir = copy_project(100, Some(42));
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    let err = apply(&mut conn, &[&built(dir.path())]).unwrap_err();
    let MigrateError::StepFailed(failure) = err else {
        panic!("expected StepFailed, got {err:?}");
    };
    // Line 43: the header is line 1.
    assert!(
        failure.error.contains("data/items.csv line 43"),
        "{}",
        failure.error
    );
    assert!(conn.is_autocommit(), "the copy's own transaction is closed");
    assert_eq!(
        conn.query_row("SELECT count(*) FROM items", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn copy_data_is_packaged_and_hashed() {
    let dir = copy_project(3, None);
    let before = built(dir.path());
    let engine = runway::DatabaseEngine::Sqlite;
    let data = before
        .read_change_file(&engine, "items", 1, "data/items.csv")
        .unwrap();
    assert!(data.starts_with(b"id,label\n1,"));
    let hash = |p: &Package| {
        p.engine(&engine)
            .unwrap()
            .change("items", 1)
            .unwrap()
            .manifest
            .hash
            .clone()
    };

    write(
        dir.path(),
        "changes/items/data/items.csv",
        "id,label\n1,other\n",
    );
    assert_ne!(hash(&before), hash(&built(dir.path())));
}

#[tokio::test(flavor = "multi_thread")]
// The guard only makes Postgres tests take turns; nothing else awaits it.
#[allow(clippy::await_holding_lock)]
async fn tokio_postgres_copies_in_chunks() {
    let Some(url) = pg_url() else { return };
    let _turn = pg_turn();
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let schema = format!("runway_test_tokio_copy_{}", std::process::id());
    client
        .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; SET search_path TO {schema}"))
        .await
        .unwrap();
    // About 150 KiB: more than one chunk.
    let dir = copy_project(6000, None);
    let pkg = built(dir.path());
    let adapter = runway::adapters::TokioPostgresAdapter::new(&client).history_schema(&schema);
    let mut m = Migrator::new(adapter, [&pkg]).with_options(options());
    m.apply(None).await.unwrap();
    let row = client
        .query_one("SELECT count(*), max(id) FROM items", &[])
        .await
        .unwrap();
    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    assert_eq!((row.get::<_, i64>(0), row.get::<_, i32>(1)), (6000, 6000));
}

#[test]
fn revisions_apply_in_order_and_revert_one_at_a_time() {
    let dir = project(&[
        ("runway.toml", "name = \"app\"\nengines = [\"sqlite\"]\n"),
        ("changes/view/change.toml", ""),
        (
            "changes/view/deploy.sql",
            "CREATE VIEW v AS SELECT 1 AS x;\n",
        ),
        ("changes/view/revert.sql", "DROP VIEW v;\n"),
        ("plans/v1/plan.toml", "targets = [\"view\"]\n"),
    ]);
    let root = dir.path();
    Project::load(root).unwrap().lock_plan("v1").unwrap();
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    apply(&mut conn, &[&built(root)]).unwrap();

    Project::load(root).unwrap().rework("view").unwrap();
    write(
        root,
        "changes/view/deploy.sql",
        "DROP VIEW v;\nCREATE VIEW v AS SELECT 2 AS x;\n",
    );
    // The prefilled revert is revision 1's deploy; SQLite needs a DROP first.
    let revert = std::fs::read_to_string(root.join("changes/view/revert.sql")).unwrap();
    assert!(revert.contains("CREATE VIEW v AS SELECT 1 AS x;"));
    write(
        root,
        "changes/view/revert.sql",
        &format!("DROP VIEW v;\n{revert}"),
    );
    let pkg = built(root);
    assert_eq!(apply(&mut conn, &[&pkg]).unwrap(), ["app:view"]);
    let x: i64 = conn.query_row("SELECT x FROM v", [], |r| r.get(0)).unwrap();
    assert_eq!(x, 2);
    let rows = history(&mut conn);
    assert_eq!(
        rows.iter()
            .map(|r| (r.name.as_str(), r.revision))
            .collect::<Vec<_>>(),
        [("view", 1), ("v1", 0), ("view", 2)]
    );

    // Reverting revision 2 runs its revert (revision 1's deploy) only.
    let entries = with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().revert("app", Some("@v1"))
    })
    .unwrap()
    .entries;
    assert_eq!(entries, ["app:view"]);
    let x: i64 = conn.query_row("SELECT x FROM v", [], |r| r.get(0)).unwrap();
    assert_eq!(x, 1);

    // A fresh database runs every revision.
    let mut fresh = rusqlite::Connection::open_in_memory().unwrap();
    assert_eq!(
        apply(&mut fresh, &[&pkg]).unwrap(),
        ["app:view", "app:@v1", "app:view"]
    );
}

fn git(root: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
}

#[test]
fn rebase_finds_old_revert_scripts_in_git() {
    use runway::build::rebase::plan_rebase;
    let dir = app();
    let root = dir.path();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    apply(&mut conn, &[&built(root)]).unwrap();

    // Edit users, revert script included, and commit.
    write(
        root,
        "changes/users/deploy.sql",
        "CREATE TABLE users (id int, name text);\n",
    );
    write(
        root,
        "changes/users/revert.sql",
        "DROP TABLE IF EXISTS users;\n",
    );
    git(root, &["commit", "-q", "-am", "edit"]);

    let project = Project::load(root).unwrap();
    let pkg = built(root);
    let err = apply(&mut conn, &[&pkg]).unwrap_err();
    assert!(err.to_string().contains("runway rebase"), "{err}");

    let rows = history(&mut conn);
    let plan = plan_rebase(&project, &pkg, &runway::DatabaseEngine::Sqlite, &rows).unwrap();
    assert_eq!(plan.modified, ["users"]);
    let reverted: Vec<(&str, Option<&str>)> = plan
        .reverts
        .iter()
        .map(|r| (r.row.name.as_str(), r.source.as_deref()))
        .collect();
    assert_eq!(reverted[0], ("posts", Some("current")));
    assert_eq!(reverted[1].0, "users");
    assert_ne!(
        reverted[1].1,
        Some("current"),
        "the old revert came from git"
    );

    let report = with(&mut conn, &[&pkg], options(), |m| {
        m.blocking().rebase_revert(&plan.rows())
    })
    .unwrap();
    assert_eq!(report.entries, ["app:posts", "app:users"]);
    assert_eq!(
        apply(&mut conn, &[&pkg]).unwrap(),
        ["app:users", "app:posts"]
    );
    conn.execute_batch("SELECT name FROM users").unwrap();

    // Nothing left to rebase.
    let rows = history(&mut conn);
    assert!(
        plan_rebase(&project, &pkg, &runway::DatabaseEngine::Sqlite, &rows)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn rebase_refuses_released_changes() {
    use runway::build::rebase::plan_rebase;
    let dir = app();
    let root = dir.path();
    write(root, "plans/v1/plan.toml", "targets = [\"users\"]\n");
    Project::load(root).unwrap().lock_plan("v1").unwrap();
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    apply(&mut conn, &[&built(root)]).unwrap();

    // Edit posts (unreleased) but pretend users' row differs too.
    conn.execute(
        "UPDATE _runway_history SET hash = 'x' WHERE name = 'users'",
        [],
    )
    .unwrap();
    let project = Project::load(root).unwrap();
    let rows = history(&mut conn);
    let err = plan_rebase(
        &project,
        &built(root),
        &runway::DatabaseEngine::Sqlite,
        &rows,
    )
    .unwrap_err();
    assert!(err.contains("released"), "{err}");
}

#[test]
fn packages_must_name_changes_they_have() {
    let dir = app();
    let out = tempfile::tempdir().unwrap();
    let pkg = out.path().join("pkg");
    runway::build::package(
        dir.path(),
        &pkg,
        runway::build::PackageOptions {
            exploded: true,
            release: false,
        },
    )
    .unwrap();
    Package::load(&pkg).unwrap();

    let path = pkg.join("engines/sqlite/changes/posts@1/change.json");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("\"users\"", "\"nobody\"")).unwrap();
    let Err(err) = Package::load(&pkg) else {
        panic!("loaded a package naming an unknown change");
    };
    assert!(
        matches!(err, runway::errors::PackageError::UnknownChange { ref name, .. } if name == "nobody"),
        "{err}"
    );
}

#[test]
fn a_failed_verify_whose_revert_fails_needs_resolving() {
    let dir = app();
    write(
        dir.path(),
        "changes/probe/change.toml",
        "requires = [\"posts\"]\n",
    );
    write(
        dir.path(),
        "changes/probe/deploy.sql",
        "CREATE TABLE probe (id int);\n",
    );
    write(
        dir.path(),
        "changes/probe/verify.sql",
        "SELECT id FROM marker WHERE 1 = 0;\n",
    );
    write(
        dir.path(),
        "changes/probe/revert.sql",
        "DROP TABLE nothing_here;\n",
    );
    let pkg = built(dir.path());
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();

    let err = apply(&mut conn, &[&pkg]).unwrap_err();
    let MigrateError::UnverifiedDeploy { revert, .. } = &err else {
        panic!("{err}");
    };
    assert!(revert.is_some(), "{err}");
    assert!(err.to_string().contains("reverting it failed too"), "{err}");
    let probe = history(&mut conn).into_iter().last().unwrap();
    assert_eq!(probe.status, Status::Running);
    assert!(probe.error.unwrap().contains("verify failed"));

    let err = apply(&mut conn, &[&pkg]).unwrap_err();
    assert!(matches!(err, MigrateError::ResolveRequired { .. }), "{err}");
}
