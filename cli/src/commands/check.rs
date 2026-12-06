//! `runway test` (database tests in `tests/`) and `runway check` (order
//! independence, for CI).

use crate::commands::ExecutableCommand;
use crate::utils::db::Db;
use crate::utils::url::resolve_engine;
use clap::Args;
use runway::build::compile::Compiler;
use runway::build::{Project, load_with_dependencies};
use runway::migrate::adapter::DbError;
use runway::migrate::{DevPackagePolicy, MigrateError, Options, Report, VerifyFailurePolicy};
use runway::package::format::StepAction;
use runway::{DatabaseEngine, Package};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn parse_var(text: &str) -> Result<(String, String), String> {
    text.split_once('=')
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .ok_or_else(|| format!("expected NAME=VALUE, got `{text}`"))
}

fn sql_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            sql_files(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "sql") {
            out.push(path);
        }
    }
    Ok(())
}

/// Run every `tests/**/*.sql` file inside `BEGIN … ROLLBACK`. A file fails
/// if a statement errors or returns rows. Returns (file, failure) pairs.
fn run_tests(
    db: &mut Db,
    project: &Project,
    vars: &BTreeMap<String, String>,
) -> Result<Vec<(String, Option<String>)>, String> {
    let engine = db.engine();
    let mut files = Vec::new();
    sql_files(&project.root().join("tests"), &mut files).map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    for path in files {
        let label = path
            .strip_prefix(project.root())
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let mut compiler = Compiler::new(
            engine.clone(),
            project.root(),
            project.config().vars.clone(),
        );
        let steps = match compiler.compile_file(&path, &label) {
            Ok(steps) => steps,
            Err(e) => {
                results.push((label, Some(e.to_string())));
                continue;
            }
        };
        db.batch("BEGIN")?;
        let mut failure = None;
        for step in &steps {
            let sql = match step.action() {
                Some(StepAction::Sql(sql)) => sql.render(&engine, |name| {
                    vars.get(name)
                        .or_else(|| project.config().vars.get(name))
                        .map(String::as_str)
                }),
                _ => Err("only SQL steps can run in tests".to_string()),
            };
            let sql = match sql {
                Ok(sql) => sql,
                Err(e) => {
                    failure = Some(format!("{}: needs a value for `{e}` (--set)", step.source));
                    break;
                }
            };
            match db.query(&sql) {
                Ok(rows) if rows.is_empty() => {}
                Ok(rows) => {
                    let shown: Vec<String> = rows.iter().take(5).map(|r| r.join(" | ")).collect();
                    let more = if rows.len() > 5 {
                        format!("\n    … {} more", rows.len() - 5)
                    } else {
                        String::new()
                    };
                    failure = Some(format!(
                        "{}: returned {} row(s):\n    {}{more}",
                        step.source,
                        rows.len(),
                        shown.join("\n    ")
                    ));
                    break;
                }
                Err(e) => {
                    failure = Some(format!("{}: {e}", step.source));
                    break;
                }
            }
        }
        let _ = db.batch("ROLLBACK");
        results.push((label, failure));
    }
    Ok(results)
}

fn report_tests(results: &[(String, Option<String>)]) -> bool {
    let mut ok = true;
    for (file, failure) in results {
        match failure {
            None => println!("  ok    {file}"),
            Some(failure) => {
                ok = false;
                println!("  FAIL  {file}\n    {failure}");
            }
        }
    }
    let failed = results.iter().filter(|(_, f)| f.is_some()).count();
    println!("{} passed, {failed} failed", results.len() - failed);
    ok
}

/// Run the database tests in `tests/` against a migrated database
#[derive(Args)]
pub(crate) struct TestCommand {
    /// Path to the runway project
    #[arg(short, long, default_value = ".")]
    path: PathBuf,

    /// Database engine (inferred from the URL scheme if omitted)
    #[arg(short, long, value_parser = crate::utils::db::engine_parser())]
    engine: Option<DatabaseEngine>,

    /// Database URL
    #[arg(short, long, env = "DATABASE_URL")]
    url: String,

    /// Set a variable (repeatable)
    #[arg(long = "set", value_name = "NAME=VALUE", value_parser = parse_var)]
    vars: Vec<(String, String)>,
}

impl ExecutableCommand for TestCommand {
    fn run(&self) -> u8 {
        let result = (|| -> Result<bool, String> {
            let project = Project::load(&self.path).map_err(|e| e.to_string())?;
            let engine = resolve_engine(self.engine.as_ref(), &self.url)?;
            let mut db = Db::connect(&engine, &self.url)?;
            let vars = self.vars.iter().cloned().collect();
            Ok(report_tests(&run_tests(&mut db, &project, &vars)?))
        })();
        match result {
            Ok(true) => 0,
            Ok(false) => 1,
            Err(e) => {
                eprintln!("Error: {e}");
                1
            }
        }
    }
}

