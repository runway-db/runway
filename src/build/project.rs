//! A project: `runway.toml`, `changes/` and `plans/`, and building it for
//! an engine (compiling, ordering, hashing and checking plan locks).

use super::change::{Change, Requirement};
use super::compile::Compiler;
use super::error::{BuildError, validate_name};
use super::plan::{LOCK_FORMAT, LockEntry, Plan, PlanLock};
use crate::DatabaseEngine;
use crate::package::Package;
use crate::package::format::{self, Step};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// `runway.toml`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub name: String,
    pub engines: Vec<DatabaseEngine>,
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, DependencyConfig>,
    #[serde(default)]
    pub defaults: DefaultsConfig,
}

/// `[defaults]`: how `runway add` fills things in.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultsConfig {
    #[serde(default)]
    pub requires: RequiresDefault,
}

/// What `runway add change` puts in `requires` when none are given.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum RequiresDefault {
    /// The graph's current end points.
    #[default]
    Tips,
    /// Nothing.
    None,
}

/// An entry under `[dependencies]`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependencyConfig {
    /// A dependency project (with `runway.toml`) or a built package,
    /// relative to this project. Used to check requirements when packaging.
    #[serde(default)]
    pub path: Option<PathBuf>,
}

impl ProjectConfig {
    pub(crate) fn load(root: &Path) -> Result<Self, BuildError> {
        let path = root.join("runway.toml");
        let text = std::fs::read_to_string(&path).map_err(|e| BuildError::io(&path, e))?;
        let config_error = |message: String| BuildError::Config {
            path: path.clone(),
            message,
        };
        let mut config: Self = toml::from_str(&text).map_err(|e| {
            let hint = if e.message().contains("missing field `name`") {
                "; add e.g. `name = \"app\"`, which identifies this project's changes in history"
            } else {
                ""
            };
            config_error(format!("{}{hint}", e.message()))
        })?;
        validate_name("project", &config.name).map_err(|e| config_error(e.to_string()))?;
        if config.engines.is_empty() {
            return Err(config_error(
                "no engines are listed; add e.g. `engines = [\"postgres\"]`".to_string(),
            ));
        }
        config.engines.sort();
        config.engines.dedup();
        for name in config.dependencies.keys() {
            validate_name("package", name).map_err(|e| config_error(e.to_string()))?;
            if *name == config.name {
                return Err(config_error(format!("`{name}` can't depend on itself")));
            }
        }
        Ok(config)
    }
}

/// An entry of the execution order.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Node {
    Change(String),
    Plan(String),
}

impl Node {
    pub fn name(&self) -> &str {
        match self {
            Self::Change(n) | Self::Plan(n) => n,
        }
    }
}

impl std::fmt::Display for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Change(n) => write!(f, "{n}"),
            Self::Plan(n) => write!(f, "@{n}"),
        }
    }
}

/// A change compiled for one engine.
#[derive(Clone, Debug)]
pub struct CompiledChange {
    pub name: String,
    pub revision: u32,
    pub deploy: Vec<Step>,
    pub revert: Option<Vec<Step>>,
    pub verify: Option<Vec<Step>>,
    pub hash: String,
    pub revert_hash: Option<String>,
    /// Data files read by copy steps, by path in the change directory.
    pub data: BTreeMap<String, Vec<u8>>,
    /// Part of a locked plan.
    pub released: bool,
    /// The changes (keys) this one comes after: its requirements, with plans
    /// replaced by what they contain, and the revision it replaces.
    pub requires: Vec<String>,
}

/// A plan built for one engine.
#[derive(Clone, Debug)]
pub struct BuiltPlan {
    pub name: String,
    pub parent: Option<String>,
    /// The changes between the parent plan and this plan, in order.
    pub entries: Vec<LockEntry>,
    pub hash: String,
    pub locked: bool,
}

/// A project built for one engine.
#[derive(Clone, Debug)]
pub struct EngineBuild {
    pub engine: DatabaseEngine,
    pub sequence: Vec<Node>,
    pub changes: BTreeMap<String, CompiledChange>,
    pub plans: BTreeMap<String, BuiltPlan>,
    /// Changes to re-verify after every migration (see the package format).
    pub verify_after: Vec<String>,
    /// Requirements on dependency packages, with the first change needing each.
    pub external: BTreeMap<Requirement, String>,
}

/// A loaded project.
#[derive(Clone, Debug)]
pub struct Project {
    root: PathBuf,
    config: ProjectConfig,
    changes: BTreeMap<String, Change>,
    plans: BTreeMap<String, Plan>,
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), BuildError> {
    std::fs::create_dir_all(to).map_err(|e| BuildError::io(to, e))?;
    for entry in std::fs::read_dir(from).map_err(|e| BuildError::io(from, e))? {
        let entry = entry.map_err(|e| BuildError::io(from, e))?;
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target).map_err(|e| BuildError::io(&target, e))?;
        }
    }
    Ok(())
}

