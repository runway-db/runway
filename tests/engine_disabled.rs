//! Changes disabled for an engine (`[engine.X] enabled = false`) must not
//! appear in that engine's graph, package or plan locks.

use runway::package::format::SequenceEntry;
use runway::{DatabaseEngine, Package, load_project, package_migrations};
use std::fs;
use std::path::Path;
use test_log::test;

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// `create_users` runs everywhere; `pg_only` exists only for Postgres and
/// has no generic `deploy.sql`; plan `v1` targets both.
fn project_with_pg_only_change() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "runway.toml",
        "name = \"app\"\nengines = [\"postgres\", \"sqlite\"]\n",
    );
    write(root, "changes/create_users/change.toml", "");
    write(
        root,
        "changes/create_users/deploy.sql",
        "CREATE TABLE users (id int);\n",
    );
    write(
        root,
        "changes/pg_only/change.toml",
        "requires = [\"create_users\"]\n\n[engine.sqlite]\nenabled = false\n",
    );
    write(
        root,
        "changes/pg_only/deploy.postgres.sql",
        "CREATE EXTENSION IF NOT EXISTS citext;\n",
    );
    write(
        root,
        "plans/v1/plan.toml",
        "targets = [\"create_users\", \"pg_only\"]\n",
    );
    dir
}

fn names(project: &runway::build::Project, engine: DatabaseEngine) -> Vec<String> {
    project
        .build(&engine)
        .unwrap()
        .sequence
        .iter()
        .map(|n| n.name().to_string())
        .collect()
}

#[test]
fn disabled_change_is_excluded_from_that_engines_graph() {
    let dir = project_with_pg_only_change();
    let project = load_project(dir.path()).unwrap();

    assert_eq!(
        names(&project, DatabaseEngine::Sqlite),
        vec!["create_users", "v1"]
    );
    assert_eq!(
        names(&project, DatabaseEngine::Postgres),
        vec!["create_users", "pg_only", "v1"]
    );
}

#[test]
fn project_with_disabled_change_packages_for_every_engine() {
    let dir = project_with_pg_only_change();
    let out = dir.path().join("out.zip");
    package_migrations(dir.path(), &out, false).unwrap();

    let package = Package::load(&out).unwrap();
    let has = |engine| {
        package
            .engine(&engine)
            .unwrap()
            .metadata
            .sequence
            .iter()
            .any(|s: &SequenceEntry| s.name() == "pg_only")
    };
    assert!(!has(DatabaseEngine::Sqlite));
    assert!(has(DatabaseEngine::Postgres));
}

#[test]
fn locking_a_plan_skips_targets_disabled_for_an_engine() {
    let dir = project_with_pg_only_change();
    let mut project = load_project(dir.path()).unwrap();
    let lock = project.lock_plan("v1").unwrap();
    let locked = |engine| lock.engines[&engine].iter().any(|e| e.name == "pg_only");
    assert!(locked(DatabaseEngine::Postgres));
    assert!(!locked(DatabaseEngine::Sqlite));

    // The locked project must still package (lock integrity is verified).
    package_migrations(dir.path(), dir.path().join("out.zip"), false).unwrap();
}

#[test]
fn enabled_change_requiring_a_disabled_change_is_an_error() {
    let dir = project_with_pg_only_change();
    write(
        dir.path(),
        "changes/uses_citext/change.toml",
        "requires = [\"pg_only\"]\n",
    );
    write(dir.path(), "changes/uses_citext/deploy.sql", "SELECT 1;\n");
    let project = load_project(dir.path()).unwrap();

    let err = project
        .build(&DatabaseEngine::Sqlite)
        .unwrap_err()
        .to_string();
    assert!(err.contains("disabled"), "unexpected error: {err}");
}

#[test]
fn engine_directories_use_the_engine_name() {
    let dir = project_with_pg_only_change();
    let out = dir.path().join("exploded");
    package_migrations(dir.path(), &out, true).unwrap();
    assert!(out.join("engines/postgres/metadata.json").is_file());
    assert!(out.join("engines/sqlite/metadata.json").is_file());
    assert!(!out.join("engines/pg").exists());
}
