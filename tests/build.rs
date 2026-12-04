//! Building projects: ordering, plans and locks, hashing, packaging.

mod common;

use common::{project, write};
use runway::DatabaseEngine::{self, Postgres, Sqlite};
use runway::Package;
use runway::build::{BuildError, Node, PackageOptions, Project, check_package, package};
use runway::package::format::{Requirement, SequenceEntry, Sql};
use std::path::Path;

const DEV: PackageOptions = PackageOptions {
    exploded: false,
    release: false,
};
const EXPLODED: PackageOptions = PackageOptions {
    exploded: true,
    release: false,
};
const RELEASE: PackageOptions = PackageOptions {
    exploded: false,
    release: true,
};

/// a ← b ← c, plus d standing alone; plan v1 targets b.
fn sample() -> tempfile::TempDir {
    project(&[
        (
            "runway.toml",
            "name = \"app\"\nengines = [\"postgres\", \"sqlite\"]\n",
        ),
        ("changes/a/change.toml", "description = \"first\"\n"),
        ("changes/a/deploy.sql", "CREATE TABLE a (id int);\n"),
        ("changes/a/revert.sql", "DROP TABLE a;\n"),
        ("changes/a/verify.sql", "SELECT id FROM a WHERE false;\n"),
        ("changes/b/change.toml", "requires = [\"a\"]\n"),
        ("changes/b/deploy.sql", "CREATE TABLE b (id int);\n"),
        ("changes/c/change.toml", "requires = [\"b\"]\n"),
        ("changes/c/deploy.sql", "CREATE TABLE c (id int);\n"),
        ("changes/c/verify.sql", "SELECT id FROM c WHERE false;\n"),
        ("changes/d/change.toml", ""),
        ("changes/d/deploy.sql", "CREATE TABLE d (id int);\n"),
        ("plans/v1/plan.toml", "targets = [\"b\"]\n"),
    ])
}

fn order(root: &Path, engine: DatabaseEngine) -> Vec<String> {
    Project::load(root)
        .unwrap()
        .build(&engine)
        .unwrap()
        .sequence
        .iter()
        .map(ToString::to_string)
        .collect()
}

fn hash(root: &Path, change: &str) -> String {
    Project::load(root)
        .unwrap()
        .build(&Postgres)
        .unwrap()
        .changes[change]
        .hash
        .clone()
}

#[test]
fn orders_by_requirements_then_name() {
    let dir = sample();
    assert_eq!(order(dir.path(), Postgres), ["a", "d", "b", "@v1", "c"]);
}

#[test]
fn requiring_a_plan_runs_after_it() {
    let dir = sample();
    write(
        dir.path(),
        "changes/e/change.toml",
        "requires = [\"@v1\"]\n",
    );
    write(dir.path(), "changes/e/deploy.sql", "SELECT 1;");
    let order = order(dir.path(), Postgres);
    let pos = |n: &str| order.iter().position(|x| x == n).unwrap();
    assert!(pos("@v1") < pos("e"));
}

#[test]
fn cycles_and_missing_requirements_are_errors() {
    let dir = sample();
    write(dir.path(), "changes/a/change.toml", "requires = [\"c\"]\n");
    let err = Project::load(dir.path())
        .unwrap()
        .build(&Postgres)
        .unwrap_err();
    assert!(matches!(err, BuildError::Cycle(_)), "{err}");

    let dir = sample();
    write(
        dir.path(),
        "changes/a/change.toml",
        "requires = [\"nope\"]\n",
    );
    let err = Project::load(dir.path())
        .unwrap()
        .build(&Postgres)
        .unwrap_err();
    assert!(
        matches!(err, BuildError::MissingRequirement { .. }),
        "{err}"
    );
}

#[test]
fn reworks_is_gone() {
    let dir = sample();
    write(dir.path(), "changes/b/change.toml", "reworks = \"a\"\n");
    let err = Project::load(dir.path()).unwrap_err().to_string();
    assert!(err.contains("unknown field `reworks`"), "{err}");
}

#[test]
fn project_name_is_required() {
    let dir = sample();
    write(dir.path(), "runway.toml", "engines = [\"postgres\"]\n");
    let err = Project::load(dir.path()).unwrap_err().to_string();
    assert!(
        err.contains("name = \\\"app\\\"") || err.contains("name = \"app\""),
        "{err}"
    );
}

