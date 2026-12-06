//! Commands that touch a database: up, down, baseline, status, resolve,
//! unlock.

use crate::commands::ExecutableCommand;
use crate::utils::url::{resolve_engine, sqlite_path};
use clap::{Args, ValueEnum};
use runway::build::rebase::plan_rebase;
use runway::build::{Project, load_with_dependencies};
use runway::migrate::adapter::{Adapter, DbError, HistoryRow, LockInfo, Status};
use runway::migrate::{
    DevPackagePolicy, MigrateError, Migrator, Options, Report, Target, VerifyFailurePolicy,
};
use runway::{DatabaseEngine, Package};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// Where the migrations come from, and where they go.
#[derive(Args)]
pub(crate) struct Connection {
    /// A runway project (built on the fly, with its dependencies' paths) or a
    /// built package
    #[arg(short, long, default_value = ".")]
    path: PathBuf,

    /// Extra packages to supply, e.g. dependencies without a path
    #[arg(long = "package", value_name = "PATH")]
    packages: Vec<PathBuf>,

    /// Database engine (inferred from the URL scheme if omitted)
    #[arg(short, long, value_parser = crate::utils::db::engine_parser())]
    engine: Option<DatabaseEngine>,

    /// Database URL, e.g. `postgres://user@host/db` or `sqlite://dev.db`
    #[arg(short, long, env = "DATABASE_URL")]
    url: String,

    /// Set a run-time variable (repeatable)
    #[arg(long = "set", value_name = "NAME=VALUE", value_parser = parse_var)]
    vars: Vec<(String, String)>,

    /// How long to wait for another run's lock, in seconds
    #[arg(long, default_value_t = 300)]
    lock_timeout: u64,

    /// Postgres: the schema for Runway's own tables. Give each deployment of
    /// a package into a different schema its own
    #[arg(long, env = "RUNWAY_HISTORY_SCHEMA", default_value = "runway")]
    history_schema: String,

    /// Postgres: revoke other roles' privileges on Runway's tables on every
    /// run, for history kept in a schema other roles can use
    #[arg(long, env = "RUNWAY_RESTRICT_HISTORY")]
    restrict_history: bool,
}

