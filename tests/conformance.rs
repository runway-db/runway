//! The shared conformance suite in `conformance/cases/`, which every client
//! library runs. See `conformance/README.md` for the case format.
//!
//! SQLite always; Postgres when DATABASE_URL is set, or in a container with the
//! `integration-tests` feature. Each case runs on a fresh
//! database (a fresh schema on Postgres). Every failure is collected, so one
//! run reports them all.

mod common;

use runway::Package;
use runway::adapters::{PostgresAdapter, SqliteAdapter};
use runway::build::{PackageOptions, check_package};
use runway::migrate::adapter::{Adapter, HistoryRow};
use runway::migrate::{
    DevPackagePolicy, MigrateError, Migrator, Options, Report, Target, VerifyFailurePolicy,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    engines: Vec<String>,
    runs: Vec<Run>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    op: String,
    #[serde(default)]
    packages: Vec<String>,
    /// For `revert`: the package to revert.
    #[serde(default)]
    package: Option<String>,
    /// `{package, entry}` for apply and baseline; an entry for revert.
    #[serde(default)]
    target: Option<serde_json::Value>,
    #[serde(default)]
    options: RunOptions,
    #[serde(default)]
    sql: Vec<String>,
    #[serde(default)]
    expect: Option<Expect>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunOptions {
    dev_package_policy: Option<String>,
    verify_failure_policy: Option<String>,
    #[serde(default)]
    vars: BTreeMap<String, String>,
    baseline_verify: Option<bool>,
    allow_existing_tables: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expect {
    result: Option<String>,
    error: Option<String>,
    history: Option<Vec<Row>>,
    #[serde(default)]
    checks: Vec<Check>,
    warnings: Option<usize>,
    verify_failures: Option<usize>,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Row {
    package: String,
    name: String,
    revision: u32,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    #[serde(default)]
    reverted: bool,
    #[serde(default)]
    baseline: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    sql: String,
    want: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    #[serde(default)]
    revision: Option<u32>,
}

impl Entry {
    /// The migrator's form: `name` or `@plan`. The Rust API targets a
    /// change by name only, so a case naming another revision than 1 can't
    /// be run faithfully yet, and says so instead of passing by accident.
    fn text(&self) -> Result<String, String> {
        if let Some(revision) = self.revision
            && revision != 1
        {
            return Err(format!(
                "targeting `{}` at revision {revision} isn't supported by the Rust API yet",
                self.name
            ));
        }
        Ok(match self.kind.as_str() {
            "plan" => format!("@{}", self.name),
            _ => self.name.clone(),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetSpec {
    package: String,
    entry: Entry,
}

/// The client guide's name for an error.
fn error_name(e: &MigrateError) -> &'static str {
    match e {
        MigrateError::EngineNotInPackage { .. } => "EngineNotInPackage",
        MigrateError::DuplicatePackage(..) => "DuplicatePackage",
        MigrateError::MissingDependency { .. } => "MissingDependency",
        MigrateError::RequirementNotMet { .. } => "RequirementNotMet",
        MigrateError::DependencyCycle(..) => "DependencyCycle",
        MigrateError::LockHeld(..) => "LockHeld",
        MigrateError::LockLost => "LockLost",
        MigrateError::ResolveRequired { .. } => "ResolveRequired",
        MigrateError::HashMismatch { .. } => "HashMismatch",
        MigrateError::DatabaseAhead { .. } => "DatabaseAhead",
        MigrateError::DevPackageRefused(..) => "DevPackageRefused",
        MigrateError::TargetNotFound { .. } => "TargetNotFound",
        MigrateError::MissingVariable { .. } => "MissingVariable",
        MigrateError::StepFailed(..) => "StepFailed",
        MigrateError::TransactionLeftOpen { .. } => "TransactionLeftOpen",
        MigrateError::VerifyFailed(..) => "VerifyFailed",
        MigrateError::RevertBlockedByDependents { .. } => "RevertBlockedByDependents",
        MigrateError::NoRevertScript { .. } => "NoRevertScript",
        MigrateError::NothingToResolve { .. } => "NothingToResolve",
        MigrateError::UntrackedDatabase { .. } => "UntrackedDatabase",
        MigrateError::UnverifiedDeploy { .. } => "UnverifiedDeploy",
        MigrateError::Unsupported(..) => "Unsupported",
        MigrateError::Database(..) => "Database",
    }
}

fn row(r: &HistoryRow) -> Row {
    Row {
        package: r.package.clone(),
        name: r.name.clone(),
        revision: r.revision,
        kind: r.kind().to_string(),
        status: r.status.as_str().to_string(),
        reverted: r.reverted,
        baseline: r.baseline,
    }
}

/// A fresh database for one case. One exists at a time, so size doesn't matter.
#[allow(clippy::large_enum_variant)]
enum Db {
    Sqlite(rusqlite::Connection),
    Postgres(postgres::Client, String),
}

impl Db {
    fn batch(&mut self, sql: &str) -> Result<(), String> {
        match self {
            Db::Sqlite(c) => c.execute_batch(sql).map_err(|e| e.to_string()),
            Db::Postgres(c, _) => c.batch_execute(sql).map_err(|e| format!("{e:?}")),
        }
    }

    fn text(&mut self, sql: &str) -> Result<String, String> {
        match self {
            Db::Sqlite(c) => c
                .query_row(sql, [], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string()),
            Db::Postgres(c, _) => c
                .query_one(sql, &[])
                .map(|r| r.get::<_, String>(0))
                .map_err(|e| format!("{e:?}")),
        }
    }

    /// Run one migrator operation.
    fn migrate(
        &mut self,
        packages: &[Package],
        options: Options,
        op: &Op,
    ) -> Result<Report, MigrateError> {
        match self {
            Db::Sqlite(c) => op.run(Migrator::new(SqliteAdapter::new(c), packages), options),
            Db::Postgres(c, schema) => op.run(
                Migrator::new(
                    PostgresAdapter::new(c).history_schema(schema.as_str()),
                    packages,
                ),
                options,
            ),
        }
    }

    fn history(&mut self) -> Result<Vec<HistoryRow>, MigrateError> {
        match self {
            Db::Sqlite(c) => Migrator::new(SqliteAdapter::new(c), [])
                .blocking()
                .history(),
            Db::Postgres(c, schema) => {
                Migrator::new(PostgresAdapter::new(c).history_schema(schema.as_str()), [])
                    .blocking()
                    .history()
            }
        }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if let Db::Postgres(c, schema) = self {
            let _ = c.batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
        }
    }
}

enum Op {
    Apply(Option<Target>),
    Baseline(Target),
    Revert(String, Option<String>),
}

impl Op {
    fn run<A: Adapter>(
        &self,
        migrator: Migrator<'_, A>,
        options: Options,
    ) -> Result<Report, MigrateError> {
        let mut migrator = migrator.with_options(options);
        let mut m = migrator.blocking();
        match self {
            Op::Apply(target) => m.apply(target.as_ref()),
            Op::Baseline(target) => m.baseline(target),
            Op::Revert(package, entry) => m.revert(package, entry.as_deref()),
        }
    }
}

fn options(run: &RunOptions) -> Options {
    let mut options = Options {
        lock_timeout: Duration::from_secs(2),
        vars: run.vars.clone(),
        ..Options::default()
    };
    match run.dev_package_policy.as_deref() {
        Some("warn") | None => {}
        Some("refuse") => options.dev_package_policy = DevPackagePolicy::Refuse,
        Some("allow") => options.dev_package_policy = DevPackagePolicy::Allow,
        Some(other) => panic!("unknown dev_package_policy {other}"),
    }
    match run.verify_failure_policy.as_deref() {
        Some("warn") | None => {}
        Some("error") => options.verify_failure_policy = VerifyFailurePolicy::Error,
        Some(other) => panic!("unknown verify_failure_policy {other}"),
    }
    if let Some(verify) = run.baseline_verify {
        options.baseline_verify = verify;
    }
    if let Some(allow) = run.allow_existing_tables {
        options.allow_existing_tables = allow;
    }
    options
}

fn target(value: &serde_json::Value) -> Result<Target, String> {
    let spec: TargetSpec = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
    Ok(Target::new(spec.package, spec.entry.text()?))
}

/// Run one case on one database. Returns what went wrong, if anything.
fn run_case(dir: &Path, case: &Case, db: &mut Db) -> Vec<String> {
    let mut failures = Vec::new();
    for (i, run) in case.runs.iter().enumerate() {
        let at = format!("run {}", i + 1);
        let fail = |failures: &mut Vec<String>, message: String| {
            failures.push(format!("{at} ({}): {message}", run.op));
        };

        if run.op == "sql" {
            for sql in &run.sql {
                if let Err(e) = db.batch(sql) {
                    fail(&mut failures, format!("setup SQL failed: {e}"));
                    return failures;
                }
            }
            continue;
        }

        let packages: Result<Vec<Package>, String> = run
            .packages
            .iter()
            .map(|p| Package::load(dir.join("packages").join(p)).map_err(|e| format!("{p}: {e}")))
            .collect();
        let packages = match packages {
            Ok(p) => p,
            Err(e) => {
                fail(&mut failures, format!("can't load package {e}"));
                return failures;
            }
        };
        let op = match run.op.as_str() {
            "apply" => run.target.as_ref().map(target).transpose().map(Op::Apply),
            "baseline" => run
                .target
                .as_ref()
                .ok_or_else(|| "baseline needs a target".to_string())
                .and_then(target)
                .map(Op::Baseline),
            "revert" => {
                let entry = run
                    .target
                    .as_ref()
                    .map(|v| serde_json::from_value::<Entry>(v.clone()).map_err(|e| e.to_string()))
                    .transpose();
                entry.and_then(|entry| {
                    Ok(Op::Revert(
                        run.package.clone().unwrap_or_default(),
                        entry.map(|e| e.text()).transpose()?,
                    ))
                })
            }
            other => Err(format!("unknown op `{other}`")),
        };
        let op = match op {
            Ok(op) => op,
            Err(e) => {
                fail(&mut failures, e);
                return failures;
            }
        };

        let result = db.migrate(&packages, options(&run.options), &op);
        let Some(expect) = &run.expect else { continue };

        match (&expect.error, &result) {
            (Some(want), Ok(_)) => {
                fail(&mut failures, format!("expected {want}, but it succeeded"))
            }
            (Some(want), Err(e)) if error_name(e) != want => fail(
                &mut failures,
                format!("expected {want}, got {}: {e}", error_name(e)),
            ),
            (None, Err(e)) => fail(
                &mut failures,
                format!("expected ok, got {}: {e}", error_name(e)),
            ),
            _ => {}
        }
        if let (Some(result), Some(e)) = (&expect.result, &expect.error) {
            fail(
                &mut failures,
                format!("case sets both result `{result}` and error `{e}`"),
            );
        }
        if let Ok(report) = &result {
            if let Some(n) = expect.warnings
                && report.warnings.len() != n
            {
                fail(
                    &mut failures,
                    format!("expected {n} warnings, got {:?}", report.warnings),
                );
            }
            let failed = report.verify_failures.len();
            if failed != expect.verify_failures.unwrap_or(0) {
                fail(
                    &mut failures,
                    format!(
                        "expected {} re-verify failures, got {:?}",
                        expect.verify_failures.unwrap_or(0),
                        report.verify_failures
                    ),
                );
            }
        }
        if let Some(want) = &expect.history {
            match db.history() {
                Ok(rows) => {
                    let got: Vec<Row> = rows.iter().map(row).collect();
                    if &got != want {
                        fail(
                            &mut failures,
                            format!("history differs:\n  want {want:?}\n  got  {got:?}"),
                        );
                    }
                }
                Err(e) => fail(&mut failures, format!("can't read history: {e}")),
            }
        }
        for check in &expect.checks {
            match db.text(&check.sql) {
                Ok(got) if got == check.want => {}
                Ok(got) => fail(
                    &mut failures,
                    format!("`{}`: want {:?}, got {got:?}", check.sql, check.want),
                ),
                Err(e) => fail(&mut failures, format!("`{}` failed: {e}", check.sql)),
            }
        }
    }
    failures
}

fn cases() -> Vec<(String, PathBuf, Case)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance/cases");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("case.json").is_file())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .map(|dir| {
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            let text = std::fs::read_to_string(dir.join("case.json")).unwrap();
            let case: Case =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}/case.json: {e}"));
            (name, dir, case)
        })
        .collect()
}

/// Cases the Rust client can't run yet, with the reason.
fn skipped(_name: &str) -> Option<&'static str> {
    None
}

fn run_all(engine: &str, mut fresh: impl FnMut(&str) -> Db) {
    let mut failures = Vec::new();
    let mut ran = 0;
    for (name, dir, case) in cases() {
        if !case.engines.iter().any(|e| e == engine) {
            continue;
        }
        if let Some(reason) = skipped(&name) {
            eprintln!("skipping {name}: {reason}");
            continue;
        }
        ran += 1;
        let mut db = fresh(&name);
        for failure in run_case(&dir, &case, &mut db) {
            failures.push(format!("{name}: {failure}"));
        }
    }
    assert!(ran > 0, "no cases ran");
    assert!(
        failures.is_empty(),
        "{} failure(s) on {engine}:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn conformance_sqlite() {
    run_all("sqlite", |_| {
        Db::Sqlite(rusqlite::Connection::open_in_memory().unwrap())
    });
}

#[test]
fn conformance_postgres() {
    let Some(url) = common::postgres_url() else {
        eprintln!("no Postgres (DATABASE_URL or integration-tests); skipping");
        return;
    };
    run_all("postgres", |name| {
        let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
        let schema = format!("conformance_{}_{name}", std::process::id());
        client
            .batch_execute(&format!(
                "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; \
                 SET search_path TO {schema}"
            ))
            .unwrap();
        Db::Postgres(client, schema)
    });
}

/// Built packages must match their source projects, so a case can't quietly
/// test something the packager no longer produces. Which runway built them
/// doesn't matter: a release shouldn't need every package rebuilt.
#[test]
fn packages_match_their_sources() {
    let mut stale = Vec::new();
    for (name, dir, _) in cases() {
        let src = dir.join("src");
        let Ok(projects) = std::fs::read_dir(&src) else {
            continue; // hand-written packages
        };
        for project in projects {
            let project = project.unwrap().path();
            let package = dir.join("packages").join(project.file_name().unwrap());
            let manifest: serde_json::Value = serde_json::from_slice(
                &std::fs::read(package.join("package.json")).unwrap_or_default(),
            )
            .unwrap_or_default();
            let options = PackageOptions {
                exploded: true,
                release: manifest["release"].as_bool().unwrap_or(false),
            };
            let package = as_if_built_now(&package);
            if let Err(e) = check_package(&project, package.path(), options) {
                stale.push(format!(
                    "{name}/{}: {e}",
                    project.file_name().unwrap().to_string_lossy()
                ));
            }
        }
    }
    assert!(
        stale.is_empty(),
        "rebuild these packages:\n{}",
        stale.join("\n")
    );
}

/// A copy of an exploded package whose manifest claims this runway built it.
fn as_if_built_now(package: &Path) -> tempfile::TempDir {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    if package.is_dir() {
        copy(package, dir.path());
    }
    let manifest = dir.path().join("package.json");
    if let Ok(bytes) = std::fs::read(&manifest)
        && let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(&bytes)
    {
        json["runway_version"] = env!("CARGO_PKG_VERSION").into();
        std::fs::write(&manifest, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    }
    dir
}
