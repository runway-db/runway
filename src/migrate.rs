//! Applying, reverting and baselining packages, per the client library
//! guide (`docs/client-library-guide.md`).
//!
//! The core is async. [`Migrator::blocking`] wraps it for sync adapters.

pub mod adapter;
#[cfg_attr(not(feature = "rusqlite"), allow(dead_code))]
pub(crate) mod csv;

use crate::DatabaseEngine;
use crate::package::format::{Script, SequenceEntry, StepAction};
use crate::package::{EnginePackage, Package};
use adapter::{Adapter, DbError, HistoryRow, LockError, LockInfo, NewRow, Status};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::time::{Duration, Instant};
use wherror::Error;

/// What to do with development packages heading to a database that already
/// has a plan applied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DevPackagePolicy {
    #[default]
    Warn,
    Refuse,
    Allow,
}

/// What to do when re-verifying fails after a migration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VerifyFailurePolicy {
    #[default]
    Warn,
    Error,
}

/// Migration options.
#[derive(Clone, Debug)]
pub struct Options {
    pub lock_timeout: Duration,
    pub dev_package_policy: DevPackagePolicy,
    pub verify_failure_policy: VerifyFailurePolicy,
    /// Run-time variable values, by name.
    pub vars: BTreeMap<String, String>,
    /// Recorded in history and the lock row.
    pub runner: String,
    /// Run verify steps before recording a baseline.
    pub baseline_verify: bool,
    /// Statement and lock timeout while re-verifying.
    pub verify_timeout: Duration,
    /// Apply to a database whose history is empty although it already has
    /// tables. Off by default: such a database was usually migrated by
    /// another tool, and should be baselined instead.
    pub allow_existing_tables: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            lock_timeout: Duration::from_secs(300),
            dev_package_policy: DevPackagePolicy::default(),
            verify_failure_policy: VerifyFailurePolicy::default(),
            vars: BTreeMap::new(),
            runner: format!("runway-rs/{}", env!("CARGO_PKG_VERSION")),
            baseline_verify: true,
            allow_existing_tables: false,
            verify_timeout: Duration::from_secs(30),
        }
    }
}

/// An entry of a package: `name` (a change, its latest revision in the
/// sequence) or `@name` (a plan).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub package: String,
    pub entry: String,
}

impl Target {
    pub fn new(package: impl Into<String>, entry: impl Into<String>) -> Self {
        Self {
            package: package.into(),
            entry: entry.into(),
        }
    }
}

/// Which script failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptKind {
    Deploy,
    Revert,
    Verify,
}

impl std::fmt::Display for ScriptKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Deploy => "deploy",
            Self::Revert => "revert",
            Self::Verify => "verify",
        })
    }
}

/// Migration errors. Names match the client library guide.
#[derive(Debug, Error)]
pub enum MigrateError {
    #[error("package `{package}` wasn't built for {engine}")]
    EngineNotInPackage {
        package: String,
        engine: DatabaseEngine,
    },
    #[error("two packages are named `{0}`")]
    DuplicatePackage(String),
    #[error("package `{package}` depends on `{dependency}`, which wasn't supplied")]
    MissingDependency { package: String, dependency: String },
    #[error(
        "package `{package}` requires {requirement} from `{dependency}`, which doesn't have it"
    )]
    RequirementNotMet {
        package: String,
        dependency: String,
        requirement: String,
    },
    #[error("packages depend on each other in a cycle: {0}")]
    DependencyCycle(String),
    #[error("the migration lock is held by {}", .0.as_ref().map_or("someone else".to_string(), |i| i.to_string()))]
    LockHeld(Option<Box<LockInfo>>),
    #[error("the migration lock was taken away during the run (was `runway unlock` used?)")]
    LockLost,
    #[error(
        "{package}: `{name}` didn't finish (interrupted, or deployed but unverified); check \
         the database, then run `runway resolve {name} --applied` or `--failed`"
    )]
    ResolveRequired { package: String, name: String },
    #[error("{package}: {kind} `{name}` was modified after it was applied{hint}")]
    HashMismatch {
        package: String,
        kind: &'static str,
        name: String,
        released: bool,
        hint: &'static str,
    },
    #[error(
        "the database has {kind} `{name}` of package `{package}`, which the package doesn't contain (the database is ahead of the package)"
    )]
    DatabaseAhead {
        package: String,
        kind: &'static str,
        name: String,
    },
    #[error(
        "package `{0}` is a development build, and this database already has a released plan \
         applied"
    )]
    DevPackageRefused(String),
    #[error("package `{package}` has no `{entry}` to target")]
    TargetNotFound { package: String, entry: String },
    #[error("package `{package}` needs a value for variable `{name}` (no default)")]
    MissingVariable { package: String, name: String },
    #[error("{0}")]
    StepFailed(Box<StepFailure>),
    #[error(
        "{package}: {script} script of `{change}` ended inside a transaction; scripts must commit or roll back what they open"
    )]
    TransactionLeftOpen {
        package: String,
        change: String,
        script: ScriptKind,
    },
    #[error("verifying failed:\n{}", .0.iter().map(|f| format!("  {f}")).collect::<Vec<_>>().join("\n"))]
    VerifyFailed(Vec<String>),
    #[error("can't revert `{package}`: `{dependent}` depends on it and has changes applied")]
    RevertBlockedByDependents { package: String, dependent: String },
    #[error("{package}: change `{change}` has no revert script")]
    NoRevertScript { package: String, change: String },
    #[error("{package}: no history entry `{name}` to resolve")]
    NothingToResolve { package: String, name: String },
    #[error(
        "the database has no Runway history but already has tables ({}). If another tool \
         migrated it, record what it applied with a baseline; to apply every change anyway, \
         allow existing tables",
        tables_list(.tables)
    )]
    UntrackedDatabase { tables: Vec<String> },
    #[error(
        "{package}: `{change}` was deployed, but its verify failed ({verify}), and {}. \
         Check the database, then run `runway resolve {change} --applied` or `--failed`",
        .revert.as_ref().map_or("it has no revert script".to_string(), |e| format!("reverting it failed too ({e})"))
    )]
    UnverifiedDeploy {
        package: String,
        change: String,
        verify: Box<MigrateError>,
        revert: Option<Box<MigrateError>>,
    },
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("database error: {0}")]
    Database(#[from] DbError),
}