#[test]
fn hash_ignores_cosmetics_and_line_endings() {
    let dir = sample();
    let before = hash(dir.path(), "a");
    write(
        dir.path(),
        "changes/a/change.toml",
        "description = \"reworded\"\n",
    );
    write(
        dir.path(),
        "changes/a/deploy.sql",
        "CREATE TABLE a (id int);\r\n",
    );
    assert_eq!(hash(dir.path(), "a"), before);
}

#[test]
fn hash_covers_scripts_and_requirements() {
    let dir = sample();
    let before = hash(dir.path(), "d");
    write(dir.path(), "changes/d/change.toml", "requires = [\"a\"]\n");
    let with_requirement = hash(dir.path(), "d");
    assert_ne!(with_requirement, before);
    write(dir.path(), "changes/d/verify.sql", "SELECT 1;");
    assert_ne!(hash(dir.path(), "d"), with_requirement);
}

#[test]
fn hash_ignores_variable_values() {
    let dir = sample();
    write(
        dir.path(),
        "changes/d/deploy.sql",
        "GRANT SELECT ON d TO :\"app_role\";",
    );
    let before = hash(dir.path(), "d");
    write(
        dir.path(),
        "runway.toml",
        "name = \"app\"\nengines = [\"postgres\", \"sqlite\"]\n[vars]\napp_role = \"web\"\n",
    );
    assert_eq!(hash(dir.path(), "d"), before);
}

#[test]
fn locking_records_ordered_entries_per_engine() {
    let dir = sample();
    let mut project = Project::load(dir.path()).unwrap();
    let lock = project.lock_plan("v1").unwrap();
    let names: Vec<_> = lock.engines[&Postgres].iter().map(|e| &e.name).collect();
    assert_eq!(names, ["a", "b"]);
    assert!(lock.engines.contains_key(&Sqlite));

    let text = std::fs::read_to_string(dir.path().join("plans/v1/plan.lock")).unwrap();
    assert!(text.contains("format = 2"), "{text}");
    assert!(text.contains("[[engines.postgres]]"), "{text}");

    // The lock is reloaded and the released changes are marked.
    let build = Project::load(dir.path()).unwrap().build(&Postgres).unwrap();
    assert!(build.changes["a"].released && build.changes["b"].released);
    assert!(!build.changes["c"].released && !build.changes["d"].released);
}

#[test]
fn modifying_a_released_change_fails() {
    let dir = sample();
    Project::load(dir.path()).unwrap().lock_plan("v1").unwrap();
    write(
        dir.path(),
        "changes/a/deploy.sql",
        "CREATE TABLE a (id bigint);\n",
    );
    let err = Project::load(dir.path())
        .unwrap()
        .build(&Postgres)
        .unwrap_err();
    assert!(err.to_string().contains("modified after release"), "{err}");
}

#[test]
fn adding_unreleased_changes_keeps_locks_valid() {
    let dir = sample();
    Project::load(dir.path()).unwrap().lock_plan("v1").unwrap();
    // A new root that sorts first, and a new change after the plan.
    write(dir.path(), "changes/0_first/change.toml", "");
    write(dir.path(), "changes/0_first/deploy.sql", "SELECT 1;");
    write(
        dir.path(),
        "changes/z/change.toml",
        "requires = [\"@v1\"]\n",
    );
    write(dir.path(), "changes/z/deploy.sql", "SELECT 1;");
    Project::load(dir.path()).unwrap().build(&Postgres).unwrap();
}

#[test]
fn a_new_requirement_inside_a_released_plan_fails() {
    let dir = sample();
    Project::load(dir.path()).unwrap().lock_plan("v1").unwrap();
    write(dir.path(), "changes/x/change.toml", "");
    write(dir.path(), "changes/x/deploy.sql", "SELECT 1;");
    write(
        dir.path(),
        "changes/b/change.toml",
        "requires = [\"a\", \"x\"]\n",
    );
    let err = Project::load(dir.path())
        .unwrap()
        .build(&Postgres)
        .unwrap_err();
    assert!(matches!(err, BuildError::LockMismatch { .. }), "{err}");
}