fn parse_var(text: &str) -> Result<(String, String), String> {
    text.split_once('=')
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .ok_or_else(|| format!("expected NAME=VALUE, got `{text}`"))
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum DevPolicy {
    Warn,
    Refuse,
    Allow,
}

impl From<DevPolicy> for DevPackagePolicy {
    fn from(policy: DevPolicy) -> Self {
        match policy {
            DevPolicy::Warn => Self::Warn,
            DevPolicy::Refuse => Self::Refuse,
            DevPolicy::Allow => Self::Allow,
        }
    }
}

/// What to do once connected.
enum Op {
    Apply(Option<Target>),
    Baseline(Target),
    Revert(String, Option<String>),
    Resolve(String, String, bool),
    Status,
    Unlock,
    Rebase { yes: bool, dry_run: bool },
}

enum Outcome {
    Report(Report),
    History(Vec<HistoryRow>),
    Unlocked(Option<LockInfo>),
    /// Already reported.
    Done,
}

impl Connection {
    /// Load the packages; the first is the main one.
    fn packages(&self) -> Result<Vec<Package>, String> {
        let mut packages = if self.path.join("runway.toml").is_file() {
            let project = Project::load(&self.path).map_err(|e| e.to_string())?;
            load_with_dependencies(&project).map_err(|e| e.to_string())?
        } else {
            vec![Package::load(&self.path).map_err(|e| e.to_string())?]
        };
        for path in &self.packages {
            packages.push(Package::load(path).map_err(|e| format!("{path:?}: {e}"))?);
        }
        Ok(packages)
    }

    fn options(&self) -> Options {
        Options {
            lock_timeout: Duration::from_secs(self.lock_timeout),
            vars: self.vars.iter().cloned().collect::<BTreeMap<_, _>>(),
            runner: format!("runway/{}", env!("CARGO_PKG_VERSION")),
            ..Options::default()
        }
    }

    /// `pkg:entry`, `@pkg:plan`, `entry` or `@plan` (in the main package).
    fn target(main: &str, text: &str) -> Target {
        let (at, rest) = match text.strip_prefix('@') {
            Some(rest) => ("@", rest),
            None => ("", text),
        };
        match rest.split_once(':') {
            Some((package, entry)) => Target::new(package, format!("{at}{entry}")),
            None => Target::new(main, text),
        }
    }

    fn run(&self, options: Options, op: impl FnOnce(&str) -> Op) -> Result<Outcome, String> {
        let engine = resolve_engine(self.engine.as_ref(), &self.url)?;
        let packages = self.packages()?;
        let op = op(packages[0].name());
        let project = if self.path.join("runway.toml").is_file() {
            Some(Project::load(&self.path).map_err(|e| e.to_string())?)
        } else {
            None
        };
        let context = Context {
            project: project.as_ref(),
            packages: &packages,
            engine: &engine,
        };
        match engine {
            DatabaseEngine::Sqlite => {
                let mut conn = rusqlite::Connection::open(sqlite_path(&self.url))
                    .map_err(|e| format!("can't open SQLite database: {e}"))?;
                let adapter = runway::adapters::SqliteAdapter::new(&mut conn);
                run_op(
                    Migrator::new(adapter, &packages).with_options(options),
                    op,
                    &context,
                )
            }
            DatabaseEngine::Postgres => {
                let mut client = postgres::Client::connect(&self.url, postgres::NoTls)
                    .map_err(|e| format!("can't connect to Postgres: {}", DbError::new(e)))?;
                let adapter = runway::adapters::PostgresAdapter::new(&mut client)
                    .history_schema(&self.history_schema)
                    .restrict_history(self.restrict_history);
                run_op(
                    Migrator::new(adapter, &packages).with_options(options),
                    op,
                    &context,
                )
            }
            other => Err(format!("{other} isn't supported yet")),
        }
    }
}

struct Context<'a> {
    project: Option<&'a Project>,
    packages: &'a [Package],
    engine: &'a DatabaseEngine,
}

fn run_op<A: Adapter>(
    mut migrator: Migrator<'_, A>,
    op: Op,
    context: &Context<'_>,
) -> Result<Outcome, String> {
    let mut m = migrator.blocking();
    let fail = |e: MigrateError| e.to_string();
    if let Op::Rebase { yes, dry_run } = op {
        let Some(project) = context.project else {
            return Err("rebase needs a project (with runway.toml), not a package".to_string());
        };
        let history = m.history().map_err(fail)?;
        let plan = plan_rebase(project, &context.packages[0], context.engine, &history)?;
        if plan.is_empty() {
            println!("Nothing to rebase: every applied change matches the project");
            return Ok(Outcome::Done);
        }
        println!(
            "Modified since they were applied: {}",
            plan.modified.join(", ")
        );
        println!("Rebase will revert, newest first:");
        for revert in &plan.reverts {
            let row = &revert.row;
            let name = if row.is_plan {
                format!("@{}", row.name)
            } else {
                format!("{}@{}", row.name, row.revision)
            };
            match &revert.source {
                Some(source) => println!("  {name}  (revert script: {source})"),
                None => println!("  {name}"),
            }
        }
        println!("then apply the project again.");
        println!("Revert scripts may drop data.");
        if dry_run {
            return Ok(Outcome::Done);
        }
        if !yes && !confirm()? {
            return Err("rebase cancelled".to_string());
        }
        let reverted = m.rebase_revert(&plan.rows()).map_err(fail)?;
        for entry in &reverted.entries {
            println!("  reverted {entry}");
        }
        return m.apply(None).map(Outcome::Report).map_err(fail);
    }
    run_plain(m, op).map_err(|e| match e {
        MigrateError::UntrackedDatabase { tables } => format!(
            "the database has no Runway history but already has tables ({}{}). If another \
             tool migrated it, record what it applied with `runway baseline`; to apply every \
             change anyway, pass --force",
            tables
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if tables.len() > 5 { ", …" } else { "" }
        ),
        e => e.to_string(),
    })
}