/// A history row for [`Migrator::rebase_revert`], with the revert steps
/// whose hash matches the row's `revert_hash` (`None` for plan markers).
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct RebaseRevert {
    pub id: i64,
    pub package: String,
    pub steps: Option<Vec<crate::package::format::Step>>,
}

/// A step that failed.
#[derive(Debug, Error)]
#[error(
    "{package}: {script} script of `{change}` failed at step {step} ({source_location}): {error}"
)]
pub struct StepFailure {
    pub package: String,
    pub change: String,
    pub revision: u32,
    pub script: ScriptKind,
    /// 1-based.
    pub step: usize,
    pub source_location: String,
    pub error: String,
}

/// What a run did.
#[derive(Clone, Debug, Default)]
pub struct Report {
    /// `package:entry` for each entry applied, reverted or recorded.
    pub entries: Vec<String>,
    pub warnings: Vec<String>,
    /// Re-verify failures (only with [`VerifyFailurePolicy::Warn`]).
    pub verify_failures: Vec<String>,
}

/// Applies, reverts and baselines a set of packages on one connection.
pub struct Migrator<'p, A: Adapter> {
    adapter: A,
    packages: Vec<&'p Package>,
    options: Options,
}

/// One package for the engine in use.
#[derive(Clone, Copy)]
struct Scoped<'p> {
    package: &'p Package,
    engine: &'p EnginePackage,
    /// How many sequence entries are in scope.
    upto: usize,
}

impl<'p> Scoped<'p> {
    fn name(&self) -> &'p str {
        self.package.name()
    }

    fn entries(&self) -> &'p [SequenceEntry] {
        &self.engine.metadata.sequence[..self.upto]
    }
}

impl<'p, A: Adapter> Migrator<'p, A> {
    pub fn new(adapter: A, packages: impl IntoIterator<Item = &'p Package>) -> Self {
        Self {
            adapter,
            packages: packages.into_iter().collect(),
            options: Options::default(),
        }
    }

    pub fn with_options(mut self, options: Options) -> Self {
        self.options = options;
        self
    }

    pub fn options_mut(&mut self) -> &mut Options {
        &mut self.options
    }

    pub fn adapter_mut(&mut self) -> &mut A {
        &mut self.adapter
    }

    pub fn into_adapter(self) -> A {
        self.adapter
    }

    /// Run the async API to completion on this thread. For sync adapters.
    pub fn blocking(&mut self) -> Blocking<'_, 'p, A> {
        Blocking(self)
    }

    /// Every history row, ordered by id.
    pub async fn history(&mut self) -> Result<Vec<HistoryRow>, MigrateError> {
        self.adapter.create_tables().await?;
        Ok(self.adapter.history().await?)
    }

    /// Apply pending entries, up to `target` if given.
    pub async fn apply(&mut self, target: Option<&Target>) -> Result<Report, MigrateError> {
        let scope = self.scope(target)?;
        self.check_vars(&scope)?;
        let token = self.lock().await?;
        let result = self.apply_locked(&scope, &token).await;
        self.finish_run(&token, result).await
    }

    /// Record entries up to `target` as applied without running them, for a
    /// database another tool already migrated.
    pub async fn baseline(&mut self, target: &Target) -> Result<Report, MigrateError> {
        let scope = self.scope(Some(target))?;
        self.check_vars(&scope)?;
        let token = self.lock().await?;
        let result = self.baseline_locked(&scope).await;
        self.finish_run(&token, result).await
    }