/// Check that the project gives the same schema whatever order its changes
/// were applied in, for CI
#[derive(Args)]
pub(crate) struct CheckCommand {
    /// Path to the runway project
    #[arg(short, long, default_value = ".")]
    path: PathBuf,

    /// What existing databases already have: a git ref (e.g. `origin/main`),
    /// a project directory, or a built package
    #[arg(long)]
    base: Option<String>,

    /// Database engine (default: the URL's, or the project's only engine)
    #[arg(short, long, value_parser = crate::utils::db::engine_parser())]
    engine: Option<DatabaseEngine>,

    /// A database server to create scratch databases on (Postgres; SQLite
    /// runs in memory)
    #[arg(short, long, env = "DATABASE_URL")]
    url: Option<String>,

    /// Set a variable (repeatable)
    #[arg(long = "set", value_name = "NAME=VALUE", value_parser = parse_var)]
    vars: Vec<(String, String)>,
}

/// A scratch database, dropped afterwards.
struct Scratch {
    db: Option<Db>,
    drop: Option<(String, String)>,
}

impl Scratch {
    fn new(engine: &DatabaseEngine, url: Option<&str>, label: &str) -> Result<Self, String> {
        match engine {
            DatabaseEngine::Sqlite => Ok(Self {
                db: Some(Db::Sqlite(
                    rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?,
                )),
                drop: None,
            }),
            DatabaseEngine::Postgres => {
                let url = url.ok_or("checking Postgres needs --url (a server to use)")?;
                let name = format!("runway_check_{}_{label}", std::process::id());
                let mut admin =
                    postgres::Client::connect(url, postgres::NoTls).map_err(|e| e.to_string())?;
                // Separately: CREATE DATABASE can't run in a transaction block,
                // which a multi-statement batch is.
                for sql in [
                    format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
                    format!("CREATE DATABASE {name}"),
                ] {
                    admin.batch_execute(&sql).map_err(|e| {
                        format!("can't create a scratch database: {}", DbError::new(e))
                    })?;
                }
                let mut config: postgres::Config = url.parse().map_err(|e| format!("{e}"))?;
                config.dbname(&name);
                let client = config.connect(postgres::NoTls).map_err(|e| e.to_string())?;
                Ok(Self {
                    db: Some(Db::Postgres(client)),
                    drop: Some((url.to_string(), name)),
                })
            }
            other => Err(format!("{other} isn't supported yet")),
        }
    }

    fn db(&mut self) -> &mut Db {
        self.db.as_mut().expect("open")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.db = None;
        if let Some((url, name)) = &self.drop
            && let Ok(mut admin) = postgres::Client::connect(url, postgres::NoTls)
        {
            let _ = admin.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"));
        }
    }
}

