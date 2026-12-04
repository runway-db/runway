//! Planning `runway rebase`: which applied rows to revert, and with which
//! revert scripts.
//!
//! The history never stores SQL. Each applied change stores the hash of its
//! revert script, and the script is found by content: the current one if it
//! still matches, else a version from the git history of the change's
//! directory.

use super::compile::Compiler;
use super::project::{Project, revert_hash};
use crate::DatabaseEngine;
use crate::migrate::RebaseRevert;
use crate::migrate::adapter::HistoryRow;
use crate::package::Package;
use crate::package::format::Step;
use std::path::Path;
use std::process::Command;

/// What a rebase will do.
#[derive(Debug, Default)]
pub struct RebasePlan {
    /// Applied changes that were edited or removed since.
    pub modified: Vec<String>,
    /// Rows to revert, newest first.
    pub reverts: Vec<PlannedRevert>,
}

#[derive(Debug)]
pub struct PlannedRevert {
    pub row: HistoryRow,
    pub steps: Option<Vec<Step>>,
    /// Where the revert script came from: "current" or a git commit.
    pub source: Option<String>,
}

impl RebasePlan {
    pub fn is_empty(&self) -> bool {
        self.reverts.is_empty()
    }

    pub fn rows(&self) -> Vec<RebaseRevert> {
        self.reverts
            .iter()
            .map(|r| RebaseRevert {
                id: r.row.id,
                package: r.row.package.clone(),
                steps: r.steps.clone(),
            })
            .collect()
    }
}

fn label(row: &HistoryRow) -> String {
    if row.is_plan {
        format!("@{}", row.name)
    } else if row.revision > 1 {
        format!("{}@{}", row.name, row.revision)
    } else {
        row.name.clone()
    }
}

/// Plan a rebase of `project`'s package (`package`, built from it) against
/// `history`. Only the project's own rows are considered: dependencies
/// never depend on it.
pub fn plan_rebase(
    project: &Project,
    package: &Package,
    engine: &DatabaseEngine,
    history: &[HistoryRow],
) -> Result<RebasePlan, String> {
    let name = package.name();
    let built = package
        .engine(engine)
        .ok_or_else(|| format!("`{name}` has no {engine} migrations"))?;
    let released = |row: &HistoryRow| {
        built.metadata.sequence.iter().any(|e| {
            e.released()
                && e.is_plan() == row.is_plan
                && e.name() == row.name
                && e.revision() == row.revision
        })
    };
    let applied: Vec<&HistoryRow> = history
        .iter()
        .filter(|r| r.applied() && r.package == name)
        .collect();

    let mut plan = RebasePlan::default();
    let mut first = None;
    for row in applied.iter().filter(|r| !r.is_plan) {
        let current = built.change(&row.name, row.revision);
        if current.is_some_and(|c| c.manifest.hash == row.hash) {
            continue;
        }
        if current.is_some() && released(row) {
            return Err(format!(
                "`{}` is released and was modified; released changes are frozen, so restore it \
                 and fix forward, or use `runway rework`",
                label(row)
            ));
        }
        plan.modified.push(label(row));
        first = first.or(Some(row.id));
    }
    let Some(first) = first else {
        return Ok(plan);
    };

    for row in applied.iter().rev().filter(|r| r.id >= first) {
        if released(row) {
            return Err(format!(
                "a rebase would revert `{}`, which is released; rebase never touches released \
                 changes",
                label(row)
            ));
        }
        if row.is_plan {
            plan.reverts.push(PlannedRevert {
                row: (*row).clone(),
                steps: None,
                source: None,
            });
            continue;
        }
        let Some(wanted) = &row.revert_hash else {
            return Err(format!(
                "`{}` had no revert script when it was applied, so it can't be reverted; \
                 recreate this (development) database instead",
                label(row)
            ));
        };
        let (steps, source) = find_revert(project, package, engine, row, wanted)?;
        plan.reverts.push(PlannedRevert {
            row: (*row).clone(),
            steps: Some(steps),
            source: Some(source),
        });
    }
    Ok(plan)
}

fn find_revert(
    project: &Project,
    package: &Package,
    engine: &DatabaseEngine,
    row: &HistoryRow,
    wanted: &str,
) -> Result<(Vec<Step>, String), String> {
    if let Some(change) = package
        .engine(engine)
        .and_then(|e| e.change(&row.name, row.revision))
        && change.manifest.revert_hash.as_deref() == Some(wanted)
        && let Some(revert) = &change.revert
    {
        return Ok((revert.steps.clone(), "current".to_string()));
    }

    let is_current = project
        .change(&row.name)
        .is_some_and(|c| c.revision() == row.revision);
    let dir = if is_current {
        format!("changes/{}", row.name)
    } else {
        format!("changes/{}@{}", row.name, row.revision)
    };
    for commit in git_log(project.root(), &dir)? {
        let engine_file = format!("{dir}/revert.{}.sql", engine.as_str());
        let text = git_show(project.root(), &commit, &engine_file)
            .or_else(|| git_show(project.root(), &commit, &format!("{dir}/revert.sql")));
        let Some(text) = text else { continue };
        let text = text.replace("\r\n", "\n");
        let mut compiler = Compiler::new(
            engine.clone(),
            project.root(),
            project.config().vars.clone(),
        );
        let Ok(steps) = compiler.compile_text(
            &text,
            &format!("{dir}/revert.sql"),
            &project.root().join(&dir),
        ) else {
            continue;
        };
        if revert_hash(&steps) == wanted {
            return Ok((steps, commit[..12.min(commit.len())].to_string()));
        }
    }
    Err(format!(
        "can't find the revert script `{}` was applied with: it isn't the current one or in the \
         git history of {dir}/. Recreate this (development) database instead",
        label(row)
    ))
}

/// Commits touching `dir`, newest first. Empty outside a git repository.
fn git_log(root: &Path, dir: &str) -> Result<Vec<String>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "--format=%H", "--", dir])
        .output();
    match output {
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()),
        _ => Ok(Vec::new()),
    }
}

/// A file's text at a commit; the path is relative to `root`.
fn git_show(root: &Path, commit: &str, path: &str) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["show", &format!("{commit}:./{path}")])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}