    /// Revert a package's applied entries, newest first, down to (not
    /// including) `target`, or all of them.
    pub async fn revert(
        &mut self,
        package: &str,
        target: Option<&str>,
    ) -> Result<Report, MigrateError> {
        let scope = self.scope(Some(&Target::new(package, "")))?;
        let scoped = scope
            .iter()
            .find(|s| s.name() == package)
            .expect("target package is in scope");
        let scoped = Scoped {
            upto: scoped.engine.metadata.sequence.len(),
            ..*scoped
        };
        self.check_vars(std::slice::from_ref(&scoped))?;
        let token = self.lock().await?;
        let result = self.revert_locked(&scoped, target, &token).await;
        self.finish_run(&token, result).await
    }

    /// Revert specific history rows, in the order given (newest first),
    /// with the given revert steps. For `runway rebase` only: not a stable
    /// API, and apps should never rebase.
    #[doc(hidden)]
    pub async fn rebase_revert(&mut self, rows: &[RebaseRevert]) -> Result<Report, MigrateError> {
        let scope = self.scope(None)?;
        let involved: Vec<Scoped<'p>> = scope
            .iter()
            .filter(|s| rows.iter().any(|r| r.package == s.name()))
            .copied()
            .collect();
        self.check_vars(&involved)?;
        let token = self.lock().await?;
        let result = self.rebase_revert_locked(&involved, rows, &token).await;
        self.finish_run(&token, result).await
    }

    async fn rebase_revert_locked(
        &mut self,
        scope: &[Scoped<'p>],
        rows: &[RebaseRevert],
        token: &str,
    ) -> Result<Report, MigrateError> {
        let mut report = Report::default();
        let history = self.adapter.history().await?;
        // Check everything before reverting anything.
        for wanted in rows {
            let row = history.iter().find(|r| r.id == wanted.id);
            if !row.is_some_and(|r| r.applied() && r.package == wanted.package) {
                return Err(MigrateError::Unsupported(format!(
                    "history row {} changed since the rebase was planned; run it again",
                    wanted.id
                )));
            }
            let row = row.expect("checked");
            if !row.is_plan && wanted.steps.is_none() {
                return Err(MigrateError::NoRevertScript {
                    package: row.package.clone(),
                    change: row.name.clone(),
                });
            }
        }
        for wanted in rows {
            if !self.adapter.heartbeat(token).await? {
                return Err(MigrateError::LockLost);
            }
            let row = history.iter().find(|r| r.id == wanted.id).expect("checked");
            if let Some(steps) = &wanted.steps {
                let scoped = scope
                    .iter()
                    .find(|s| s.name() == row.package)
                    .expect("in scope");
                let script = Script {
                    steps: steps.clone(),
                };
                if let Err(e) = self
                    .run_script(scoped, &row.name, row.revision, ScriptKind::Revert, &script)
                    .await
                {
                    self.adapter.rollback_quietly().await;
                    return Err(e);
                }
            }
            self.adapter.mark_reverted(row.id).await?;
            let label = if row.is_plan {
                format!("@{}", row.name)
            } else {
                row.name.clone()
            };
            report.entries.push(format!("{}:{label}", row.package));
        }
        Ok(report)
    }

    /// Settle a row left `running` by an interrupted run.
    pub async fn resolve(
        &mut self,
        package: &str,
        name: &str,
        applied: bool,
    ) -> Result<Report, MigrateError> {
        let token = self.lock().await?;
        let result = async {
            let history = self.adapter.history().await?;
            let row = history
                .iter()
                .rev()
                .find(|r| r.package == package && r.name == name && r.status == Status::Running)
                .ok_or_else(|| MigrateError::NothingToResolve {
                    package: package.to_string(),
                    name: name.to_string(),
                })?;
            let (status, note) = if applied {
                (Status::Success, None)
            } else {
                (Status::Failed, Some("interrupted; resolved as failed"))
            };
            self.adapter
                .finish(row.id, status, Duration::ZERO, note)
                .await?;
            Ok(Report {
                entries: vec![format!("{package}:{name}")],
                ..Report::default()
            })
        }
        .await;
        self.finish_run(&token, result).await
    }

    /// Remove the lock row, whoever holds it.
    pub async fn force_unlock(&mut self) -> Result<Option<LockInfo>, MigrateError> {
        self.adapter.create_tables().await?;
        Ok(self.adapter.force_unlock().await?)
    }

    // --- Validation ----------------------------------------------------

    /// Validate packages and work out what's in scope, in package order.
    fn scope(&self, target: Option<&Target>) -> Result<Vec<Scoped<'p>>, MigrateError> {
        let engine = self.adapter.engine();
        let mut by_name: BTreeMap<&str, &'p Package> = BTreeMap::new();
        for package in &self.packages {
            if by_name.insert(package.name(), package).is_some() {
                return Err(MigrateError::DuplicatePackage(package.name().to_string()));
            }
            if package.engine(&engine).is_none() {
                return Err(MigrateError::EngineNotInPackage {
                    package: package.name().to_string(),
                    engine: engine.clone(),
                });
            }
        }

        for package in by_name.values() {
            for dependency in &package.manifest().dependencies {
                let Some(dep) = by_name.get(dependency.name.as_str()) else {
                    return Err(MigrateError::MissingDependency {
                        package: package.name().to_string(),
                        dependency: dependency.name.clone(),
                    });
                };
                let dep = dep.engine(&engine).expect("checked above");
                for requirement in &dependency.requires {
                    let (met, text) = match requirement {
                        crate::package::format::Requirement::Change { name } => {
                            (dep.has_change(name), format!("change `{name}`"))
                        }
                        crate::package::format::Requirement::Plan { name } => {
                            (dep.plans.contains_key(name), format!("plan `{name}`"))
                        }
                    };
                    if !met {
                        return Err(MigrateError::RequirementNotMet {
                            package: package.name().to_string(),
                            dependency: dependency.name.clone(),
                            requirement: text,
                        });
                    }
                }
            }
        }

        // Order packages: dependencies first, then by name.
        let mut order: Vec<&str> = Vec::new();
        let mut placed: BTreeSet<&str> = BTreeSet::new();
        while placed.len() < by_name.len() {
            let ready = by_name.iter().find(|(name, package)| {
                !placed.contains(*name)
                    && package
                        .manifest()
                        .dependencies
                        .iter()
                        .all(|d| placed.contains(d.name.as_str()))
            });
            let Some((name, _)) = ready else {
                let stuck: Vec<_> = by_name
                    .keys()
                    .filter(|n| !placed.contains(*n))
                    .map(|n| format!("`{n}`"))
                    .collect();
                return Err(MigrateError::DependencyCycle(stuck.join(", ")));
            };
            placed.insert(name);
            order.push(name);
        }

        // Narrow to the target's package and its dependencies.
        let in_scope: BTreeSet<&str> = match target {
            None => order.iter().copied().collect(),
            Some(target) => {
                if !by_name.contains_key(target.package.as_str()) {
                    return Err(MigrateError::TargetNotFound {
                        package: target.package.clone(),
                        entry: target.entry.clone(),
                    });
                }
                let mut set = BTreeSet::new();
                let mut stack = vec![target.package.as_str()];
                while let Some(name) = stack.pop() {
                    if set.insert(name) {
                        stack.extend(
                            by_name[name]
                                .manifest()
                                .dependencies
                                .iter()
                                .map(|d| d.name.as_str()),
                        );
                    }
                }
                set
            }
        };

        let mut scope = Vec::new();
        for name in order.into_iter().filter(|n| in_scope.contains(n)) {
            let package = by_name[name];
            let engine_package = package.engine(&engine).expect("checked above");
            let mut upto = engine_package.metadata.sequence.len();
            if let Some(target) = target
                && target.package == name
                && !target.entry.is_empty()
            {
                upto = find_entry(engine_package, &target.entry)
                    .map(|i| i + 1)
                    .ok_or_else(|| MigrateError::TargetNotFound {
                        package: name.to_string(),
                        entry: target.entry.clone(),
                    })?;
            }
            scope.push(Scoped {
                package,
                engine: engine_package,
                upto,
            });
        }
        Ok(scope)
    }