/// Set the top-level `revision` in `change.toml` text, keeping the rest.
fn set_revision(text: &str, revision: u32) -> String {
    let mut out = String::new();
    let mut done = false;
    let mut top_level = true;
    for line in text.lines() {
        if line.trim_start().starts_with('[') {
            top_level = false;
        }
        let is_revision = top_level
            && line
                .split_once('=')
                .is_some_and(|(key, _)| key.trim() == "revision");
        if is_revision && !done {
            out += &format!("revision = {revision}\n");
            done = true;
        } else {
            out += line;
            out.push('\n');
        }
    }
    if done {
        out
    } else {
        format!("revision = {revision}\n{out}")
    }
}

/// Earlier revisions of each change are numbered 1 to n-1, below the
/// current one.
fn check_revisions(changes: &BTreeMap<String, Change>) -> Result<(), BuildError> {
    for change in changes.values().filter(|c| c.is_frozen()) {
        let error = |message: String| BuildError::Config {
            path: change.dir().join("change.toml"),
            message,
        };
        let Some(current) = changes.get(change.name()) else {
            return Err(error(format!(
                "there's no `changes/{}/` for this earlier revision",
                change.name()
            )));
        };
        if change.revision() >= current.revision() {
            return Err(error(format!(
                "`{}` is at revision {}; earlier revisions must be below it",
                current.name(),
                current.revision()
            )));
        }
    }
    for current in changes.values().filter(|c| !c.is_frozen()) {
        for revision in 1..current.revision() {
            let key = format!("{}@{revision}", current.name());
            if !changes.contains_key(&key) {
                return Err(BuildError::Config {
                    path: current.dir().join("change.toml"),
                    message: format!(
                        "revision {} needs every earlier revision, but `changes/{key}/` is missing",
                        current.revision()
                    ),
                });
            }
        }
    }
    Ok(())
}

fn subdirectories(dir: &Path) -> Result<Vec<PathBuf>, BuildError> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| BuildError::io(dir, e))? {
        let entry = entry.map_err(|e| BuildError::io(dir, e))?;
        let name = entry.file_name();
        if entry.path().is_dir() && !name.to_string_lossy().starts_with('.') {
            dirs.push(entry.path());
        }
    }
    dirs.sort();
    Ok(dirs)
}