#[test]
fn child_plans_lock_only_their_own_changes() {
    let dir = sample();
    write(
        dir.path(),
        "plans/v2/plan.toml",
        "parent = \"v1\"\ntargets = [\"c\"]\n",
    );
    let mut project = Project::load(dir.path()).unwrap();
    let err = project.lock_plan("v2").unwrap_err();
    assert!(err.to_string().contains("must be locked first"), "{err}");

    project.lock_plan("v1").unwrap();
    let lock = project.lock_plan("v2").unwrap();
    let names: Vec<_> = lock.engines[&Postgres].iter().map(|e| &e.name).collect();
    assert_eq!(names, ["c"]);
}

#[test]
fn relocking_adds_new_engines_only() {
    let dir = sample();
    write(
        dir.path(),
        "runway.toml",
        "name = \"app\"\nengines = [\"postgres\"]\n",
    );
    Project::load(dir.path()).unwrap().lock_plan("v1").unwrap();
    write(
        dir.path(),
        "runway.toml",
        "name = \"app\"\nengines = [\"postgres\", \"sqlite\"]\n",
    );
    let err = Project::load(dir.path())
        .unwrap()
        .build(&Sqlite)
        .unwrap_err();
    assert!(err.to_string().contains("never locked for sqlite"), "{err}");
    let lock = Project::load(dir.path()).unwrap().lock_plan("v1").unwrap();
    assert!(lock.engines.contains_key(&Sqlite));
}

#[test]
fn v1_locks_get_a_helpful_error() {
    let dir = sample();
    write(
        dir.path(),
        "plans/v1/plan.lock",
        "name = \"v1\"\n[engines.postgres]\na = \"abc\"\n",
    );
    let err = Project::load(dir.path()).unwrap_err().to_string();
    assert!(err.contains("Runway 0.1"), "{err}");
}

#[test]
fn package_layout_and_contents() {
    let dir = sample();
    write(
        dir.path(),
        "changes/d/deploy.sql",
        "GRANT SELECT ON d TO :\"app_role\";",
    );
    let out = dir.path().join("pkg");
    package(dir.path(), &out, EXPLODED).unwrap();

    for file in [
        "package.json",
        "engines/postgres/metadata.json",
        "engines/postgres/changes/a@1/change.json",
        "engines/postgres/changes/a@1/deploy.json",
        "engines/postgres/changes/a@1/revert.json",
        "engines/postgres/plans/v1/plan.json",
        "engines/sqlite/changes/d@1/deploy.json",
    ] {
        assert!(out.join(file).is_file(), "missing {file}");
    }
    assert!(
        !out.join("engines/postgres/changes/b@1/revert.json")
            .exists()
    );

    let package = Package::load(&out).unwrap();
    assert_eq!(package.name(), "app");
    assert!(!package.manifest().release);
    assert_eq!(package.manifest().vars.len(), 1);
    let pg = package.engine(&Postgres).unwrap();
    let names: Vec<_> = pg
        .metadata
        .sequence
        .iter()
        .map(SequenceEntry::name)
        .collect();
    assert_eq!(names, ["a", "d", "b", "v1", "c"]);
    assert!(
        pg.metadata.sequence[4]
            == SequenceEntry::Change {
                name: "c".into(),
                revision: 1,
                released: false
            }
    );
    // c is the only unreleased end point with a verify script.
    let verify: Vec<_> = pg
        .metadata
        .verify_after
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(verify, ["c"]);

    let d = pg.change("d", 1).unwrap();
    assert!(matches!(d.deploy.steps[0].sql, Some(Sql::Parts(_))));
    assert_eq!(d.deploy.steps[0].source.file, "changes/d/deploy.sql");
}

#[test]
fn packages_are_reproducible() {
    let dir = sample();
    let (a, b) = (dir.path().join("a.zip"), dir.path().join("b.zip"));
    package(dir.path(), &a, DEV).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    package(dir.path(), &b, DEV).unwrap();
    assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
}

