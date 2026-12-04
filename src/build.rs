//! Loading projects and building packages.

pub mod change;
pub mod compile;
pub(crate) mod error;
pub mod plan;
pub mod project;
pub mod rebase;

pub use change::{Change, Requirement};
pub use error::{BuildError, validate_name};
pub use plan::{LockEntry, Plan, PlanLock};
pub use project::{EngineBuild, Node, Project, RequiresDefault, revert_hash};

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
    // Directories and zips are compared by their contents.
    writer::check(&files, output.as_ref())
}

/// Build a project straight into a loaded [`Package`], without writing it.
pub fn build_in_memory(project: &Project, release: bool) -> Result<crate::Package, BuildError> {
    let files = writer::build_package(project, release)?;
    Ok(crate::Package::from_memory(files)?)
}

/// Load what a project needs to migrate: its own package, built in memory,
/// then each dependency with a `path` (built, if it's a project).
pub fn load_with_dependencies(project: &Project) -> Result<Vec<crate::Package>, BuildError> {
    let mut packages = vec![build_in_memory(project, false)?];
    let mut seen = std::collections::BTreeSet::from([project.name().to_string()]);
    let mut queue: Vec<(std::path::PathBuf, String)> = dependency_paths(project);
    while let Some((path, name)) = queue.pop() {
        if !seen.insert(name) {
            continue;
        }
        if path.join("runway.toml").is_file() {
            let dependency = Project::load(&path)?;
            queue.extend(dependency_paths(&dependency));
            packages.push(build_in_memory(&dependency, false)?);
        } else {
            packages.push(crate::Package::load(&path)?);
        }
    }
    Ok(packages)
}

fn dependency_paths(project: &Project) -> Vec<(std::path::PathBuf, String)> {
    project
        .config()
        .dependencies
        .iter()
        .filter_map(|(name, dep)| {
            dep.path
                .as_ref()
                .map(|p| (project.root().join(p), name.clone()))
        })
        .collect()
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