    fn check_vars(&self, scope: &[Scoped<'_>]) -> Result<(), MigrateError> {
        for scoped in scope {
            for var in &scoped.package.manifest().vars {
                if var.default.is_none() && !self.options.vars.contains_key(&var.name) {
                    return Err(MigrateError::MissingVariable {
                        package: scoped.name().to_string(),
                        name: var.name.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Check history against the packages in scope. Returns the history.
    async fn check_history(
        &mut self,
        scope: &[Scoped<'_>],
        report: &mut Report,
    ) -> Result<Vec<HistoryRow>, MigrateError> {
        let names: BTreeSet<&str> = scope.iter().map(Scoped::name).collect();
        let history = self.adapter.history().await?;
        if let Some(row) = history
            .iter()
            .find(|r| r.status == Status::Running && names.contains(r.package.as_str()))
        {
            return Err(MigrateError::ResolveRequired {
                package: row.package.clone(),
                name: row.name.clone(),
            });
        }
        self.adapter.delete_pending().await?;
        let history: Vec<HistoryRow> = history
            .into_iter()
            .filter(|r| r.status != Status::Pending)
            .collect();

        for scoped in scope {
            for row in history
                .iter()
                .filter(|r| r.applied() && r.package == scoped.name())
            {
                check_row(scoped, row)?;
            }
        }

        let has_released_plan = history.iter().any(|r| r.applied() && r.is_plan);
        for scoped in scope {
            if !scoped.package.manifest().release && has_released_plan {
                match self.options.dev_package_policy {
                    DevPackagePolicy::Allow => {}
                    DevPackagePolicy::Warn => report.warnings.push(format!(
                        "package `{}` is a development build, and this database already has a \
                         released plan applied",
                        scoped.name()
                    )),
                    DevPackagePolicy::Refuse => {
                        return Err(MigrateError::DevPackageRefused(scoped.name().to_string()));
                    }
                }
            }
        }
        Ok(history)
    }

    // --- Runs ----------------------------------------------------------

    async fn lock(&mut self) -> Result<String, MigrateError> {
        let info = LockInfo {
            token: random_token(),
            owner_host: hostname(),
            owner_pid: std::process::id(),
            runner: self.options.runner.clone(),
            acquired_at: None,
            heartbeat_at: None,
        };
        match self.adapter.lock(&info, self.options.lock_timeout).await {
            Ok(()) => Ok(info.token),
            Err(LockError::Held(owner)) => Err(MigrateError::LockHeld(owner.map(Box::new))),
            Err(LockError::Db(e)) => Err(e.into()),
        }
    }

    async fn finish_run(
        &mut self,
        token: &str,
        result: Result<Report, MigrateError>,
    ) -> Result<Report, MigrateError> {
        let unlocked = self.adapter.unlock(token).await;
        let report = result?;
        unlocked?;
        for warning in &report.warnings {
            log::warn!("{warning}");
        }
        Ok(report)
    }

    async fn apply_locked(
        &mut self,
        scope: &[Scoped<'p>],
        token: &str,
    ) -> Result<Report, MigrateError> {
        let mut report = Report::default();
        let history = self.check_history(scope, &mut report).await?;

        if history.is_empty() && !self.options.allow_existing_tables {
            let tables = self.adapter.existing_tables(TABLES_SHOWN + 1).await?;
            if !tables.is_empty() {
                return Err(MigrateError::UntrackedDatabase { tables });
            }
        }

        // Pending entries.
        let mut todo = Vec::new();
        for scoped in scope {
            for entry in scoped.entries() {
                if !is_applied(&history, scoped.name(), entry) {
                    todo.push((scoped, entry));
                }
            }
        }

        // A shell row for each.
        let mut pending = Vec::new();
        for (scoped, entry) in todo {
            let row = new_row(scoped, entry, Status::Pending, false, &self.options.runner);
            let id = self.adapter.insert(&row).await?;
            pending.push((scoped, entry, id));
        }

        for (scoped, entry, id) in pending {
            if !self.adapter.heartbeat(token).await? {
                return Err(MigrateError::LockLost);
            }
            self.adapter.set_running(id).await?;
            let started = Instant::now();
            let result = match entry {
                SequenceEntry::Plan { .. } => Ok(()),
                SequenceEntry::Change { name, revision, .. } => {
                    let change = scoped.engine.change(name, *revision).expect("loaded");
                    let deployed = self
                        .run_script(scoped, name, *revision, ScriptKind::Deploy, &change.deploy)
                        .await;
                    match (deployed, &change.verify) {
                        (Ok(()), Some(verify)) => {
                            let verified = self
                                .run_script(scoped, name, *revision, ScriptKind::Verify, verify)
                                .await;
                            if let Err(verify) = verified {
                                // The deploy committed: undo it, or leave it to be resolved.
                                return Err(self
                                    .unverified(scoped, name, *revision, id, started, verify)
                                    .await);
                            }
                            Ok(())
                        }
                        (deployed, _) => deployed,
                    }
                }
            };
            match result {
                Ok(()) => {
                    self.adapter
                        .finish(id, Status::Success, started.elapsed(), None)
                        .await?;
                    report
                        .entries
                        .push(format!("{}:{}", scoped.name(), label(entry)));
                }
                Err(e) => {
                    self.adapter.rollback_quietly().await;
                    let message = e.to_string();
                    self.adapter
                        .finish(id, Status::Failed, started.elapsed(), Some(&message))
                        .await?;
                    return Err(e);
                }
            }
        }

        let failures = self.reverify(scope).await?;
        if !failures.is_empty() {
            match self.options.verify_failure_policy {
                VerifyFailurePolicy::Warn => {
                    for failure in &failures {
                        report.warnings.push(format!("re-verify failed: {failure}"));
                    }
                    report.verify_failures = failures;
                }
                VerifyFailurePolicy::Error => return Err(MigrateError::VerifyFailed(failures)),
            }
        }
        Ok(report)
    }

    /// After a deploy committed and its verify failed: run the change's
    /// revert script and record it `failed`, so the next run deploys it
    /// cleanly. Without a revert script, or if the revert fails too, leave
    /// the row `running`, so the next run stops until it's resolved.
    async fn unverified(
        &mut self,
        scoped: &Scoped<'p>,
        name: &str,
        revision: u32,
        id: i64,
        started: Instant,
        verify: MigrateError,
    ) -> MigrateError {
        self.adapter.rollback_quietly().await;
        let change = scoped.engine.change(name, revision).expect("loaded");
        let revert = match &change.revert {
            Some(revert) => self
                .run_script(scoped, name, revision, ScriptKind::Revert, revert)
                .await
                .err(),
            None => None,
        };
        let (status, message, error) = if change.revert.is_some() && revert.is_none() {
            let message = format!("{verify}; the deploy was reverted");
            (Status::Failed, message, verify)
        } else {
            self.adapter.rollback_quietly().await;
            let error = MigrateError::UnverifiedDeploy {
                package: scoped.name().to_string(),
                change: name.to_string(),
                verify: Box::new(verify),
                revert: revert.map(Box::new),
            };
            (Status::Running, error.to_string(), error)
        };
        if let Err(e) = self
            .adapter
            .finish(id, status, started.elapsed(), Some(&message))
            .await
        {
            return e.into();
        }
        error
    }

    async fn baseline_locked(&mut self, scope: &[Scoped<'p>]) -> Result<Report, MigrateError> {
        let mut report = Report::default();
        let history = self.check_history(scope, &mut report).await?;

        let mut entries = Vec::new();
        for scoped in scope {
            for entry in scoped.entries() {
                if !is_applied(&history, scoped.name(), entry) {
                    entries.push((scoped, entry));
                }
            }
        }

        if self.options.baseline_verify {
            let ends = baseline_end_points(&entries);
            for (scoped, entry) in &entries {
                if let SequenceEntry::Change { name, revision, .. } = entry {
                    if !ends.contains(&(scoped.name(), name.as_str(), *revision)) {
                        continue;
                    }
                    let change = scoped.engine.change(name, *revision).expect("loaded");
                    if let Some(verify) = &change.verify
                        && let Err(e) = self
                            .run_script(scoped, name, *revision, ScriptKind::Verify, verify)
                            .await
                    {
                        self.adapter.rollback_quietly().await;
                        return Err(MigrateError::VerifyFailed(vec![e.to_string()]));
                    }
                }
            }
        }

        for (scoped, entry) in entries {
            let row = new_row(scoped, entry, Status::Success, true, &self.options.runner);
            self.adapter.insert(&row).await?;
            report
                .entries
                .push(format!("{}:{}", scoped.name(), label(entry)));
        }
        Ok(report)
    }

    async fn revert_locked(
        &mut self,
        scoped: &Scoped<'p>,
        target: Option<&str>,
        token: &str,
    ) -> Result<Report, MigrateError> {
        let mut report = Report::default();
        let package = scoped.name();

        // Dependents with applied entries block the revert.
        let history = self.adapter.history().await?;
        for other in &self.packages {
            let depends = other
                .manifest()
                .dependencies
                .iter()
                .any(|d| d.name == package);
            if depends
                && history
                    .iter()
                    .any(|r| r.applied() && r.package == other.name())
            {
                return Err(MigrateError::RevertBlockedByDependents {
                    package: package.to_string(),
                    dependent: other.name().to_string(),
                });
            }
        }

        let history = self
            .check_history(std::slice::from_ref(scoped), &mut report)
            .await?;
        let applied: Vec<&HistoryRow> = history
            .iter()
            .filter(|r| r.applied() && r.package == package)
            .collect();

        let stop_id = match target {
            None => None,
            Some(entry) => {
                let (name, is_plan) = parse_entry(entry);
                let row = applied
                    .iter()
                    .rev()
                    .find(|r| r.name == name && r.is_plan == is_plan)
                    .ok_or_else(|| MigrateError::TargetNotFound {
                        package: package.to_string(),
                        entry: entry.to_string(),
                    })?;
                Some(row.id)
            }
        };
        let rows: Vec<&HistoryRow> = applied
            .into_iter()
            .rev()
            .take_while(|r| stop_id.is_none_or(|id| r.id > id))
            .collect();

        // Check everything before reverting anything.
        for row in &rows {
            if !row.is_plan {
                let change = scoped
                    .engine
                    .change(&row.name, row.revision)
                    .expect("checked by check_history");
                if change.revert.is_none() {
                    return Err(MigrateError::NoRevertScript {
                        package: package.to_string(),
                        change: row.name.clone(),
                    });
                }
            }
        }

        for row in rows {
            if !self.adapter.heartbeat(token).await? {
                return Err(MigrateError::LockLost);
            }
            if !row.is_plan {
                let change = scoped
                    .engine
                    .change(&row.name, row.revision)
                    .expect("checked");
                let revert = change.revert.as_ref().expect("checked");
                if let Err(e) = self
                    .run_script(scoped, &row.name, row.revision, ScriptKind::Revert, revert)
                    .await
                {
                    self.adapter.rollback_quietly().await;
                    return Err(e);
                }
            }
            self.adapter.mark_reverted(row.id).await?;
            let label = if row.is_plan {
                format!("@{}", row.name)
            } else {
                row.name.clone()
            };
            report.entries.push(format!("{package}:{label}"));
        }
        Ok(report)
    }

    /// Re-run the verify steps of each package's `verify_after` changes that
    /// are applied. Returns failures.
    async fn reverify(&mut self, scope: &[Scoped<'p>]) -> Result<Vec<String>, MigrateError> {
        let history = self.adapter.history().await?;
        let mut targets = Vec::new();
        for scoped in scope {
            for change_ref in &scoped.engine.metadata.verify_after {
                let applied = history.iter().any(|r| {
                    r.applied()
                        && !r.is_plan
                        && r.package == scoped.name()
                        && r.name == change_ref.name
                        && r.revision == change_ref.revision
                });
                if let Some(change) = scoped.engine.change(&change_ref.name, change_ref.revision)
                    && applied
                    && let Some(verify) = &change.verify
                {
                    targets.push((scoped, change_ref, verify));
                }
            }
        }
        if targets.is_empty() {
            return Ok(Vec::new());
        }

        let saved = self
            .adapter
            .limit_statements(self.options.verify_timeout)
            .await?;
        let mut failures = Vec::new();
        for (scoped, change_ref, verify) in targets {
            if let Err(e) = self
                .run_script(
                    scoped,
                    &change_ref.name,
                    change_ref.revision,
                    ScriptKind::Verify,
                    verify,
                )
                .await
            {
                self.adapter.rollback_quietly().await;
                failures.push(e.to_string());
            }
        }
        self.adapter.restore_settings(saved).await?;
        Ok(failures)
    }

    async fn run_script(
        &mut self,
        scoped: &Scoped<'p>,
        change: &str,
        revision: u32,
        kind: ScriptKind,
        script: &Script,
    ) -> Result<(), MigrateError> {
        let engine = self.adapter.engine();
        let defaults: HashMap<&str, &str> = scoped
            .package
            .manifest()
            .vars
            .iter()
            .filter_map(|v| v.default.as_deref().map(|d| (v.name.as_str(), d)))
            .collect();
        let fail = |step: usize, error: String| {
            MigrateError::StepFailed(Box::new(StepFailure {
                package: scoped.name().to_string(),
                change: change.to_string(),
                revision,
                script: kind,
                step: step + 1,
                source_location: script.steps[step].source.to_string(),
                error,
            }))
        };

        for (i, step) in script.steps.iter().enumerate() {
            let sql = match step.action() {
                Some(StepAction::Sql(sql)) => sql
                    .render(&engine, |name| {
                        self.options
                            .vars
                            .get(name)
                            .map(String::as_str)
                            .or_else(|| defaults.get(name).copied())
                    })
                    .map_err(|name| MigrateError::MissingVariable {
                        package: scoped.name().to_string(),
                        name,
                    })?,
                Some(StepAction::Copy(copy)) => {
                    let data = scoped
                        .package
                        .read_change_file(&engine, change, revision, &copy.file)
                        .map_err(|e| fail(i, format!("can't read `{}`: {e}", copy.file)))?;
                    self.adapter
                        .copy(copy, &data)
                        .await
                        .map_err(|e| fail(i, e.to_string()))?;
                    continue;
                }
                None => return Err(fail(i, "invalid step".to_string())),
            };
            self.adapter
                .execute(&sql)
                .await
                .map_err(|e| fail(i, e.to_string()))?;
        }

        if self.adapter.in_transaction().await? {
            self.adapter.rollback_quietly().await;
            return Err(MigrateError::TransactionLeftOpen {
                package: scoped.name().to_string(),
                change: change.to_string(),
                script: kind,
            });
        }
        Ok(())
    }
}

/// The blocking API, for sync adapters (see [`Migrator::blocking`]).
pub struct Blocking<'m, 'p, A: Adapter>(&'m mut Migrator<'p, A>);

impl<A: Adapter> Blocking<'_, '_, A> {
    pub fn apply(&mut self, target: Option<&Target>) -> Result<Report, MigrateError> {
        block_on(self.0.apply(target))
    }

    pub fn baseline(&mut self, target: &Target) -> Result<Report, MigrateError> {
        block_on(self.0.baseline(target))
    }

    pub fn revert(&mut self, package: &str, target: Option<&str>) -> Result<Report, MigrateError> {
        block_on(self.0.revert(package, target))
    }

    pub fn resolve(
        &mut self,
        package: &str,
        name: &str,
        applied: bool,
    ) -> Result<Report, MigrateError> {
        block_on(self.0.resolve(package, name, applied))
    }

    pub fn history(&mut self) -> Result<Vec<HistoryRow>, MigrateError> {
        block_on(self.0.history())
    }

    pub fn force_unlock(&mut self) -> Result<Option<LockInfo>, MigrateError> {
        block_on(self.0.force_unlock())
    }

    #[doc(hidden)]
    pub fn rebase_revert(&mut self, rows: &[RebaseRevert]) -> Result<Report, MigrateError> {
        block_on(self.0.rebase_revert(rows))
    }
}

/// Run a future to completion on this thread.
///
/// Only for futures that don't need an async runtime, i.e. sync adapters.
pub fn block_on<F: Future>(future: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    struct ThreadWaker(std::thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    let mut future = std::pin::pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

fn parse_entry(entry: &str) -> (&str, bool) {
    match entry.strip_prefix('@') {
        Some(plan) => (plan, true),
        None => (entry, false),
    }
}

/// The last sequence position of `name` / `@name`.
fn find_entry(package: &EnginePackage, entry: &str) -> Option<usize> {
    let (name, is_plan) = parse_entry(entry);
    package
        .metadata
        .sequence
        .iter()
        .rposition(|e| e.name() == name && e.is_plan() == is_plan)
}

fn label(entry: &SequenceEntry) -> String {
    match entry {
        SequenceEntry::Plan { name, .. } => format!("@{name}"),
        SequenceEntry::Change { name, .. } => name.clone(),
    }
}

/// How many existing tables apply names when it refuses a database.
const TABLES_SHOWN: usize = 5;

fn tables_list(tables: &[String]) -> String {
    let mut shown = tables
        .iter()
        .take(TABLES_SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if tables.len() > TABLES_SHOWN {
        shown.push_str(", …");
    }
    shown
}

/// `(package, change, revision)`.
type ChangeKey<'a> = (&'a str, &'a str, u32);

/// The changes a baseline verifies: those no other collected change comes
/// after, following `requires` through all of the package's changes. A later
/// change may legitimately undo what an earlier one's verify checks, as with
/// re-verifying. If a collected change has no `requires` (runway 0.1.x),
/// every change is verified.
fn baseline_end_points<'a>(
    entries: &[(&'a Scoped<'_>, &'a SequenceEntry)],
) -> std::collections::HashSet<ChangeKey<'a>> {
    use std::collections::{HashMap, HashSet};
    let mut all = HashSet::new();
    let mut packages: HashMap<&str, &EnginePackage> = HashMap::new();
    let mut complete = true;
    for (scoped, entry) in entries {
        let SequenceEntry::Change { name, revision, .. } = entry else {
            continue;
        };
        all.insert((scoped.name(), name.as_str(), *revision));
        packages.insert(scoped.name(), scoped.engine);
        let change = scoped.engine.change(name, *revision).expect("loaded");
        complete &= change.manifest.requires.is_some();
    }
    if !complete {
        return all;
    }
    let requires = |key: ChangeKey<'a>| -> Vec<ChangeKey<'a>> {
        let (package, name, revision) = key;
        packages[package]
            .change(name, revision)
            .and_then(|c| c.manifest.requires.as_ref())
            .map(|r| {
                r.iter()
                    .map(|r| (package, r.name.as_str(), r.revision))
                    .collect()
            })
            .unwrap_or_default()
    };
    // Everything before a collected change, transitively, is covered by it.
    let mut covered = HashSet::new();
    let mut stack: Vec<_> = all.iter().flat_map(|&key| requires(key)).collect();
    while let Some(key) = stack.pop() {
        if covered.insert(key) {
            stack.extend(requires(key));
        }
    }
    all.retain(|key| !covered.contains(key));
    all
}

fn is_applied(history: &[HistoryRow], package: &str, entry: &SequenceEntry) -> bool {
    history.iter().any(|r| {
        r.applied()
            && r.package == package
            && r.name == entry.name()
            && r.is_plan == entry.is_plan()
            && r.revision == entry.revision()
    })
}

fn check_row(scoped: &Scoped<'_>, row: &HistoryRow) -> Result<(), MigrateError> {
    let entry = scoped.engine.metadata.sequence.iter().find(|e| {
        e.name() == row.name && e.is_plan() == row.is_plan && e.revision() == row.revision
    });
    let Some(entry) = entry else {
        return Err(MigrateError::DatabaseAhead {
            package: row.package.clone(),
            kind: row.kind(),
            name: row.name.clone(),
        });
    };
    let hash = if row.is_plan {
        scoped.engine.plans.get(&row.name).map(|p| p.hash.as_str())
    } else {
        scoped
            .engine
            .change(&row.name, row.revision)
            .map(|c| c.manifest.hash.as_str())
    };
    if hash != Some(row.hash.as_str()) {
        return Err(MigrateError::HashMismatch {
            package: row.package.clone(),
            kind: row.kind(),
            name: row.name.clone(),
            released: entry.released(),
            hint: if entry.released() {
                "; released changes are frozen, so fix forward with a new change"
            } else {
                "; it's unreleased, so run `runway rebase` to re-apply it"
            },
        });
    }
    Ok(())
}

fn new_row<'a>(
    scoped: &Scoped<'a>,
    entry: &'a SequenceEntry,
    status: Status,
    baseline: bool,
    runner: &'a str,
) -> NewRow<'a> {
    let (hash, revert_hash) = match entry {
        SequenceEntry::Plan { name, .. } => (scoped.engine.plans[name].hash.as_str(), None),
        SequenceEntry::Change { name, revision, .. } => {
            let manifest = &scoped
                .engine
                .change(name, *revision)
                .expect("loaded")
                .manifest;
            (manifest.hash.as_str(), manifest.revert_hash.as_deref())
        }
    };
    NewRow {
        package: scoped.name(),
        name: entry.name(),
        revision: entry.revision(),
        is_plan: entry.is_plan(),
        hash,
        revert_hash,
        status,
        baseline,
        runner,
    }
}

fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..2u8 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u8(i);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

fn hostname() -> String {
    ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|v| std::env::var(v).ok())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}