#[test]
fn check_detects_out_of_date_packages() {
    let dir = sample();
    let out = dir.path().join("pkg");
    package(dir.path(), &out, EXPLODED).unwrap();
    check_package(dir.path(), &out, EXPLODED).unwrap();

    write(
        dir.path(),
        "changes/d/deploy.sql",
        "CREATE TABLE d (id bigint);\n",
    );
    let err = check_package(dir.path(), &out, EXPLODED)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("changed: engines/postgres/changes/d@1/deploy.json"),
        "{err}"
    );

    // Re-packaging into the same directory removes stale files.
    std::fs::remove_dir_all(dir.path().join("changes/d")).unwrap();
    package(dir.path(), &out, EXPLODED).unwrap();
    assert!(!out.join("engines/postgres/changes/d@1").exists());
    check_package(dir.path(), &out, EXPLODED).unwrap();

    // Zips are checked too.
    let zip = dir.path().join("pkg.zip");
    package(dir.path(), &zip, DEV).unwrap();
    check_package(dir.path(), &zip, DEV).unwrap();
}

#[test]
fn refuses_to_overwrite_a_non_package_directory() {
    let dir = sample();
    write(dir.path(), "out/notes.txt", "mine");
    let err = package(dir.path(), dir.path().join("out"), EXPLODED).unwrap_err();
    assert!(err.to_string().contains("refusing"), "{err}");
}

#[test]
fn release_requires_everything_locked() {
    let dir = sample();
    let out = dir.path().join("r.zip");
    let err = package(dir.path(), &out, RELEASE).unwrap_err().to_string();
    assert!(err.contains("isn't in a locked plan"), "{err}");

    write(
        dir.path(),
        "plans/v2/plan.toml",
        "parent = \"v1\"\ntargets = [\"c\", \"d\"]\n",
    );
    let mut project = Project::load(dir.path()).unwrap();
    project.lock_plan("v1").unwrap();
    project.lock_plan("v2").unwrap();
    package(dir.path(), &out, RELEASE).unwrap();
    assert!(Package::load(&out).unwrap().manifest().release);
}

fn library(root: &Path) {
    write(
        root,
        "runway.toml",
        "name = \"auth\"\nengines = [\"postgres\", \"sqlite\"]\n",
    );
    write(root, "changes/users/change.toml", "");
    write(
        root,
        "changes/users/deploy.sql",
        "CREATE TABLE users (id int);",
    );
    write(root, "plans/v1/plan.toml", "targets = [\"users\"]\n");
}

#[test]
fn dependencies_are_checked_and_recorded() {
    let dir = sample();
    let root = dir.path();
    library(&root.join("auth"));
    write(
        root,
        "changes/d/change.toml",
        "requires = [\"auth:users\", \"@auth:v1\"]\n",
    );

    // Undeclared.
    let err = Project::load(root).unwrap();
    let builds = err.build_all().unwrap();
    assert!(builds[0].sequence.contains(&Node::Change("d".into())));
    let err = package(root, root.join("p.zip"), DEV).unwrap_err();
    assert!(
        matches!(err, BuildError::UndeclaredDependency { .. }),
        "{err}"
    );

    // Declared without a path: recorded, not checked.
    write(
        root,
        "runway.toml",
        "name = \"app\"\nengines = [\"postgres\", \"sqlite\"]\n[dependencies]\nauth = {}\n",
    );
    package(root, root.join("p.zip"), DEV).unwrap();
    let manifest = Package::load(root.join("p.zip"))
        .unwrap()
        .manifest()
        .clone();
    assert_eq!(manifest.dependencies[0].name, "auth");
    assert_eq!(
        manifest.dependencies[0].requires,
        [
            Requirement::Change {
                name: "users".into()
            },
            Requirement::Plan { name: "v1".into() }
        ]
    );

    // With a path: checked.
    write(
        root,
        "runway.toml",
        "name = \"app\"\nengines = [\"postgres\", \"sqlite\"]\n[dependencies]\nauth = { path = \"auth\" }\n",
    );
    package(root, root.join("p.zip"), DEV).unwrap();
    write(
        root,
        "changes/d/change.toml",
        "requires = [\"auth:nope\"]\n",
    );
    let err = package(root, root.join("p.zip"), DEV).unwrap_err();
    assert!(
        matches!(err, BuildError::DependencyRequirementMissing { .. }),
        "{err}"
    );
}