/// Ask on the terminal; refuse when there's no terminal.
fn confirm() -> Result<bool, String> {
    use std::io::{BufRead, IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return Err("not a terminal; pass --yes to rebase without confirming".to_string());
    }
    print!("Continue? [y/N] ");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

fn run_plain<A: Adapter>(
    mut m: runway::migrate::Blocking<'_, '_, A>,
    op: Op,
) -> Result<Outcome, MigrateError> {
    Ok(match op {
        Op::Apply(target) => Outcome::Report(m.apply(target.as_ref())?),
        Op::Baseline(target) => Outcome::Report(m.baseline(&target)?),
        Op::Revert(package, target) => Outcome::Report(m.revert(&package, target.as_deref())?),
        Op::Resolve(package, name, applied) => {
            Outcome::Report(m.resolve(&package, &name, applied)?)
        }
        Op::Status => Outcome::History(m.history()?),
        Op::Unlock => Outcome::Unlocked(m.force_unlock()?),
        Op::Rebase { .. } => unreachable!("handled by run_op"),
    })
}

fn finish(result: Result<Outcome, String>, verb: &str) -> u8 {
    match result {
        Ok(Outcome::Report(report)) => {
            for entry in &report.entries {
                println!("  {verb} {entry}");
            }
            for warning in &report.warnings {
                eprintln!("warning: {warning}");
            }
            if report.entries.is_empty() {
                println!("Nothing to do");
            }
            0
        }
        Ok(Outcome::History(rows)) => {
            for row in rows {
                let name = if row.is_plan {
                    format!("@{}", row.name)
                } else {
                    format!("{}@{}", row.name, row.revision)
                };
                let state = match (row.status, row.reverted, row.baseline) {
                    (Status::Success, true, _) => "reverted",
                    (Status::Success, false, true) => "baseline",
                    (status, _, _) => status.as_str(),
                };
                println!(
                    "{:>5}  {:<9} {}:{}  {}",
                    row.id,
                    state,
                    row.package,
                    name,
                    row.at.unwrap_or_default()
                );
                if let Some(error) = row.error {
                    println!("         {error}");
                }
            }
            0
        }
        Ok(Outcome::Done) => 0,
        Ok(Outcome::Unlocked(held)) => {
            match held {
                Some(info) => println!("Removed the lock held by {info}"),
                None => println!("No lock was held"),
            }
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

/// Apply pending migrations
#[derive(Args)]
pub(crate) struct UpCommand {
    #[command(flatten)]
    connection: Connection,

    /// Apply up to and including this entry: `change`, `@plan`, or
    /// `package:change` / `@package:plan` for a dependency
    #[arg(short, long)]
    to: Option<String>,

    /// Development packages on a database with a released plan applied
    #[arg(long, value_enum, default_value = "warn")]
    dev_packages: DevPolicy,

    /// Only warn when re-verifying fails after migrating (by default, the
    /// changes stay applied and the exit status is 1)
    #[arg(long)]
    allow_verify_failures: bool,

    /// The default now; kept so older scripts still work
    #[arg(long, hide = true)]
    strict_verify: bool,

    /// Apply even though the database has tables but no Runway history
    #[arg(long)]
    force: bool,
}

impl ExecutableCommand for UpCommand {
    fn run(&self) -> u8 {
        let mut options = self.connection.options();
        options.dev_package_policy = self.dev_packages.into();
        // Failures are collected and reported after listing what was applied.
        options.verify_failure_policy = VerifyFailurePolicy::Warn;
        options.allow_existing_tables = self.force;
        let result = self.connection.run(options, |main| {
            Op::Apply(self.to.as_deref().map(|t| Connection::target(main, t)))
        });
        let failed = matches!(&result, Ok(Outcome::Report(r)) if !r.verify_failures.is_empty());
        let status = finish(result, "applied");
        if failed && !self.allow_verify_failures {
            eprintln!(
                "Error: re-verifying failed after migrating (the changes stay applied). A change \
                 broke the schema another, independent change verifies; see above"
            );
            return 1;
        }
        status
    }
}

/// Revert applied migrations, newest first
#[derive(Args)]
pub(crate) struct DownCommand {
    #[command(flatten)]
    connection: Connection,

    /// Revert down to this entry, which stays applied (default: revert all)
    #[arg(short, long)]
    to: Option<String>,

    /// The package to revert (default: the main one)
    #[arg(long = "of")]
    of: Option<String>,
}

impl ExecutableCommand for DownCommand {
    fn run(&self) -> u8 {
        let options = self.connection.options();
        let result = self.connection.run(options, |main| {
            Op::Revert(
                self.of.clone().unwrap_or_else(|| main.to_string()),
                self.to.clone(),
            )
        });
        finish(result, "reverted")
    }
}

/// Record migrations as applied without running them, for a database another
/// tool (e.g. Sqitch) already migrated
#[derive(Args)]
pub(crate) struct BaselineCommand {
    #[command(flatten)]
    connection: Connection,

    /// Record up to and including this entry
    #[arg(short, long)]
    to: String,

    /// Don't run verify scripts first
    #[arg(long)]
    no_verify: bool,

    /// Development packages on a database with a released plan applied
    #[arg(long, value_enum, default_value = "warn")]
    dev_packages: DevPolicy,
}

impl ExecutableCommand for BaselineCommand {
    fn run(&self) -> u8 {
        let mut options = self.connection.options();
        options.baseline_verify = !self.no_verify;
        options.dev_package_policy = self.dev_packages.into();
        let result = self.connection.run(options, |main| {
            Op::Baseline(Connection::target(main, &self.to))
        });
        finish(result, "recorded")
    }
}

/// Show the migration history
#[derive(Args)]
pub(crate) struct StatusCommand {
    #[command(flatten)]
    connection: Connection,
}

impl ExecutableCommand for StatusCommand {
    fn run(&self) -> u8 {
        let options = self.connection.options();
        finish(self.connection.run(options, |_| Op::Status), "")
    }
}

/// Settle a migration left running by an interrupted run
#[derive(Args)]
pub(crate) struct ResolveCommand {
    #[command(flatten)]
    connection: Connection,

    /// The interrupted change: `change` or `package:change`
    change: String,

    /// It completed: record it as applied
    #[arg(long, conflicts_with = "failed", required_unless_present = "failed")]
    applied: bool,

    /// It didn't complete (you cleaned up by hand): record it as failed
    #[arg(long)]
    failed: bool,
}

impl ExecutableCommand for ResolveCommand {
    fn run(&self) -> u8 {
        let options = self.connection.options();
        let result = self.connection.run(options, |main| {
            let target = Connection::target(main, &self.change);
            Op::Resolve(target.package, target.entry, self.applied)
        });
        finish(result, "resolved")
    }
}

/// Remove the migration lock, whoever holds it
#[derive(Args)]
pub(crate) struct UnlockCommand {
    #[command(flatten)]
    connection: Connection,

    /// Confirm: only do this when the lock's owner is certainly gone
    #[arg(long)]
    yes: bool,
}

impl ExecutableCommand for UnlockCommand {
    fn run(&self) -> u8 {
        if !self.yes {
            eprintln!(
                "Error: removing the lock while its owner is still migrating can corrupt the \
                 database. Check that it's gone, then pass --yes"
            );
            return 1;
        }
        let options = self.connection.options();
        finish(self.connection.run(options, |_| Op::Unlock), "")
    }
}

/// Repair a development database after unreleased changes were edited:
/// revert what was applied since the first edited change, then apply again
#[derive(Args)]
pub(crate) struct RebaseCommand {
    #[command(flatten)]
    connection: Connection,

    /// Don't ask for confirmation
    #[arg(long)]
    yes: bool,

    /// Show what would be reverted, and stop
    #[arg(long)]
    dry_run: bool,
}

impl ExecutableCommand for RebaseCommand {
    fn run(&self) -> u8 {
        let options = self.connection.options();
        let result = self.connection.run(options, |_| Op::Rebase {
            yes: self.yes,
            dry_run: self.dry_run,
        });
        finish(result, "applied")
    }
}
