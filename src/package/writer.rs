//! Writing format 2 packages, reproducibly.
//!
//! A package is first built as an in-memory map of path → bytes, then
//! written as a directory or a zip. The same project always produces the
//! same bytes: maps are sorted, JSON field order is fixed, and zip entries
//! carry a fixed timestamp and permissions.

use crate::build::BuildError;
use crate::build::project::{EngineBuild, Node, Project};
use crate::package::format::{
    ChangeManifest, ChangeRef, EngineMetadata, FORMAT_VERSION, PackageManifest, PlanManifest,
    Script, SequenceEntry, Step, VarDecl,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Package contents: path inside the package → bytes.
pub type PackageFiles = BTreeMap<String, Vec<u8>>;

fn json<T: serde::Serialize>(value: &T) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(value).expect("serializable");
    bytes.push(b'\n');
    bytes
}

/// Build a project into package files.
pub fn build_package(project: &Project, release: bool) -> Result<PackageFiles, BuildError> {
    let builds = project.build_all()?;
    let dependencies = project.resolve_dependencies(&builds, release)?;

    if release {
        for build in &builds {
            if let Some(change) = build.changes.values().find(|c| !c.released) {
                return Err(BuildError::NotReleasable(format!(
                    "change `{}` isn't in a locked plan on {}",
                    change.name, build.engine
                )));
            }
            if let Some(plan) = build.plans.values().find(|p| !p.locked) {
                return Err(BuildError::NotReleasable(format!(
                    "plan `{}` isn't locked",
                    plan.name
                )));
            }
        }
    }

    let mut used_vars = BTreeSet::new();
    for build in &builds {
        for change in build.changes.values() {
            for steps in [
                Some(&change.deploy),
                change.revert.as_ref(),
                change.verify.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                for step in steps {
                    if let Some(sql) = &step.sql {
                        used_vars.extend(sql.vars().map(str::to_string));
                    }
                }
            }
        }
    }
    let vars = used_vars
        .into_iter()
        .map(|name| VarDecl {
            default: project.config().vars.get(&name).cloned(),
            name,
        })
        .collect();

    let mut files = PackageFiles::new();
    let manifest = PackageManifest {
        format: FORMAT_VERSION,
        name: project.name().to_string(),
        release,
        engines: project.engines().to_vec(),
        dependencies,
        vars,
        runway_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    files.insert("package.json".to_string(), json(&manifest));

    for build in &builds {
        write_engine(&mut files, build);
    }
    Ok(files)
}

fn write_engine(files: &mut PackageFiles, build: &EngineBuild) {
    let base = format!("engines/{}", build.engine.as_str());
    let mut sequence = Vec::with_capacity(build.sequence.len());

    for node in &build.sequence {
        let entry = match node {
            Node::Change(name) => {
                let change = &build.changes[name];
                SequenceEntry::Change {
                    name: change.name.clone(),
                    revision: change.revision,
                    released: change.released,
                }
            }
            Node::Plan(name) => SequenceEntry::Plan {
                name: name.clone(),
                released: build.plans[name].locked,
            },
        };
        let dir = format!("{base}/{}", entry.dir());
        match node {
            Node::Change(name) => {
                let change = &build.changes[name];
                let manifest = ChangeManifest {
                    name: change.name.clone(),
                    revision: change.revision,
                    hash: change.hash.clone(),
                    revert_hash: change.revert_hash.clone(),
                    requires: Some(
                        change
                            .requires
                            .iter()
                            .map(|key| ChangeRef {
                                name: build.changes[key].name.clone(),
                                revision: build.changes[key].revision,
                            })
                            .collect(),
                    ),
                };
                files.insert(format!("{dir}/change.json"), json(&manifest));
                let mut script = |kind: &str, steps: Option<&Vec<Step>>| {
                    if let Some(steps) = steps {
                        let script = Script {
                            steps: steps.clone(),
                        };
                        files.insert(format!("{dir}/{kind}.json"), json(&script));
                    }
                };
                script("deploy", Some(&change.deploy));
                script("revert", change.revert.as_ref());
                script("verify", change.verify.as_ref());
                for (path, bytes) in &change.data {
                    files.insert(format!("{dir}/{path}"), bytes.clone());
                }
            }
            Node::Plan(name) => {
                let plan = &build.plans[name];
                let manifest = PlanManifest {
                    name: plan.name.clone(),
                    parent: plan.parent.clone(),
                    hash: plan.hash.clone(),
                };
                files.insert(format!("{dir}/plan.json"), json(&manifest));
            }
        }
        sequence.push(entry);
    }

    let metadata = EngineMetadata {
        sequence,
        verify_after: build
            .verify_after
            .iter()
            .map(|key| ChangeRef {
                name: build.changes[key].name.clone(),
                revision: build.changes[key].revision,
            })
            .collect(),
    };
    files.insert(format!("{base}/metadata.json"), json(&metadata));
}

fn write_error(path: &Path, message: impl std::fmt::Display) -> BuildError {
    BuildError::Write {
        path: path.to_path_buf(),
        message: message.to_string(),
    }
}

/// Write package files as a zip.
pub fn write_zip(files: &PackageFiles, path: &Path) -> Result<(), BuildError> {
    use zip::write::SimpleFileOptions;
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default())
        .unix_permissions(0o644);
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buffer);
        for (name, bytes) in files {
            zip.start_file(name.as_str(), options)
                .map_err(|e| write_error(path, e))?;
            zip.write_all(bytes).map_err(|e| write_error(path, e))?;
        }
        zip.finish().map_err(|e| write_error(path, e))?;
    }
    std::fs::write(path, buffer.into_inner()).map_err(|e| BuildError::io(path, e))
}