#[test]
fn release_requires_released_dependency_items() {
    let dir = sample();
    let root = dir.path();
    library(&root.join("auth"));
    write(
        root,
        "runway.toml",
        "name = \"app\"\nengines = [\"postgres\", \"sqlite\"]\n[dependencies]\nauth = { path = \"auth\" }\n",
    );
    write(
        root,
        "changes/d/change.toml",
        "requires = [\"auth:users\"]\n",
    );
    write(
        root,
        "plans/v2/plan.toml",
        "parent = \"v1\"\ntargets = [\"c\", \"d\"]\n",
    );
    let mut app = Project::load(root).unwrap();
    app.lock_plan("v1").unwrap();
    app.lock_plan("v2").unwrap();

    let err = package(root, root.join("r.zip"), RELEASE)
        .unwrap_err()
        .to_string();
    assert!(err.contains("isn't released"), "{err}");

    Project::load(root.join("auth"))
        .unwrap()
        .lock_plan("v1")
        .unwrap();
    // The app's d changed hash? No: requirements on other packages are part of
    // d's hash, but they didn't change.
    package(root, root.join("r.zip"), RELEASE).unwrap();

    // A development package as the dependency is refused.
    package(root.join("auth"), root.join("auth.zip"), DEV).unwrap();
    write(
        root,
        "runway.toml",
        "name = \"app\"\nengines = [\"postgres\", \"sqlite\"]\n[dependencies]\nauth = { path = \"auth.zip\" }\n",
    );
    let err = package(root, root.join("r.zip"), RELEASE)
        .unwrap_err()
        .to_string();
    assert!(err.contains("development package"), "{err}");
}

// --- Revisions -------------------------------------------------------------

/// `view` in locked v1, required by `report` (also in v1).
fn reworkable() -> tempfile::TempDir {
    let dir = project(&[
        ("runway.toml", "name = \"app\"\nengines = [\"sqlite\"]\n"),
        ("changes/view/change.toml", "description = \"v\"\n"),
        (
            "changes/view/deploy.sql",
            "CREATE VIEW v AS SELECT 1 AS x;\n",
        ),
        ("changes/view/revert.sql", "DROP VIEW v;\n"),
        ("changes/report/change.toml", "requires = [\"view\"]\n"),
        (
            "changes/report/deploy.sql",
            "CREATE TABLE report (x int);\n",
        ),
        ("plans/v1/plan.toml", "targets = [\"report\"]\n"),
    ]);
    Project::load(dir.path()).unwrap().lock_plan("v1").unwrap();
    dir
}

fn keys(build: &runway::build::EngineBuild) -> Vec<String> {
    build
        .sequence
        .iter()
        .map(|n| match n {
            Node::Change(c) => c.clone(),
            Node::Plan(p) => format!("@{p}"),
        })
        .collect()
}

#[test]
fn rework_freezes_the_released_revision() {
    let dir = reworkable();
    let root = dir.path();
    let mut project = Project::load(root).unwrap();
    assert_eq!(project.rework("view").unwrap(), 2);

    assert!(root.join("changes/view@1/deploy.sql").is_file());
    let toml = std::fs::read_to_string(root.join("changes/view/change.toml")).unwrap();
    assert_eq!(toml, "revision = 2\ndescription = \"v\"\n");
    let revert = std::fs::read_to_string(root.join("changes/view/revert.sql")).unwrap();
    assert!(
        revert.ends_with("CREATE VIEW v AS SELECT 1 AS x;\n"),
        "{revert}"
    );

    write(
        root,
        "changes/view/deploy.sql",
        "DROP VIEW v;\nCREATE VIEW v AS SELECT 2 AS x;\n",
    );
    let project = Project::load(root).unwrap();
    let build = project.build(&Sqlite).unwrap();
    // report (released) still means revision 1; the new revision comes after v1.
    assert_eq!(keys(&build), ["view@1", "report", "@v1", "view"]);
    assert!(build.changes["view@1"].released && !build.changes["view"].released);
    assert_eq!(
        (
            build.changes["view"].name.as_str(),
            build.changes["view"].revision
        ),
        ("view", 2)
    );

    // A new change requires the current revision.
    write(root, "changes/later/change.toml", "requires = [\"view\"]\n");
    write(root, "changes/later/deploy.sql", "SELECT 1;\n");
    let build = Project::load(root).unwrap().build(&Sqlite).unwrap();
    assert_eq!(keys(&build), ["view@1", "report", "@v1", "view", "later"]);

    // The package holds both revisions.
    let out = root.join("out.zip");
    package(root, &out, DEV).unwrap();
    let pkg = Package::load(&out).unwrap();
    let engine = pkg.engine(&Sqlite).unwrap();
    assert!(engine.change("view", 1).is_some() && engine.change("view", 2).is_some());
}

