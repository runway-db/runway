//! Package format 2: the JSON documents inside a package.
//!
//! See `docs/package-format.md`. Field order here is the order written to
//! disk, which keeps packages byte-for-byte reproducible.

use crate::DatabaseEngine;
use serde::{Deserialize, Serialize};

/// The package format version this crate reads and writes.
pub const FORMAT_VERSION: u32 = 2;

/// `package.json`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PackageManifest {
    pub format: u32,
    pub name: String,
    pub release: bool,
    pub engines: Vec<DatabaseEngine>,
    #[serde(default)]
    pub dependencies: Vec<Dependency>,
    #[serde(default)]
    pub vars: Vec<VarDecl>,
    #[serde(default)]
    pub runway_version: String,
}

/// A run-time variable a package uses.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct VarDecl {
    pub name: String,
    pub default: Option<String>,
}

/// A package this one depends on, and what it needs from it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Dependency {
    pub name: String,
    #[serde(default)]
    pub requires: Vec<Requirement>,
}

/// Something a dependency package must contain.
///
/// A change requirement is met by any revision of the change.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Requirement {
    Change { name: String },
    Plan { name: String },
}

/// `engines/<engine>/metadata.json`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct EngineMetadata {
    pub sequence: Vec<SequenceEntry>,
    #[serde(default)]
    pub verify_after: Vec<ChangeRef>,
}

/// One entry of the execution order.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SequenceEntry {
    Change {
        name: String,
        revision: u32,
        released: bool,
    },
    Plan {
        name: String,
        released: bool,
    },
}

impl SequenceEntry {
    pub fn name(&self) -> &str {
        match self {
            Self::Change { name, .. } | Self::Plan { name, .. } => name,
        }
    }

    pub fn released(&self) -> bool {
        match self {
            Self::Change { released, .. } | Self::Plan { released, .. } => *released,
        }
    }

    /// The revision, or 0 for plans (as recorded in history).
    pub fn revision(&self) -> u32 {
        match self {
            Self::Change { revision, .. } => *revision,
            Self::Plan { .. } => 0,
        }
    }

    pub fn is_plan(&self) -> bool {
        matches!(self, Self::Plan { .. })
    }

    /// The directory of this entry inside `engines/<engine>/`.
    pub fn dir(&self) -> String {
        match self {
            Self::Change { name, revision, .. } => change_dir(name, *revision),
            Self::Plan { name, .. } => format!("plans/{name}"),
        }
    }
}

/// `changes/<name>@<revision>`.
pub fn change_dir(name: &str, revision: u32) -> String {
    format!("changes/{name}@{revision}")
}

/// A change identified by name and revision.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct ChangeRef {
    pub name: String,
    pub revision: u32,
}

/// `changes/<name>@<revision>/change.json`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ChangeManifest {
    pub name: String,
    pub revision: u32,
    pub hash: String,
    pub revert_hash: Option<String>,
    /// The changes in this package that come before this one: its
    /// requirements, with plans replaced by the changes they contain, and the
    /// revision it replaces. Absent in packages from runway 0.1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<Vec<ChangeRef>>,
}

/// `plans/<name>/plan.json`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PlanManifest {
    pub name: String,
    pub parent: Option<String>,
    pub hash: String,
}

/// `deploy.json`, `revert.json` or `verify.json`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Script {
    pub steps: Vec<Step>,
}

/// One step of a script: a SQL statement or a bulk copy.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Step {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<Sql>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<CopyStep>,
    pub source: Source,
}

impl Step {
    pub fn sql(sql: impl Into<Sql>, source: Source) -> Self {
        Self {
            sql: Some(sql.into()),
            copy: None,
            source,
        }
    }

    /// What the step does, for running it.
    pub fn action(&self) -> Option<StepAction<'_>> {
        match (&self.sql, &self.copy) {
            (Some(sql), None) => Some(StepAction::Sql(sql)),
            (None, Some(copy)) => Some(StepAction::Copy(copy)),
            _ => None,
        }
    }
}

/// A step's action, once validated.
#[derive(Clone, Copy, Debug)]
pub enum StepAction<'a> {
    Sql(&'a Sql),
    Copy(&'a CopyStep),
}

/// A statement: plain text, or parts with run-time variables.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Sql {
    Text(String),
    Parts(Vec<SqlPart>),
}

impl From<String> for Sql {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for Sql {
    fn from(text: &str) -> Self {
        Self::Text(text.to_string())
    }
}

impl Sql {
    /// Build from parts, collapsing to text when there are no variables.
    pub fn from_parts(parts: Vec<SqlPart>) -> Self {
        if parts.iter().all(|p| matches!(p, SqlPart::Text(_))) {
            Self::Text(
                parts
                    .into_iter()
                    .map(|p| match p {
                        SqlPart::Text(t) => t,
                        SqlPart::Var { .. } => unreachable!(),
                    })
                    .collect(),
            )
        } else {
            Self::Parts(parts)
        }
    }

    /// The variables referenced, in order.
    pub fn vars(&self) -> impl Iterator<Item = &str> {
        let parts = match self {
            Self::Text(_) => &[][..],
            Self::Parts(parts) => parts.as_slice(),
        };
        parts.iter().filter_map(|p| match p {
            SqlPart::Var { var, .. } => Some(var.as_str()),
            SqlPart::Text(_) => None,
        })
    }

    /// The statement with variables filled in. `value` returns a variable's
    /// value; quoting follows the engine.
    pub fn render<'v>(
        &self,
        engine: &DatabaseEngine,
        mut value: impl FnMut(&str) -> Option<&'v str>,
    ) -> Result<String, String> {
        match self {
            Self::Text(text) => Ok(text.clone()),
            Self::Parts(parts) => {
                let mut out = String::new();
                for part in parts {
                    match part {
                        SqlPart::Text(text) => out.push_str(text),
                        SqlPart::Var { var, quote } => {
                            let v = value(var).ok_or_else(|| var.clone())?;
                            out.push_str(&quote.apply(engine, v));
                        }
                    }
                }
                Ok(out)
            }
        }
    }
}

/// One part of a statement.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum SqlPart {
    Text(String),
    Var { var: String, quote: Quote },
}

/// How a variable's value is quoted.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Quote {
    Identifier,
    Literal,
}

impl Quote {
    pub fn apply(self, engine: &DatabaseEngine, value: &str) -> String {
        match (self, engine) {
            (Quote::Literal, DatabaseEngine::MySQL) => {
                format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
            }
            (Quote::Literal, _) => format!("'{}'", value.replace('\'', "''")),
            (Quote::Identifier, DatabaseEngine::MySQL) => format!("`{}`", value.replace('`', "``")),
            (Quote::Identifier, DatabaseEngine::MSSQL) => format!("[{}]", value.replace(']', "]]")),
            (Quote::Identifier, _) => format!("\"{}\"", value.replace('"', "\"\"")),
        }
    }
}

/// Bulk-load a CSV file into a table.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CopyStep {
    pub table: String,
    pub columns: Vec<String>,
    pub file: String,
    pub format: String,
    #[serde(default)]
    pub header: bool,
    #[serde(default = "comma")]
    pub delimiter: String,
    #[serde(default = "double_quote")]
    pub quote: String,
    #[serde(default)]
    pub null: String,
}

fn comma() -> String {
    ",".to_string()
}

fn double_quote() -> String {
    "\"".to_string()
}

/// Where a step came from in the project, for error messages.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Source {
    pub file: String,
    pub line: u32,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.file, self.line)
    }
}