/// Write package files as a directory. An existing directory is updated in
/// place (stale files removed), but only if it's empty or already holds a
/// package.
pub fn write_dir(files: &PackageFiles, root: &Path) -> Result<(), BuildError> {
    if root.exists() {
        let existing = read_dir_files(root)?;
        if !existing.is_empty() && !existing.contains_key("package.json") {
            return Err(write_error(
                root,
                "the directory isn't empty and doesn't hold a package; refusing to overwrite it",
            ));
        }
        for stale in existing.keys().filter(|p| !files.contains_key(*p)) {
            let path = root.join(stale);
            std::fs::remove_file(&path).map_err(|e| BuildError::io(&path, e))?;
        }
        remove_empty_dirs(root)?;
    }
    for (name, bytes) in files {
        let path = root.join(name);
        if std::fs::read(&path).is_ok_and(|current| current == *bytes) {
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| BuildError::io(parent, e))?;
        }
        std::fs::write(&path, bytes).map_err(|e| BuildError::io(&path, e))?;
    }
    Ok(())
}

fn remove_empty_dirs(dir: &Path) -> Result<bool, BuildError> {
    let mut empty = true;
    for entry in std::fs::read_dir(dir).map_err(|e| BuildError::io(dir, e))? {
        let path = entry.map_err(|e| BuildError::io(dir, e))?.path();
        if path.is_dir() && remove_empty_dirs(&path)? {
            std::fs::remove_dir(&path).map_err(|e| BuildError::io(&path, e))?;
        } else {
            empty = false;
        }
    }
    Ok(empty)
}

/// Every file under a directory, by `/`-separated relative path.
fn read_dir_files(root: &Path) -> Result<PackageFiles, BuildError> {
    let mut files = PackageFiles::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| BuildError::io(&dir, e))? {
            let path = entry.map_err(|e| BuildError::io(&dir, e))?.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .expect("under root")
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes = std::fs::read(&path).map_err(|e| BuildError::io(&path, e))?;
                files.insert(rel, bytes);
            }
        }
    }
    Ok(files)
}

fn read_zip_files(path: &Path) -> Result<PackageFiles, BuildError> {
    let file = std::fs::File::open(path).map_err(|e| BuildError::io(path, e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| write_error(path, e))?;
    let mut files = PackageFiles::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| write_error(path, e))?;
        if entry.is_dir() {
            continue;
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| BuildError::io(path, e))?;
        files.insert(entry.name().to_string(), bytes);
    }
    Ok(files)
}

