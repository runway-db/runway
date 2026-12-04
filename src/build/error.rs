use super::compile::CompileError;
use crate::DatabaseEngine;
use crate::errors::PackageError;
use std::path::PathBuf;
use wherror::Error;

/// Errors loading, checking or packaging a project.
#[derive(Debug, Error)]
pub enum BuildError {
    #[error("can't access {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{path:?}: {message}")]
    Config { path: PathBuf, message: String },

    #[error("invalid {what} name `{name}`: {reason}")]
    InvalidName {
        what: &'static str,
        name: String,
        reason: &'static str,
    },

    #[error("{engine}: {source}")]
    Compile {
        engine: DatabaseEngine,
        #[source]
        source: Box<CompileError>,
    },

    #[error(
        "change `{change}` has no deploy script for {engine} (deploy.sql or deploy.{engine}.sql)"
    )]
    MissingDeployScript {
        change: String,
        engine: DatabaseEngine,
    },

    #[error("`{from}` requires `{requirement}`, which doesn't exist")]
    MissingRequirement { from: String, requirement: String },

    #[error("`{from}` requires `{requirement}`, which is disabled for {engine}")]
    RequirementDisabled {
        from: String,
        requirement: String,
        engine: DatabaseEngine,
    },

    #[error(
        "`{from}` requires `{requirement}` from package `{package}`, which isn't listed under \
         [dependencies] in runway.toml"
    )]
    UndeclaredDependency {
        from: String,
        requirement: String,
        package: String,
    },

    #[error("dependency `{package}` ({engine}) has no {kind} `{name}`, which `{from}` requires")]
    DependencyRequirementMissing {
        package: String,
        engine: DatabaseEngine,
        kind: &'static str,
        name: String,
        from: String,
    },

    #[error("dependency `{package}` at {path:?}: {message}")]
    Dependency {
        package: String,
        path: PathBuf,
        message: String,
    },

    #[error("dependency cycle involving {0}")]
    Cycle(String),

    #[error("plan `{plan}`: {message}")]
    Plan { plan: String, message: String },

    #[error("plan `{plan}` is locked, but on {engine} {message}")]
    LockMismatch {
        plan: String,
        engine: DatabaseEngine,
        message: String,
    },

    #[error("can't build a release package: {0}")]
    NotReleasable(String),

    #[error("package {path:?} is out of date:\n{changes}")]
    OutOfDate { path: PathBuf, changes: String },

    #[error("writing package {path:?}: {message}")]
    Write { path: PathBuf, message: String },

    #[error(transparent)]
    Package(#[from] PackageError),
}

impl BuildError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    pub(crate) fn plan(plan: &str, message: impl Into<String>) -> Self {
        Self::Plan {
            plan: plan.to_string(),
            message: message.into(),
        }
    }
}

/// Check a change, plan or package name.
pub(crate) fn validate_name(what: &'static str, name: &str) -> Result<(), BuildError> {
    let invalid = |reason| {
        Err(BuildError::InvalidName {
            what,
            name: name.to_string(),
            reason,
        })
    };
    let Some(first) = name.chars().next() else {
        return invalid("it's empty");
    };
    if !(first.is_ascii_alphanumeric() || first == '_') {
        return invalid("it must start with a letter, digit or `_`");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return invalid("only letters, digits, `_`, `-` and `.` are allowed");
    }
    Ok(())
}
