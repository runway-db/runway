//! Changes: `changes/<name>/` with `change.toml` and SQL scripts.

use super::error::{BuildError, validate_name};
use crate::DatabaseEngine;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn yes() -> bool {
    true
}

fn one() -> u32 {
    1
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct EngineConfig {
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default)]
    requires: Vec<String>,
}

/// `change.toml`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChangeDescriptor {
    #[serde(default)]
    description: String,
    #[serde(default = "one")]
    revision: u32,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    engine: BTreeMap<DatabaseEngine, EngineConfig>,
}

/// What a `requires` entry points at.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Requirement {
    /// `name`: a change in this project.
    Change(String),
    /// `@name`: a plan in this project.
    Plan(String),
    /// `package:name`: a change in a dependency (any revision).
    ExternalChange { package: String, name: String },
    /// `@package:name`: a plan in a dependency.
    ExternalPlan { package: String, name: String },
}

impl Requirement {
    pub fn parse(text: &str) -> Result<Self, BuildError> {
        let (is_plan, rest) = match text.strip_prefix('@') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let requirement = match rest.split_once(':') {
            Some((package, name)) => {
                validate_name("package", package)?;
                validate_name(if is_plan { "plan" } else { "change" }, name)?;
                let (package, name) = (package.to_string(), name.to_string());
                if is_plan {
                    Self::ExternalPlan { package, name }
                } else {
                    Self::ExternalChange { package, name }
                }
            }
            None => {
                validate_name(if is_plan { "plan" } else { "change" }, rest)?;
                if is_plan {
                    Self::Plan(rest.to_string())
                } else {
                    Self::Change(rest.to_string())
                }
            }
        };
        Ok(requirement)
    }

    /// The dependency package this points into, if any.
    pub fn package(&self) -> Option<&str> {
        match self {
            Self::ExternalChange { package, .. } | Self::ExternalPlan { package, .. } => {
                Some(package)
            }
            _ => None,
        }
    }
}

impl std::fmt::Display for Requirement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Change(name) => write!(f, "{name}"),
            Self::Plan(name) => write!(f, "@{name}"),
            Self::ExternalChange { package, name } => write!(f, "{package}:{name}"),
            Self::ExternalPlan { package, name } => write!(f, "@{package}:{name}"),
        }
    }
}

/// A change as written in the project.
#[derive(Clone, Debug)]
pub struct Change {
    name: String,
    dir: PathBuf,
    descriptor: ChangeDescriptor,
}

impl Change {
    pub(crate) fn load(dir: &Path) -> Result<Self, BuildError> {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        validate_name("change", &name)?;
        let path = dir.join("change.toml");
        let text = std::fs::read_to_string(&path).map_err(|e| BuildError::io(&path, e))?;
        let descriptor: ChangeDescriptor =
            toml::from_str(&text).map_err(|e| BuildError::Config {
                path: path.clone(),
                message: e.message().to_string(),
            })?;
        if descriptor.revision == 0 {
            return Err(BuildError::Config {
                path,
                message: "revision starts at 1".to_string(),
            });
        }
        let change = Self {
            name,
            dir: dir.to_path_buf(),
            descriptor,
        };
        // Parse requirements now, so typos surface on load.
        for engine in [
            DatabaseEngine::Postgres,
            DatabaseEngine::Sqlite,
            DatabaseEngine::MySQL,
            DatabaseEngine::MSSQL,
        ] {
            change.requires_for_engine(&engine)?;
        }
        Ok(change)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn revision(&self) -> u32 {
        self.descriptor.revision
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn description(&self) -> &str {
        &self.descriptor.description
    }

    pub fn enabled_for_engine(&self, engine: &DatabaseEngine) -> bool {
        self.descriptor
            .engine
            .get(engine)
            .is_none_or(|config| config.enabled)
    }

    /// Shared and engine-specific requirements, sorted and de-duplicated.
    pub fn requires_for_engine(
        &self,
        engine: &DatabaseEngine,
    ) -> Result<Vec<Requirement>, BuildError> {
        let engine_specific = self
            .descriptor
            .engine
            .get(engine)
            .map(|c| c.requires.as_slice())
            .unwrap_or_default();
        let parsed = self
            .descriptor
            .requires
            .iter()
            .chain(engine_specific)
            .map(|r| Requirement::parse(r.trim()))
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(|e| BuildError::Config {
                path: self.dir.join("change.toml"),
                message: e.to_string(),
            })?;
        Ok(parsed.into_iter().collect())
    }

    /// The script file for an engine: `<kind>.<engine>.sql`, else `<kind>.sql`.
    pub fn script_path(&self, kind: &str, engine: &DatabaseEngine) -> Option<PathBuf> {
        [
            format!("{kind}.{}.sql", engine.as_str()),
            format!("{kind}.sql"),
        ]
        .into_iter()
        .map(|file| self.dir.join(file))
        .find(|path| path.is_file())
    }
}
