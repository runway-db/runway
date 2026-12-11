//! The CLI's database commands, run as a binary.

mod common;

use common::{project, write};
use std::path::Path;
use std::process::Command;

fn runway(root: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_runway"))
        .current_dir(root)
        .env_remove("DATABASE_URL")
        .args(args)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

fn base() -> tempfile::TempDir {
    let dir = project(&[
        ("runway.toml", "name = \"app\"\nengines = [\"sqlite\"]\n"),
        ("changes/a/change.toml", ""),
        ("changes/a/deploy.sql", "CREATE TABLE t (id int);\n"),
        ("changes/c/change.toml", "requires = [\"a\"]\n"),
        ("changes/c/deploy.sql", "ALTER TABLE t ADD COLUMN y int;\n"),
        ("tests/t.sql", "SELECT id FROM t WHERE id IS NULL;\n"),
    ]);
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "base"]);
    dir
}

#[test]
fn check_catches_order_dependence() {
    let dir = base();
    let root = dir.path();
    write(root, "changes/b/change.toml", "requires = [\"a\"]\n");
    write(
        root,
        "changes/b/deploy.sql",
        "ALTER TABLE t ADD COLUMN x int;\n",
    );
    let (ok, out) = runway(root, &["check", "--base", "HEAD"]);
    assert!(!ok, "{out}");
    assert!(out.contains("Schemas: DIFFERENT"), "{out}");

    write(
        root,
        "changes/b/deploy.sql",
        "CREATE TABLE other (id int);\n",
    );
    let (ok, out) = runway(root, &["check", "--base", "HEAD"]);
    assert!(ok, "{out}");
    assert!(out.contains("Schemas: identical"), "{out}");
}

#[test]
fn check_notices_edits_needing_a_rebase() {
    let dir = base();
    write(
        dir.path(),
        "changes/c/deploy.sql",
        "ALTER TABLE t ADD COLUMN y bigint;\n",
    );
    let (ok, out) = runway(dir.path(), &["check", "--base", "HEAD"]);
    assert!(ok, "{out}");
    assert!(out.contains("runway rebase"), "{out}");
}

#[test]
fn tests_fail_on_rows_or_errors() {
    let dir = base();
    let root = dir.path();
    let (ok, out) = runway(root, &["up", "-u", "sqlite://dev.db"]);
    assert!(ok, "{out}");
    let (ok, out) = runway(root, &["test", "-u", "sqlite://dev.db"]);
    assert!(ok && out.contains("1 passed, 0 failed"), "{out}");

    write(root, "tests/rows.sql", "SELECT 'bad' AS why;\n");
    write(root, "tests/error.sql", "SELECT nope FROM t;\n");
    let (ok, out) = runway(root, &["test", "-u", "sqlite://dev.db"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("returned 1 row(s)") && out.contains("no such column"),
        "{out}"
    );
    assert!(out.contains("1 passed, 2 failed"), "{out}");

    // Tests run inside a transaction that's rolled back.
    std::fs::remove_file(root.join("tests/rows.sql")).unwrap();
    write(
        root,
        "tests/a_insert.sql",
        "INSERT INTO t (id) VALUES (1);\n",
    );
    write(root, "tests/error.sql", "SELECT id FROM t WHERE id = 1;\n");
    let (ok, out) = runway(root, &["test", "-u", "sqlite://dev.db"]);
    assert!(ok, "{out}");
}

#[test]
fn up_fails_when_reverify_fails() {
    let dir = base();
    let root = dir.path();
    write(
        root,
        "changes/c/verify.sql",
        "SELECT y FROM t WHERE 1 = 0;\n",
    );
    let (ok, out) = runway(root, &["up", "-u", "sqlite://dev.db"]);
    assert!(ok, "{out}");
    // An independent change breaks c's verify.
    write(root, "changes/d/change.toml", "requires = [\"a\"]\n");
    write(
        root,
        "changes/d/deploy.sql",
        "ALTER TABLE t DROP COLUMN y;\n",
    );
    let (ok, out) = runway(root, &["up", "-u", "sqlite://dev.db"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("applied app:d") && out.contains("re-verify"),
        "{out}"
    );
}

#[test]
fn up_refuses_tables_without_history_unless_forced() {
    let dir = base();
    let root = dir.path();
    let db = root.join("dev.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE legacy (id int)")
        .unwrap();

    let (ok, out) = runway(root, &["up", "-u", "sqlite://dev.db"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("no Runway history") && out.contains("legacy"),
        "{out}"
    );

    let (ok, out) = runway(root, &["up", "-u", "sqlite://dev.db", "--force"]);
    assert!(ok, "{out}");

    // Once there's history, the guard is out of the way.
    let (ok, out) = runway(root, &["up", "-u", "sqlite://dev.db"]);
    assert!(ok, "{out}");
}

#[test]
fn baseline_takes_a_dev_package_policy() {
    let dir = base();
    let root = dir.path();
    let (ok, out) = runway(
        root,
        &[
            "baseline",
            "-u",
            "sqlite://dev.db",
            "--to",
            "a",
            "--no-verify",
            "--dev-packages",
            "refuse",
        ],
    );
    assert!(ok, "{out}");
    let (ok, out) = runway(
        root,
        &[
            "baseline",
            "-u",
            "sqlite://dev.db",
            "--to",
            "a",
            "--dev-packages",
            "sometimes",
        ],
    );
    assert!(!ok && out.contains("possible values"), "{out}");
}

#[test]
fn variables_come_from_the_environment_and_set() {
    let dir = project(&[
        ("runway.toml", "name = \"app\"\nengines = [\"sqlite\"]\n"),
        ("changes/a/change.toml", ""),
        (
            "changes/a/deploy.sql",
            "CREATE TABLE :\"table\" (id int);\n",
        ),
    ]);
    let root = dir.path();
    let up = |db: &str, set: &[&str]| {
        let mut args = vec!["up", "-u", db];
        args.extend(set);
        let out = Command::new(env!("CARGO_BIN_EXE_runway"))
            .current_dir(root)
            .env_remove("DATABASE_URL")
            .env("RUNWAY_SET_table", "from_env")
            .args(&args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let tables = |db: &str| -> Vec<String> {
        let conn = rusqlite::Connection::open(root.join(db)).unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE '\\_runway%' ESCAPE '\\'")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };

    up("sqlite://env.db", &[]);
    assert_eq!(tables("env.db"), ["from_env"]);

    up("sqlite://set.db", &["--set", "table=from_set"]);
    assert_eq!(tables("set.db"), ["from_set"]);
}