/// A temporary directory, removed afterwards.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| format!("can't run git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The project as of a git ref, extracted into a temporary directory.
/// `None` if the project didn't exist yet.
fn project_at_ref(root: &Path, reference: &str) -> Result<Option<(TempDir, PathBuf)>, String> {
    let top = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?);
    let prefix = git(root, &["rev-parse", "--show-prefix"])?;
    git(
        &top,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
    )?;
    let dir = TempDir(std::env::temp_dir().join(format!("runway-check-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).map_err(|e| e.to_string())?;
    let mut archive = Command::new("git")
        .arg("-C")
        .arg(&top)
        .args(["archive", "--format=tar", reference])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("can't run git: {e}"))?;
    let status = Command::new("tar")
        .arg("-x")
        .arg("-C")
        .arg(&dir.0)
        .stdin(archive.stdout.take().expect("piped"))
        .status()
        .map_err(|e| format!("can't run tar: {e}"))?;
    if !archive.wait().map_err(|e| e.to_string())?.success() || !status.success() {
        return Err(format!("couldn't extract {reference}"));
    }
    let project = dir.0.join(prefix);
    if !project.join("runway.toml").is_file() {
        return Ok(None);
    }
    Ok(Some((dir, project)))
}

impl CheckCommand {
    fn engine(&self, project: &Project) -> Result<DatabaseEngine, String> {
        if let Some(url) = &self.url {
            return resolve_engine(self.engine.as_ref(), url);
        }
        if let Some(engine) = &self.engine {
            return Ok(engine.clone());
        }
        match project.engines() {
            [engine] => Ok(engine.clone()),
            _ => Err("the project has several engines; pick one with --engine".to_string()),
        }
    }

    /// The packages existing databases have, or `None` for a new project.
    /// For a built package, `true`: the current dependencies go with it.
    #[allow(clippy::type_complexity)]
    fn base_packages(
        &self,
        base: &str,
    ) -> Result<(Option<(Vec<Package>, bool)>, Option<TempDir>), String> {
        let path = Path::new(base);
        if path.join("runway.toml").is_file() {
            let project = Project::load(path).map_err(|e| e.to_string())?;
            return Ok((
                Some((
                    load_with_dependencies(&project).map_err(|e| e.to_string())?,
                    false,
                )),
                None,
            ));
        }
        if path.exists() {
            let package = Package::load(path).map_err(|e| e.to_string())?;
            return Ok((Some((vec![package], true)), None));
        }
        match project_at_ref(&self.path, base)? {
            None => Ok((None, None)),
            Some((dir, root)) => {
                let project = Project::load(&root).map_err(|e| e.to_string())?;
                let packages = load_with_dependencies(&project).map_err(|e| e.to_string())?;
                Ok((Some((packages, false)), Some(dir)))
            }
        }
    }

    fn check(&self) -> Result<bool, String> {
        let project = Project::load(&self.path).map_err(|e| e.to_string())?;
        let engine = self.engine(&project)?;
        let packages = load_with_dependencies(&project).map_err(|e| e.to_string())?;
        let vars: BTreeMap<String, String> = self.vars.iter().cloned().collect();
        let options = || Options {
            vars: vars.clone(),
            dev_package_policy: DevPackagePolicy::Allow,
            verify_failure_policy: VerifyFailurePolicy::Warn,
            runner: format!("runway-check/{}", env!("CARGO_PKG_VERSION")),
            ..Options::default()
        };
        let mut ok = true;
        let verify = |label: &str, report: &Report, ok: &mut bool| {
            for failure in &report.verify_failures {
                *ok = false;
                println!("  FAIL  {label}: re-verify: {failure}");
            }
        };

        println!("Fresh run: the project on an empty {engine} database");
        let mut fresh = Scratch::new(&engine, self.url.as_deref(), "fresh")?;
        let report = fresh
            .db()
            .apply(&packages, options())
            .map_err(|e| format!("the fresh run failed: {e}"))?;
        println!("  applied {} entries", report.entries.len());
        verify("fresh", &report, &mut ok);

        let (base, _extracted) = match &self.base {
            Some(base) => self.base_packages(base)?,
            None => (None, None),
        };
        let mut upgrade = None;
        match base {
            None if self.base.is_some() => {
                println!("Upgrade run: skipped, the project doesn't exist in the base")
            }
            None => println!("Upgrade run: skipped (no --base)"),
            Some((base, with_current_dependencies)) => {
                let mut base: Vec<&Package> = base.iter().collect();
                if with_current_dependencies {
                    base.extend(&packages[1..]);
                }
                println!(
                    "Upgrade run: {} then the project on top",
                    self.base.as_deref().unwrap_or_default()
                );
                let mut db = Scratch::new(&engine, self.url.as_deref(), "upgrade")?;
                let before = db
                    .db()
                    .apply(base, options())
                    .map_err(|e| format!("applying the base failed: {e}"))?;
                println!("  base: applied {} entries", before.entries.len());
                match db.db().apply(&packages, options()) {
                    Ok(report) => {
                        println!("  then: applied {}", report.entries.join(", "));
                        verify("upgrade", &report, &mut ok);
                        upgrade = Some(db);
                    }
                    Err(MigrateError::HashMismatch { .. }) => {
                        println!(
                            "  notice: this edits an unreleased change the base already has, so \
                             merging it will need `runway rebase` on development databases. The \
                             upgrade comparison is skipped."
                        );
                    }
                    Err(e) => return Err(format!("the upgrade run failed: {e}")),
                }
            }
        }

        if let Some(upgrade) = &mut upgrade {
            let a = fresh.db().schema()?;
            let b = upgrade.db().schema()?;
            if a == b {
                println!("Schemas: identical");
            } else {
                ok = false;
                println!("Schemas: DIFFERENT, so the result depends on the order changes ran in");
                for line in a.iter().filter(|l| !b.contains(l)) {
                    println!("  - fresh only:   {line}");
                }
                for line in b.iter().filter(|l| !a.contains(l)) {
                    println!("  + upgrade only: {line}");
                }
            }
        }

        let target = match &mut upgrade {
            Some(upgrade) => upgrade,
            None => &mut fresh,
        };
        println!("Tests:");
        let results = run_tests(target.db(), &project, &vars)?;
        ok &= report_tests(&results);
        Ok(ok)
    }
}

impl ExecutableCommand for CheckCommand {
    fn run(&self) -> u8 {
        match self.check() {
            Ok(true) => {
                println!("ok");
                0
            }
            Ok(false) => 1,
            Err(e) => {
                eprintln!("Error: {e}");
                1
            }
        }
    }
}