#[test]
fn reworked_plan_targets_leave_verify_after() {
    // v1 targets `view` itself, so before the rework it's re-verified.
    let dir = project(&[
        ("runway.toml", "name = \"app\"\nengines = [\"sqlite\"]\n"),
        ("changes/view/change.toml", ""),
        (
            "changes/view/deploy.sql",
            "CREATE VIEW v AS SELECT 1 AS x;\n",
        ),
        ("changes/view/revert.sql", "DROP VIEW v;\n"),
        ("changes/view/verify.sql", "SELECT x FROM v WHERE false;\n"),
        ("plans/v1/plan.toml", "targets = [\"view\"]\n"),
    ]);
    let root = dir.path();
    Project::load(root).unwrap().lock_plan("v1").unwrap();
    let verify_after = |root: &std::path::Path| {
        let pkg = runway::build::build_in_memory(&Project::load(root).unwrap(), false).unwrap();
        pkg.engine(&Sqlite)
            .unwrap()
            .metadata
            .verify_after
            .iter()
            .map(|c| (c.name.clone(), c.revision))
            .collect::<Vec<_>>()
    };
    assert_eq!(verify_after(root), [("view".to_string(), 1)]);

    // Revision 2 may change what revision 1 created on purpose, so only the
    // current revision is re-verified, and it's named `view`, not `view@1`.
    Project::load(root).unwrap().rework("view").unwrap();
    write(
        root,
        "changes/view/deploy.sql",
        "DROP VIEW v;\nCREATE VIEW v AS SELECT 2 AS y;\n",
    );
    write(
        root,
        "changes/view/verify.sql",
        "SELECT y FROM v WHERE false;\n",
    );
    assert_eq!(verify_after(root), [("view".to_string(), 2)]);
}

#[test]
fn rework_refuses_unreleased_changes() {
    let dir = reworkable();
    write(dir.path(), "changes/fresh/change.toml", "");
    write(dir.path(), "changes/fresh/deploy.sql", "SELECT 1;\n");
    let mut project = Project::load(dir.path()).unwrap();
    let err = project.rework("fresh").unwrap_err();
    assert!(err.to_string().contains("edit it in place"), "{err}");
}

#[test]
fn frozen_revisions_are_checked() {
    let dir = reworkable();
    let root = dir.path();
    Project::load(root).unwrap().rework("view").unwrap();

    // Editing the frozen copy breaks the lock.
    write(
        root,
        "changes/view@1/deploy.sql",
        "CREATE VIEW v AS SELECT 9 AS x;\n",
    );
    let err = Project::load(root).unwrap().build(&Sqlite).unwrap_err();
    assert!(matches!(err, BuildError::LockMismatch { .. }), "{err}");
    write(
        root,
        "changes/view@1/deploy.sql",
        "CREATE VIEW v AS SELECT 1 AS x;\n",
    );

    // The directory's revision must match change.toml.
    std::fs::rename(root.join("changes/view@1"), root.join("changes/view@3")).unwrap();
    let err = Project::load(root).unwrap_err();
    assert!(err.to_string().contains("revision is 1"), "{err}");
    std::fs::rename(root.join("changes/view@3"), root.join("changes/view@1")).unwrap();

    // Every earlier revision must exist.
    std::fs::rename(root.join("changes/view@1"), root.join("elsewhere")).unwrap();
    let err = Project::load(root).unwrap_err();
    assert!(
        err.to_string().contains("changes/view@1/` is missing"),
        "{err}"
    );
}