impl Project {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, BuildError> {
        let root = root.as_ref().to_path_buf();
        log::debug!("loading project from {root:?}");
        let config = ProjectConfig::load(&root)?;
        let mut changes = BTreeMap::new();
        for dir in subdirectories(&root.join("changes"))? {
            let change = Change::load(&dir)?;
            changes.insert(change.key(), change);
        }
        check_revisions(&changes)?;
        let mut plans = BTreeMap::new();
        for dir in subdirectories(&root.join("plans"))? {
            let plan = Plan::load(&dir)?;
            plans.insert(plan.name().to_string(), plan);
        }
        Ok(Self {
            root,
            config,
            changes,
            plans,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    pub fn config(&self) -> &ProjectConfig {
        &self.config
    }

    pub fn engines(&self) -> &[DatabaseEngine] {
        &self.config.engines
    }

    /// The current revision of every change.
    pub fn changes(&self) -> impl Iterator<Item = &Change> {
        self.changes.values().filter(|c| !c.is_frozen())
    }

    /// A change's frozen earlier revisions, oldest first.
    pub fn revisions(&self, name: &str) -> Vec<&Change> {
        let mut revisions: Vec<&Change> = self
            .changes
            .values()
            .filter(|c| c.is_frozen() && c.name() == name)
            .collect();
        revisions.sort_by_key(|c| c.revision());
        revisions
    }

    pub fn change(&self, name: &str) -> Option<&Change> {
        self.changes.get(name)
    }

    pub fn plans(&self) -> impl Iterator<Item = &Plan> {
        self.plans.values()
    }

    pub fn plan(&self, name: &str) -> Option<&Plan> {
        self.plans.get(name)
    }

    /// Build every engine the project targets.
    pub fn build_all(&self) -> Result<Vec<EngineBuild>, BuildError> {
        self.engines().iter().map(|e| self.build(e)).collect()
    }

    /// Compile, order and hash the project for one engine, checking locked
    /// plans.
    pub fn build(&self, engine: &DatabaseEngine) -> Result<EngineBuild, BuildError> {
        let mut changes = BTreeMap::new();
        let mut external = BTreeMap::new();
        for change in self.changes.values() {
            if !change.enabled_for_engine(engine) {
                continue;
            }
            let compiled = self.compile_change(change, engine)?;
            for requirement in change.requires_for_engine(engine)? {
                if requirement.package().is_some() {
                    external
                        .entry(requirement)
                        .or_insert_with(|| change.name().to_string());
                }
            }
            changes.insert(change.key(), compiled);
        }

        let graph = self.graph(engine, &changes)?;
        let sequence = graph.order()?;
        for (key, change) in changes.iter_mut() {
            change.requires = graph.required_changes(&Node::Change(key.clone()));
        }

        // Plans, in order (a parent comes before its children).
        let mut plans: BTreeMap<String, BuiltPlan> = BTreeMap::new();
        for node in &sequence {
            let Node::Plan(name) = node else { continue };
            let plan = &self.plans[name];
            let parent_ancestors = match plan.parent() {
                Some(parent) => graph.ancestors(&Node::Plan(parent.to_string())),
                None => HashSet::new(),
            };
            let ancestors = graph.ancestors(node);
            let entries: Vec<LockEntry> = sequence
                .iter()
                .filter(|n| ancestors.contains(*n) && !parent_ancestors.contains(*n))
                .filter_map(|n| match n {
                    Node::Change(c) => Some(&changes[c]),
                    Node::Plan(_) => None,
                })
                .map(|c| LockEntry {
                    name: c.name.clone(),
                    revision: c.revision,
                    hash: c.hash.clone(),
                })
                .collect();

            if let Some(lock) = plan.lock() {
                check_lock(name, engine, lock, &entries)?;
            }

            let parent_hash = plan.parent().map(|p| plans[p].hash.as_str());
            let hash = plan_hash(name, parent_hash, &entries);
            plans.insert(
                name.clone(),
                BuiltPlan {
                    name: name.clone(),
                    parent: plan.parent().map(str::to_string),
                    entries,
                    hash,
                    locked: plan.is_locked(),
                },
            );
        }

        for plan in plans.values().filter(|p| p.locked) {
            for entry in &plan.entries {
                if let Some(change) = changes.get_mut(&self.key_for(&entry.name, entry.revision)) {
                    change.released = true;
                }
            }
        }
        if let Some(frozen) = changes
            .iter()
            .find(|(key, c)| !c.released && self.changes[*key].is_frozen())
            .map(|(key, _)| key)
        {
            return Err(BuildError::Config {
                path: self.changes[frozen].dir().join("change.toml"),
                message: format!(
                    "`{frozen}` isn't in a locked plan for {engine}; earlier revisions are only made by `runway rework` of a released change"
                ),
            });
        }

        let verify_after = verify_after(&sequence, &graph, &changes, &plans);

        Ok(EngineBuild {
            engine: engine.clone(),
            sequence,
            changes,
            plans,
            verify_after,
            external,
        })
    }

    fn compile_change(
        &self,
        change: &Change,
        engine: &DatabaseEngine,
    ) -> Result<CompiledChange, BuildError> {
        let mut data = BTreeMap::new();
        let mut compile = |kind: &str| -> Result<Option<Vec<Step>>, BuildError> {
            let Some(path) = change.script_path(kind, engine) else {
                return Ok(None);
            };
            let label = path
                .strip_prefix(&self.root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let mut compiler = Compiler::new(engine.clone(), &self.root, self.config.vars.clone());
            let steps = compiler
                .compile_file(&path, &label)
                .map_err(|e| BuildError::Compile {
                    engine: engine.clone(),
                    source: Box::new(e),
                })?;
            data.append(&mut compiler.take_data());
            Ok(Some(steps))
        };
        let deploy = compile("deploy")?.ok_or_else(|| BuildError::MissingDeployScript {
            change: change.name().to_string(),
            engine: engine.clone(),
        })?;
        let revert = compile("revert")?;
        let verify = compile("verify")?;

        let requires: Vec<String> = change
            .requires_for_engine(engine)?
            .iter()
            .map(ToString::to_string)
            .collect();
        let mut h = FieldHasher::new("runway-change-v2");
        h.field(change.name().as_bytes());
        h.field(change.revision().to_string().as_bytes());
        h.list(&requires);
        h.steps("deploy", Some(&deploy));
        h.steps("revert", revert.as_deref());
        h.steps("verify", verify.as_deref());
        // Only changes with copy steps have data, so other hashes are as
        // they were before copy support.
        if !data.is_empty() {
            h.field(b"data");
            h.field(data.len().to_string().as_bytes());
            for (path, bytes) in &data {
                h.field(path.as_bytes());
                h.field(bytes);
            }
        }
        let hash = h.finish();

        let revert_hash = revert.as_deref().map(revert_hash);

        Ok(CompiledChange {
            name: change.name().to_string(),
            revision: change.revision(),
            deploy,
            revert,
            verify,
            hash,
            revert_hash,
            data,
            released: false,
            requires: Vec::new(),
        })
    }

    /// The entries nothing depends on yet, for one engine, in execution
    /// order: what a new change should require.
    pub fn end_points(&self, engine: &DatabaseEngine) -> Result<Vec<Node>, BuildError> {
        let enabled: BTreeMap<String, ()> = self
            .changes
            .values()
            .filter(|c| c.enabled_for_engine(engine))
            .map(|c| (c.key(), ()))
            .collect();
        let graph = self.graph(engine, &enabled)?;
        Ok(graph
            .order()?
            .into_iter()
            .filter(|node| !graph.has_children(node))
            .collect())
    }

    /// The newest plan: the last, in execution order, that no other plan
    /// names as its parent.
    pub fn latest_plan(&self) -> Result<Option<&Plan>, BuildError> {
        let parents: BTreeSet<&str> = self.plans.values().filter_map(|p| p.parent()).collect();
        let Some(engine) = self.engines().first() else {
            return Ok(None);
        };
        let enabled: BTreeMap<String, ()> = self
            .changes
            .values()
            .filter(|c| c.enabled_for_engine(engine))
            .map(|c| (c.key(), ()))
            .collect();
        let order = self.graph(engine, &enabled)?.order()?;
        Ok(order
            .iter()
            .rev()
            .find_map(|node| match node {
                Node::Plan(name) if !parents.contains(name.as_str()) => Some(name),
                _ => None,
            })
            .map(|name| &self.plans[name]))
    }

    fn graph<T>(
        &self,
        engine: &DatabaseEngine,
        changes: &BTreeMap<String, T>,
    ) -> Result<Graph, BuildError> {
        let mut graph = Graph::default();
        for name in changes.keys() {
            graph.add_node(Node::Change(name.clone()));
        }
        for name in self.plans.keys() {
            graph.add_node(Node::Plan(name.clone()));
        }

        for name in changes.keys() {
            let child = Node::Change(name.clone());
            let change = &self.changes[name];
            // A released change's requirements mean the revisions its plan
            // locked; anything else's mean the current ones.
            let releasing = self.releasing_plan(engine, change.name(), change.revision());
            for requirement in change.requires_for_engine(engine)? {
                let parent = match &requirement {
                    Requirement::Change(parent) => {
                        match self.changes.get(&self.resolve(engine, releasing, parent)) {
                            None => None,
                            Some(c) if !c.enabled_for_engine(engine) => {
                                return Err(BuildError::RequirementDisabled {
                                    from: name.clone(),
                                    requirement: requirement.to_string(),
                                    engine: engine.clone(),
                                });
                            }
                            Some(c) => Some(Node::Change(c.key())),
                        }
                    }
                    Requirement::Plan(plan) => self
                        .plans
                        .contains_key(plan)
                        .then(|| Node::Plan(plan.clone())),
                    Requirement::ExternalChange { .. } | Requirement::ExternalPlan { .. } => {
                        // Dependency packages run first, in full.
                        continue;
                    }
                };
                let parent = parent.ok_or_else(|| BuildError::MissingRequirement {
                    from: name.clone(),
                    requirement: requirement.to_string(),
                })?;
                graph.add_edge(&parent, &child);
            }
        }

        // Each revision follows the one before it.
        for (key, change) in changes.keys().map(|k| (k, &self.changes[k])) {
            if !change.is_frozen() {
                continue;
            }
            let next = (change.revision() + 1..)
                .map(|r| self.key_for(change.name(), r))
                .take_while(|k| self.changes.contains_key(k))
                .find(|k| changes.contains_key(k));
            if let Some(next) = next {
                let next = Node::Change(next);
                graph.add_edge(&Node::Change(key.clone()), &next);
                // And after the plan that released the revision it replaces.
                if let Some(plan) = self.releasing_plan(engine, change.name(), change.revision()) {
                    graph.add_edge(&Node::Plan(plan.to_string()), &next);
                }
            }
        }

        for plan in self.plans.values() {
            let node = Node::Plan(plan.name().to_string());
            let releasing = plan.is_locked().then(|| plan.name());
            for target in plan.targets() {
                let target = &self.resolve(engine, releasing, target);
                let Some(change) = self.changes.get(target) else {
                    return Err(BuildError::MissingRequirement {
                        from: format!("@{}", plan.name()),
                        requirement: target.clone(),
                    });
                };
                // A plan may target changes that only exist for other engines.
                if change.enabled_for_engine(engine) {
                    graph.add_edge(&Node::Change(target.clone()), &node);
                }
            }
            if let Some(parent) = plan.parent() {
                if !self.plans.contains_key(parent) {
                    return Err(BuildError::MissingRequirement {
                        from: format!("@{}", plan.name()),
                        requirement: format!("@{parent}"),
                    });
                }
                graph.add_edge(&Node::Plan(parent.to_string()), &node);
            }
        }
        Ok(graph)
    }

    /// The key of `(name, revision)`: `name` for the current revision,
    /// else `name@revision`.
    fn key_for(&self, name: &str, revision: u32) -> String {
        match self.changes.get(name) {
            Some(current) if current.revision() == revision => name.to_string(),
            Some(_) => format!("{name}@{revision}"),
            None => name.to_string(),
        }
    }

    /// The locked plan whose lock lists `(name, revision)` for this engine.
    fn releasing_plan(&self, engine: &DatabaseEngine, name: &str, revision: u32) -> Option<&str> {
        self.plans
            .values()
            .find(|plan| {
                plan.lock()
                    .and_then(|lock| lock.engines.get(engine))
                    .is_some_and(|entries| {
                        entries
                            .iter()
                            .any(|e| e.name == name && e.revision == revision)
                    })
            })
            .map(Plan::name)
    }

    /// Which revision `requires = ["name"]` means: inside a locked plan,
    /// the latest revision locked by that plan or its ancestors; otherwise
    /// the current one.
    fn resolve(&self, engine: &DatabaseEngine, releasing: Option<&str>, name: &str) -> String {
        let mut plan = releasing.and_then(|p| self.plans.get(p));
        let mut locked = None;
        while let Some(p) = plan {
            if let Some(entries) = p.lock().and_then(|l| l.engines.get(engine)) {
                for entry in entries.iter().filter(|e| e.name == name) {
                    locked = locked.max(Some(entry.revision));
                }
            }
            plan = p.parent().and_then(|parent| self.plans.get(parent));
        }
        match locked {
            Some(revision) => self.key_for(name, revision),
            None => name.to_string(),
        }
    }

    /// Start a new revision of a released change: copy `changes/<name>/` to
    /// `changes/<name>@<revision>/`, bump `revision` in `changes/<name>/`,
    /// and prefill its revert scripts with the previous deploy scripts (the
    /// right revert for `CREATE OR REPLACE` objects). Returns the new
    /// revision.
    pub fn rework(&mut self, name: &str) -> Result<u32, BuildError> {
        let change = self
            .changes
            .get(name)
            .ok_or_else(|| BuildError::MissingRequirement {
                from: "rework".to_string(),
                requirement: name.to_string(),
            })?;
        let revision = change.revision();
        let released = self
            .engines()
            .iter()
            .any(|e| self.releasing_plan(e, name, revision).is_some());
        let error = |message: String| BuildError::Config {
            path: change.dir().join("change.toml"),
            message,
        };
        if !released {
            return Err(error(format!(
                "`{name}` isn't in a locked plan yet, so edit it in place instead"
            )));
        }
        let dir = change.dir().to_path_buf();
        let frozen = self.root.join("changes").join(format!("{name}@{revision}"));
        if frozen.exists() {
            return Err(error(format!("{frozen:?} already exists")));
        }

        copy_dir(&dir, &frozen)?;
        let toml_path = dir.join("change.toml");
        let text =
            std::fs::read_to_string(&toml_path).map_err(|e| BuildError::io(&toml_path, e))?;
        let text = set_revision(&text, revision + 1);
        std::fs::write(&toml_path, text).map_err(|e| BuildError::io(&toml_path, e))?;

        // Previous deploy → new revert, for every script variant: `.sql`
        // and `.<engine>.sql` (whose deploy may be the shared one).
        let mut suffixes = BTreeSet::new();
        for entry in std::fs::read_dir(&frozen).map_err(|e| BuildError::io(&frozen, e))? {
            let file = entry
                .map_err(|e| BuildError::io(&frozen, e))?
                .file_name()
                .to_string_lossy()
                .into_owned();
            if let Some(suffix) = file
                .strip_prefix("deploy")
                .or_else(|| file.strip_prefix("revert"))
                .filter(|s| s.ends_with(".sql"))
            {
                suffixes.insert(suffix.to_string());
            }
        }
        for suffix in suffixes {
            let source = [format!("deploy{suffix}"), "deploy.sql".to_string()]
                .into_iter()
                .map(|f| frozen.join(f))
                .find(|p| p.is_file());
            let Some(source) = source else { continue };
            let deploy =
                std::fs::read_to_string(&source).map_err(|e| BuildError::io(&source, e))?;
            let revert = dir.join(format!("revert{suffix}"));
            let text = format!(
                "-- Revert {name} to revision {revision}: its deploy script, which redefines\n\
                 -- everything this revision changed. Edit if that's not the right revert.\n{deploy}"
            );
            std::fs::write(&revert, text).map_err(|e| BuildError::io(&revert, e))?;
        }

        *self = Self::load(&self.root)?;
        Ok(revision + 1)
    }

    /// Lock a plan for every engine, writing `plan.lock`.
    ///
    /// Locking an already-locked plan only adds engines missing from its lock,
    /// and fails if the plan no longer matches its lock.
    pub fn lock_plan(&mut self, name: &str) -> Result<PlanLock, BuildError> {
        let plan = self
            .plans
            .get(name)
            .ok_or_else(|| BuildError::plan(name, "doesn't exist"))?;
        if let Some(parent) = plan.parent()
            && !self.plans.get(parent).is_some_and(Plan::is_locked)
        {
            return Err(BuildError::plan(
                name,
                format!("its parent `{parent}` must be locked first"),
            ));
        }
        let existing = plan.lock().cloned();

        // Build without this plan's lock, then compare against it.
        let mut unlocked = self.clone();
        unlocked
            .plans
            .get_mut(name)
            .expect("plan exists")
            .set_lock(None);

        let mut lock = PlanLock {
            format: LOCK_FORMAT,
            name: name.to_string(),
            parent: plan.parent().map(str::to_string),
            engines: BTreeMap::new(),
        };
        for engine in self.engines() {
            let build = unlocked.build(engine)?;
            let entries = build.plans[name].entries.clone();
            if let Some(existing) = &existing
                && existing.engines.contains_key(engine)
            {
                check_lock(name, engine, existing, &entries)?;
            }
            lock.engines.insert(engine.clone(), entries);
        }
        if let Some(existing) = existing {
            // Keep engines locked earlier that the project no longer lists.
            for (engine, entries) in existing.engines {
                lock.engines.entry(engine).or_insert(entries);
            }
        }

        let plan = self.plans.get_mut(name).expect("plan exists");
        lock.write(&plan.lock_path())?;
        plan.set_lock(Some(lock.clone()));
        Ok(lock)
    }

    /// Check requirements on dependency packages against the dependencies
    /// that have a `path`, and produce `package.json`'s `dependencies`.
    pub(crate) fn resolve_dependencies(
        &self,
        builds: &[EngineBuild],
        release: bool,
    ) -> Result<Vec<format::Dependency>, BuildError> {
        let mut required: BTreeMap<String, BTreeSet<format::Requirement>> = self
            .config
            .dependencies
            .keys()
            .map(|name| (name.clone(), BTreeSet::new()))
            .collect();
        for build in builds {
            for (requirement, from) in &build.external {
                let package = requirement.package().expect("external requirement");
                let Some(set) = required.get_mut(package) else {
                    return Err(BuildError::UndeclaredDependency {
                        from: from.clone(),
                        requirement: requirement.to_string(),
                        package: package.to_string(),
                    });
                };
                set.insert(match requirement {
                    Requirement::ExternalChange { name, .. } => {
                        format::Requirement::Change { name: name.clone() }
                    }
                    Requirement::ExternalPlan { name, .. } => {
                        format::Requirement::Plan { name: name.clone() }
                    }
                    _ => unreachable!(),
                });
            }
        }

        for (package, config) in &self.config.dependencies {
            let Some(path) = &config.path else {
                if release {
                    return Err(BuildError::NotReleasable(format!(
                        "dependency `{package}` has no `path`, so its requirements can't be checked"
                    )));
                }
                continue;
            };
            let dependency = Dependency::load(package, &self.root.join(path))?;
            if release && !dependency.is_release() {
                return Err(BuildError::NotReleasable(format!(
                    "dependency `{package}` is a development package"
                )));
            }
            for build in builds {
                for (requirement, from) in &build.external {
                    if requirement.package() != Some(package) {
                        continue;
                    }
                    dependency.check(package, &build.engine, requirement, from, release)?;
                }
            }
        }

        Ok(required
            .into_iter()
            .map(|(name, requires)| format::Dependency {
                name,
                requires: requires.into_iter().collect(),
            })
            .collect())
    }
}

/// A dependency, as found at its `path`.
enum Dependency {
    Project(Box<Project>),
    Package(Box<Package>),
}

impl Dependency {
    fn load(package: &str, path: &Path) -> Result<Self, BuildError> {
        let error = |message: String| BuildError::Dependency {
            package: package.to_string(),
            path: path.to_path_buf(),
            message,
        };
        let dependency = if path.join("runway.toml").is_file() {
            Self::Project(Box::new(
                Project::load(path).map_err(|e| error(e.to_string()))?,
            ))
        } else if path.exists() {
            Self::Package(Box::new(
                Package::load(path).map_err(|e| error(e.to_string()))?,
            ))
        } else {
            return Err(error("doesn't exist".to_string()));
        };
        let name = match &dependency {
            Self::Project(p) => p.name(),
            Self::Package(p) => p.name(),
        };
        if name != package {
            return Err(error(format!("it's named `{name}`")));
        }
        Ok(dependency)
    }

    /// A built package marked as a release. Source projects count as
    /// release-ready; their requirements are checked individually.
    fn is_release(&self) -> bool {
        match self {
            Self::Project(_) => true,
            Self::Package(p) => p.manifest().release,
        }
    }

    fn check(
        &self,
        package: &str,
        engine: &DatabaseEngine,
        requirement: &Requirement,
        from: &str,
        release: bool,
    ) -> Result<(), BuildError> {
        let (kind, name) = match requirement {
            Requirement::ExternalChange { name, .. } => ("change", name),
            Requirement::ExternalPlan { name, .. } => ("plan", name),
            _ => unreachable!(),
        };
        let (exists, released) = match self {
            Self::Project(p) => match kind {
                "change" => (
                    p.change(name).is_some_and(|c| c.enabled_for_engine(engine)),
                    p.plans().any(|plan| {
                        plan.lock()
                            .and_then(|l| l.engines.get(engine))
                            .is_some_and(|entries| entries.iter().any(|e| e.name == *name))
                    }),
                ),
                _ => (
                    p.plan(name).is_some(),
                    p.plan(name).is_some_and(Plan::is_locked),
                ),
            },
            Self::Package(p) => {
                let entry = p.engine(engine).and_then(|e| {
                    e.metadata
                        .sequence
                        .iter()
                        .find(|s| s.name() == name && s.is_plan() == (kind == "plan"))
                });
                (entry.is_some(), entry.is_some_and(|e| e.released()))
            }
        };
        if !exists {
            return Err(BuildError::DependencyRequirementMissing {
                package: package.to_string(),
                engine: engine.clone(),
                kind,
                name: name.clone(),
                from: from.to_string(),
            });
        }
        if release && !released {
            return Err(BuildError::NotReleasable(format!(
                "`{from}` requires `{requirement}`, which isn't released (in a locked plan) on {engine}"
            )));
        }
        Ok(())
    }
}

fn check_lock(
    plan: &str,
    engine: &DatabaseEngine,
    lock: &PlanLock,
    entries: &[LockEntry],
) -> Result<(), BuildError> {
    let mismatch = |message: String| {
        Err(BuildError::LockMismatch {
            plan: plan.to_string(),
            engine: engine.clone(),
            message,
        })
    };
    let Some(locked) = lock.engines.get(engine) else {
        return mismatch(format!(
            "it was never locked for {engine}; run `runway lock {plan}` to add it"
        ));
    };
    for (i, (want, got)) in locked.iter().zip(entries).enumerate() {
        if (&want.name, want.revision) != (&got.name, got.revision) {
            return mismatch(format!(
                "its changes or their order differ from the lock: position {} is `{}` but the \
                 lock has `{}`",
                i + 1,
                got.name,
                want.name
            ));
        }
        if want.hash != got.hash {
            return mismatch(format!(
                "change `{}` was modified after release (locked hash {}, now {}). Released \
                 changes are frozen: fix forward with a new change",
                got.name,
                &want.hash[..want.hash.len().min(12)],
                &got.hash[..12]
            ));
        }
    }
    if let Some(extra) = entries.get(locked.len()) {
        return mismatch(format!(
            "change `{}` now runs before it, which the lock doesn't have",
            extra.name
        ));
    }
    if let Some(missing) = locked.get(entries.len()) {
        return mismatch(format!(
            "change `{}` from the lock no longer runs before it",
            missing.name
        ));
    }
    Ok(())
}

fn plan_hash(name: &str, parent_hash: Option<&str>, entries: &[LockEntry]) -> String {
    let mut h = FieldHasher::new("runway-plan-v2");
    h.field(name.as_bytes());
    h.field(parent_hash.unwrap_or("").as_bytes());
    h.field(entries.len().to_string().as_bytes());
    for entry in entries {
        h.field(entry.name.as_bytes());
        h.field(entry.revision.to_string().as_bytes());
        h.field(entry.hash.as_bytes());
    }
    h.finish()
}

/// Unreleased changes nothing else depends on, plus the targets of the
/// latest locked plan: the changes worth re-verifying after a migration.
/// Only changes with a verify script are listed.
fn verify_after(
    sequence: &[Node],
    graph: &Graph,
    changes: &BTreeMap<String, CompiledChange>,
    plans: &BTreeMap<String, BuiltPlan>,
) -> Vec<String> {
    let mut selected = HashSet::new();
    for node in sequence {
        if let Node::Change(name) = node
            && !changes[name].released
            && !graph
                .descendants(node)
                .iter()
                .any(|d| matches!(d, Node::Change(_)))
        {
            selected.insert(name.clone());
        }
    }
    let latest_locked = sequence
        .iter()
        .rev()
        .find(|n| matches!(n, Node::Plan(p) if plans[p].locked));
    if let Some(plan) = latest_locked {
        for parent in graph.parents(plan) {
            if let Node::Change(name) = parent {
                selected.insert(name.clone());
            }
        }
    }
    // A frozen revision (keyed `name@N`) has been superseded by a later one,
    // which may change what it created on purpose: its verify no longer holds.
    sequence
        .iter()
        .filter_map(|n| match n {
            Node::Change(key)
                if selected.contains(key)
                    && changes[key].name == *key
                    && changes[key].verify.is_some() =>
            {
                Some(key.clone())
            }
            _ => None,
        })
        .collect()
}

/// The hash of a compiled revert script, as stored in `revert_hash`.
pub fn revert_hash(steps: &[Step]) -> String {
    let mut h = FieldHasher::new("runway-revert-v2");
    h.steps("revert", Some(steps));
    h.finish()
}

/// Hashes length-prefixed fields, so fields can't run together and collide.
struct FieldHasher(Sha256);

impl FieldHasher {
    fn new(domain: &str) -> Self {
        let mut h = Self(Sha256::new());
        h.field(domain.as_bytes());
        h
    }

    fn field(&mut self, bytes: &[u8]) {
        self.0.update((bytes.len() as u64).to_be_bytes());
        self.0.update(bytes);
    }

    fn list(&mut self, items: &[String]) {
        self.field(items.len().to_string().as_bytes());
        for item in items {
            self.field(item.as_bytes());
        }
    }

    fn steps(&mut self, kind: &str, steps: Option<&[Step]>) {
        self.field(kind.as_bytes());
        let Some(steps) = steps else {
            self.field(b"none");
            return;
        };
        self.field(steps.len().to_string().as_bytes());
        for step in steps {
            match (&step.sql, &step.copy) {
                (Some(sql), _) => {
                    // Text, or parts naming variables (never their values).
                    self.field(b"sql");
                    self.field(&serde_json::to_vec(sql).expect("serializable"));
                }
                (None, Some(copy)) => {
                    self.field(b"copy");
                    self.field(&serde_json::to_vec(copy).expect("serializable"));
                }
                (None, None) => self.field(b"empty"),
            }
        }
    }

    fn finish(self) -> String {
        format!("{:x}", self.0.finalize())
    }
}

/// A small DAG with deterministic topological ordering.
#[derive(Default)]
struct Graph {
    nodes: Vec<Node>,
    index: BTreeMap<Node, usize>,
    parents: Vec<BTreeSet<usize>>,
    children: Vec<BTreeSet<usize>>,
}

impl Graph {
    fn add_node(&mut self, node: Node) {
        self.index.insert(node.clone(), self.nodes.len());
        self.nodes.push(node);
        self.parents.push(BTreeSet::new());
        self.children.push(BTreeSet::new());
    }

    fn add_edge(&mut self, parent: &Node, child: &Node) {
        let (p, c) = (self.index[parent], self.index[child]);
        self.parents[c].insert(p);
        self.children[p].insert(c);
    }

    fn has_children(&self, node: &Node) -> bool {
        !self.children[self.index[node]].is_empty()
    }

    fn parents(&self, node: &Node) -> Vec<&Node> {
        self.parents[self.index[node]]
            .iter()
            .map(|&i| &self.nodes[i])
            .collect()
    }

    /// Kahn's algorithm with a FIFO queue; ready nodes and each node's
    /// children are taken in name order. Adding a node never changes the
    /// relative order of nodes that aren't its descendants.
    fn order(&self) -> Result<Vec<Node>, BuildError> {
        let by_name =
            |a: &usize, b: &usize| self.nodes[*a].cmp_key().cmp(&self.nodes[*b].cmp_key());
        let mut in_degree: Vec<usize> = self.parents.iter().map(BTreeSet::len).collect();
        let mut roots: Vec<usize> = (0..self.nodes.len())
            .filter(|&i| in_degree[i] == 0)
            .collect();
        roots.sort_by(by_name);
        let mut queue: VecDeque<usize> = roots.into();
        let mut order = Vec::with_capacity(self.nodes.len());
        while let Some(i) = queue.pop_front() {
            order.push(self.nodes[i].clone());
            let mut children: Vec<usize> = self.children[i].iter().copied().collect();
            children.sort_by(by_name);
            for c in children {
                in_degree[c] -= 1;
                if in_degree[c] == 0 {
                    queue.push_back(c);
                }
            }
        }
        if order.len() < self.nodes.len() {
            let mut stuck: Vec<String> = (0..self.nodes.len())
                .filter(|&i| in_degree[i] > 0)
                .map(|i| format!("`{}`", self.nodes[i]))
                .collect();
            stuck.sort();
            return Err(BuildError::Cycle(stuck.join(", ")));
        }
        Ok(order)
    }

    fn walk(&self, node: &Node, edges: &[BTreeSet<usize>]) -> HashSet<Node> {
        let mut seen = HashSet::new();
        let mut stack: Vec<usize> = edges[self.index[node]].iter().copied().collect();
        while let Some(i) = stack.pop() {
            if seen.insert(self.nodes[i].clone()) {
                stack.extend(edges[i].iter().copied());
            }
        }
        seen
    }

    fn ancestors(&self, node: &Node) -> HashSet<Node> {
        self.walk(node, &self.parents)
    }

    fn descendants(&self, node: &Node) -> HashSet<Node> {
        self.walk(node, &self.children)
    }

    /// The nearest changes before `node`, looking through plans.
    fn required_changes(&self, node: &Node) -> Vec<String> {
        let mut found = BTreeSet::new();
        let mut seen = HashSet::new();
        let mut stack: Vec<&Node> = self.parents(node);
        while let Some(parent) = stack.pop() {
            if !seen.insert(parent) {
                continue;
            }
            match parent {
                Node::Change(key) => {
                    found.insert(key.clone());
                }
                Node::Plan(_) => stack.extend(self.parents(parent)),
            }
        }
        found.into_iter().collect()
    }
}

impl Node {
    /// Among nodes ready at the same time, plans go first (so a plan is
    /// recorded as soon as its targets are done), then by name.
    fn cmp_key(&self) -> (u8, &str) {
        match self {
            Node::Plan(n) => (0, n),
            Node::Change(n) => (1, n),
        }
    }
}