/// Compare an existing package (directory or zip) with freshly built files.
pub fn check(files: &PackageFiles, path: &Path) -> Result<(), BuildError> {
    let existing = if path.is_dir() {
        read_dir_files(path)?
    } else if path.exists() {
        read_zip_files(path)?
    } else {
        PackageFiles::new()
    };
    let mut changes = Vec::new();
    for (name, bytes) in files {
        match existing.get(name) {
            None => changes.push(format!("  missing: {name}")),
            Some(current) if name == "package.json" => {
                if let Some(problem) = manifest_difference(current, bytes) {
                    changes.push(format!("  changed: {name}{problem}"));
                }
            }
            Some(current) if current != bytes => changes.push(format!("  changed: {name}")),
            Some(_) => {}
        }
    }
    for name in existing.keys().filter(|n| !files.contains_key(*n)) {
        changes.push(format!("  stale:   {name}"));
    }
    if changes.is_empty() {
        return Ok(());
    }
    changes.push("run `runway package` to update it".to_string());
    Err(BuildError::OutOfDate {
        path: PathBuf::from(path),
        changes: changes.join("\n"),
    })
}

/// Whether a committed `package.json` differs from a fresh one. The
/// `runway_version` that built it only counts when it isn't semver-compatible
/// with this one, so a patch release doesn't make every package stale.
fn manifest_difference(current: &[u8], fresh: &[u8]) -> Option<String> {
    if current == fresh {
        return None;
    }
    let parse = |bytes: &[u8]| serde_json::from_slice::<serde_json::Value>(bytes).ok();
    let (Some(mut current), Some(mut fresh)) = (parse(current), parse(fresh)) else {
        return Some(String::new());
    };
    let take = |v: &mut serde_json::Value| {
        v.as_object_mut()
            .and_then(|o| o.remove("runway_version"))
            .and_then(|v| v.as_str().map(str::to_string))
    };
    let (old, new) = (take(&mut current), take(&mut fresh));
    if current != fresh {
        return Some(String::new());
    }
    match (old, new) {
        (Some(old), Some(new)) if !compatible(&old, &new) => Some(format!(
            " (built by runway {old}, not compatible with {new})"
        )),
        (Some(_), Some(_)) => None,
        _ => Some(String::new()),
    }
}

/// Cargo's caret rule: the same major version, or for 0.x the same minor
/// version, or for 0.0.x the same patch version.
fn compatible(a: &str, b: &str) -> bool {
    fn parts(v: &str) -> Option<(u64, u64, u64)> {
        let core = v.split(['-', '+']).next()?;
        let mut it = core.split('.').map(|p| p.parse::<u64>().ok());
        Some((it.next()??, it.next()??, it.next()??))
    }
    match (parts(a), parts(b)) {
        (Some((0, 0, p1)), Some((0, 0, p2))) => p1 == p2,
        (Some((0, m1, _)), Some((0, m2, _))) => m1 == m2,
        (Some((x1, _, _)), Some((x2, _, _))) => x1 == x2,
        _ => a == b,
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn caret_compatibility() {
        assert!(compatible("0.1.0", "0.1.7"));
        assert!(!compatible("0.1.0", "0.2.0"));
        assert!(compatible("1.2.0", "1.9.3"));
        assert!(!compatible("1.9.0", "2.0.0"));
        assert!(!compatible("0.0.1", "0.0.2"));
        assert!(compatible("0.2.0-rc.1", "0.2.0"));
    }

    #[test]
    fn manifests_differing_only_by_a_compatible_version_match() {
        let m = |v: &str| format!(r#"{{"format":2,"name":"a","runway_version":"{v}"}}"#);
        assert_eq!(
            manifest_difference(m("0.1.0").as_bytes(), m("0.1.3").as_bytes()),
            None
        );
        assert!(
            manifest_difference(m("0.1.0").as_bytes(), m("0.2.0").as_bytes())
                .unwrap()
                .contains("not compatible")
        );
        let other = r#"{"format":2,"name":"b","runway_version":"0.1.3"}"#;
        assert_eq!(
            manifest_difference(m("0.1.0").as_bytes(), other.as_bytes()),
            Some(String::new())
        );
    }
}
