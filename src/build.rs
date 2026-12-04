//! Loading projects and building packages.

pub mod change;
pub mod compile;
pub(crate) mod error;
pub mod plan;
pub mod project;

pub use change::{Change, Requirement};
pub use error::BuildError;
pub use plan::{LockEntry, Plan, PlanLock};
pub use project::{EngineBuild, Node, Project};

use crate::package::writer;
use std::path::Path;

pub fn load_project(path: impl AsRef<Path>) -> Result<Project, BuildError> {
    Project::load(path)
}

/// How to build a package.
#[derive(Clone, Copy, Debug, Default)]
pub struct PackageOptions {
    /// Write a directory instead of a zip.
    pub exploded: bool,
    /// Require everything to be released, and mark the package as a release.
    pub release: bool,
}

/// Build the project at `path` into a package at `output`.
pub fn package(
    path: impl AsRef<Path>,
    output: impl AsRef<Path>,
    options: PackageOptions,
) -> Result<(), BuildError> {
    let project = Project::load(path)?;
    let files = writer::build_package(&project, options.release)?;
    if options.exploded {
        writer::write_dir(&files, output.as_ref())
    } else {
        writer::write_zip(&files, output.as_ref())
    }
}

/// Check that the package at `output` is what building the project at
/// `path` would produce, without writing anything.
pub fn check_package(
    path: impl AsRef<Path>,
    output: impl AsRef<Path>,
    options: PackageOptions,
) -> Result<(), BuildError> {
    let project = Project::load(path)?;
    let files = writer::build_package(&project, options.release)?;
    if options.exploded || output.as_ref().is_dir() {
        writer::check(&files, output.as_ref())
    } else {
        // Zips are compared by their contents, not their bytes.
        writer::check(&files, output.as_ref())
    }
}

/// Build a zipped development package (shorthand for [`package`]).
pub fn package_migrations(
    path: impl AsRef<Path>,
    output: impl AsRef<Path>,
    exploded: bool,
) -> Result<(), BuildError> {
    package(
        path,
        output,
        PackageOptions {
            exploded,
            release: false,
        },
    )
}

/// For `build.rs`: package `path` into `$OUT_DIR/migrations.runway`.
#[cfg(feature = "build")]
pub fn package_project(path: impl AsRef<Path>) -> Result<(), BuildError> {
    package_named_project(path, "migrations")
}

/// For `build.rs`: package `path` into `$OUT_DIR/<name>.runway`.
#[cfg(feature = "build")]
pub fn package_named_project(path: impl AsRef<Path>, name: &str) -> Result<(), BuildError> {
    let out_dir = std::env::var("OUT_DIR").map_err(|_| BuildError::Write {
        path: path.as_ref().to_path_buf(),
        message: "OUT_DIR isn't set; call this from build.rs".to_string(),
    })?;
    let output = Path::new(&out_dir).join(format!("{name}.runway"));
    package_migrations(path.as_ref(), &output, false)?;
    println!("cargo:rerun-if-changed={}", path.as_ref().display());
    Ok(())
}
