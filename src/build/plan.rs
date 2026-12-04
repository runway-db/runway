//! Plans: `plans/<name>/plan.toml`, locked into `plan.lock`.

use super::error::{BuildError, validate_name};
use crate::DatabaseEngine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `plan.toml`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct PlanDescriptor {
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    targets: Vec<String>,
}

/// The `plan.lock` format version.
pub const LOCK_FORMAT: u32 = 2;

/// `plan.lock`: per engine, the changes between the parent plan and this
/// plan's targets, in the order they run.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PlanLock {
    pub format: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub engines: BTreeMap<DatabaseEngine, Vec<LockEntry>>,
}

/// One locked change.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LockEntry {
    pub name: String,
    pub revision: u32,
    pub hash: String,
}

impl PlanLock {
    fn load(path: &Path) -> Result<Self, BuildError> {
        let text = std::fs::read_to_string(path).map_err(|e| BuildError::io(path, e))?;
        let config_error = |message: String| BuildError::Config {
            path: path.to_path_buf(),
            message,
        };
        let lock: Self = toml::from_str(&text).map_err(|e| {
            let hint = if text.contains("format") {
                ""
            } else {
                " (this looks like a lock from Runway 0.1; delete it and run `runway lock` again)"
            };
            config_error(format!("{}{hint}", e.message()))
        })?;
        if lock.format != LOCK_FORMAT {
            return Err(config_error(format!(
                "unsupported lock format {}; this version of Runway writes format {LOCK_FORMAT}",
                lock.format
            )));
        }
        Ok(lock)
    }

    pub(crate) fn write(&self, path: &Path) -> Result<(), BuildError> {
        let text = toml::to_string_pretty(self).map_err(|e| BuildError::Config {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        std::fs::write(path, text).map_err(|e| BuildError::io(path, e))
    }
}

/// A plan as written in the project.
#[derive(Clone, Debug)]
pub struct Plan {
    name: String,
    dir: PathBuf,
    descriptor: PlanDescriptor,
    lock: Option<PlanLock>,
}

impl Plan {
    pub(crate) fn load(dir: &Path) -> Result<Self, BuildError> {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        validate_name("plan", &name)?;
        let path = dir.join("plan.toml");
        let text = std::fs::read_to_string(&path).map_err(|e| BuildError::io(&path, e))?;
        let descriptor: PlanDescriptor = toml::from_str(&text).map_err(|e| BuildError::Config {
            path,
            message: e.message().to_string(),
        })?;
        let lock_path = dir.join("plan.lock");
        let lock = if lock_path.is_file() {
            Some(PlanLock::load(&lock_path)?)
        } else {
            None
        };
        if let Some(lock) = &lock {
            if lock.name != name {
                return Err(BuildError::plan(
                    &name,
                    format!("plan.lock is for plan `{}`", lock.name),
                ));
            }
            if lock.parent != descriptor.parent {
                return Err(BuildError::plan(
                    &name,
                    "the parent in plan.toml differs from the locked parent; locked plans are frozen",
                ));
            }
        }
        Ok(Self {
            name,
            dir: dir.to_path_buf(),
            descriptor,
            lock,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn parent(&self) -> Option<&str> {
        self.descriptor.parent.as_deref()
    }

    pub fn targets(&self) -> &[String] {
        &self.descriptor.targets
    }

    pub fn lock(&self) -> Option<&PlanLock> {
        self.lock.as_ref()
    }

    pub fn is_locked(&self) -> bool {
        self.lock.is_some()
    }

    pub(crate) fn lock_path(&self) -> PathBuf {
        self.dir.join("plan.lock")
    }

    pub(crate) fn set_lock(&mut self, lock: Option<PlanLock>) {
        self.lock = lock;
    }
}
