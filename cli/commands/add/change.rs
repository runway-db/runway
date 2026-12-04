use clap::Args;
use runway::DatabaseEngine;
use runway::build::{Node, Project, RequiresDefault, validate_name};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

#[derive(Args)]
pub(crate) struct AddChangeCommand {
    /// Name of the change.
    pub name: String,

    /// What it requires, instead of the graph's current end points
    /// (comma-separated; `change`, `@plan`, `package:change`)
    #[arg(short, long, value_delimiter = ',', conflicts_with = "no_requires")]
    pub requires: Option<Vec<String>>,

    /// Require nothing: a new root of the graph
    #[arg(long, alias = "root")]
    pub no_requires: bool,

    /// A one-line description for change.toml
    #[arg(short = 'm', long)]
    pub description: Option<String>,
}

/// `RUNWAY_DEFAULT_REQUIRES=tips|none` overrides `[defaults] requires`.
fn default_requires(project: &Project) -> Result<RequiresDefault, String> {
    let var = std::env::var("RUNWAY_DEFAULT_REQUIRES")
        .or_else(|_| std::env::var("RUNWAY_TRUST_ME_I_AM_NOT_AN_IDIOT"));
    match var.as_deref() {
        Ok("tips") => Ok(RequiresDefault::Tips),
        Ok("none") => Ok(RequiresDefault::None),
        Ok(other) => Err(format!(
            "RUNWAY_DEFAULT_REQUIRES must be `tips` or `none`, not `{other}`"
        )),
        Err(_) => Ok(project.config().defaults.requires),
    }
}

fn entry_name(node: &Node) -> String {
    match node {
        Node::Change(name) => name.clone(),
        Node::Plan(name) => format!("@{name}"),
    }
}

/// Requirements shared by all engines, and the extra ones per engine.
type Requires = (Vec<String>, BTreeMap<DatabaseEngine, Vec<String>>);

/// The end points of every engine's graph: shared ones at the top level,
/// the rest under `[engine.X]`. Each list is in execution order.
fn end_points(project: &Project) -> Result<Requires, String> {
    let mut per_engine = BTreeMap::new();
    for engine in project.engines() {
        let points: Vec<String> = project
            .end_points(engine)
            .map_err(|e| e.to_string())?
            .iter()
            .map(entry_name)
            .collect();
        per_engine.insert(engine.clone(), points);
    }
    let mut lists = per_engine.values();
    let first = lists.next().cloned().unwrap_or_default();
    let others: Vec<BTreeSet<&String>> = lists.map(|l| l.iter().collect()).collect();
    let shared: Vec<String> = first
        .into_iter()
        .filter(|p| others.iter().all(|o| o.contains(p)))
        .collect();
    let extra = per_engine
        .into_iter()
        .map(|(engine, points)| {
            let rest: Vec<String> = points.into_iter().filter(|p| !shared.contains(p)).collect();
            (engine, rest)
        })
        .filter(|(_, rest)| !rest.is_empty())
        .collect();
    Ok((shared, extra))
}

fn toml_list(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|i| toml::Value::String(i.clone()).to_string())
        .collect();
    format!("[{}]", quoted.join(", "))
}

fn render_change(description: Option<&str>, requires: &Requires) -> String {
    let mut out = String::new();
    if let Some(description) = description {
        out += &format!(
            "description = {}\n",
            toml::Value::String(description.to_string())
        );
    }
    out += &format!("requires = {}\n", toml_list(&requires.0));
    for (engine, extra) in &requires.1 {
        out += &format!(
            "\n[engine.{}]\nrequires = {}\n",
            engine.as_str(),
            toml_list(extra)
        );
    }
    out
}

/// How an engine's scripts open and close a transaction.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Style {
    Begin,
    BeginTransaction,
    NoTransactionalDdl,
}

fn style(engine: &DatabaseEngine) -> Style {
    match engine {
        DatabaseEngine::Postgres | DatabaseEngine::Sqlite => Style::Begin,
        DatabaseEngine::MSSQL => Style::BeginTransaction,
        DatabaseEngine::MySQL => Style::NoTransactionalDdl,
        _ => Style::Begin,
    }
}

fn template(kind: &str, name: &str, style: Style) -> String {
    let (begin, commit) = match style {
        Style::Begin => ("BEGIN;", "COMMIT;"),
        Style::BeginTransaction => ("BEGIN TRANSACTION;", "COMMIT;"),
        Style::NoTransactionalDdl => ("", ""),
    };
    match kind {
        "verify" => {
            let begin = if style == Style::BeginTransaction {
                "BEGIN TRANSACTION;"
            } else {
                "BEGIN;"
            };
            format!(
                "-- Verify {name}: check that the schema is right, read-only. It runs after\n\
                 -- migrating (production too), so no DML, no function calls, no data checks.\n\
                 -- An error means it failed. The ROLLBACK makes sure nothing sticks.\n\
                 {begin}\n\
                 \n\
                 -- SELECT new_column FROM some_table WHERE 1 = 0;   -- a column exists\n\
                 \n\
                 ROLLBACK;\n"
            )
        }
        _ if style == Style::NoTransactionalDdl => format!(
            "-- {} {name}\n\
             -- MySQL commits implicitly around DDL, so there's no transaction to wrap\n\
             -- this in. Keep each change small: a failure part-way leaves it half done.\n\
             \n",
            if kind == "deploy" { "Deploy" } else { "Revert" }
        ),
        _ => format!(
            "-- {} {name}\n{begin}\n\n\n\n{commit}\n",
            if kind == "deploy" { "Deploy" } else { "Revert" }
        ),
    }
}

/// Script files to write: the most common style gets `<kind>.sql`, other
/// engines `<kind>.<engine>.sql`.
fn scripts(name: &str, engines: &[DatabaseEngine]) -> Vec<(String, String)> {
    let mut counts: BTreeMap<Style, usize> = BTreeMap::new();
    for engine in engines {
        *counts.entry(style(engine)).or_default() += 1;
    }
    let main = engines
        .iter()
        .map(style)
        .max_by_key(|s| (counts[s], std::cmp::Reverse(*s)))
        .unwrap_or(Style::Begin);
    let mut files = Vec::new();
    for kind in ["deploy", "revert", "verify"] {
        files.push((format!("{kind}.sql"), template(kind, name, main)));
        for engine in engines.iter().filter(|e| style(e) != main) {
            files.push((
                format!("{kind}.{}.sql", engine.as_str()),
                template(kind, name, style(engine)),
            ));
        }
    }
    files
}

impl AddChangeCommand {
    pub fn run(&self, project: &Project) -> u8 {
        match self.add(project) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("Error: {e}");
                1
            }
        }
    }

    fn add(&self, project: &Project) -> Result<(), String> {
        let name = &self.name;
        validate_name("change", name).map_err(|e| e.to_string())?;
        let change_dir = project.root().join("changes").join(name);
        if change_dir.exists() {
            return Err(format!("change `{name}` already exists at {change_dir:?}"));
        }

        let requires: Requires = if self.no_requires {
            Default::default()
        } else if let Some(requires) = &self.requires {
            (requires.clone(), BTreeMap::new())
        } else {
            match default_requires(project)? {
                RequiresDefault::None => Default::default(),
                RequiresDefault::Tips => end_points(project)?,
            }
        };

        fs::create_dir_all(&change_dir).map_err(|e| format!("{change_dir:?}: {e}"))?;
        let mut files = vec![(
            "change.toml".to_string(),
            render_change(self.description.as_deref(), &requires),
        )];
        files.extend(scripts(name, project.engines()));
        for (file, text) in files {
            let path = change_dir.join(&file);
            fs::write(&path, text).map_err(|e| format!("{path:?}: {e}"))?;
        }

        println!("Added change `{name}` in {}", change_dir.display());
        for r in &requires.0 {
            println!("  requires {r}");
        }
        for (engine, extra) in &requires.1 {
            for r in extra {
                println!("  requires {r} (on {engine})");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_follow_the_engines() {
        let files = scripts("x", &[DatabaseEngine::Postgres, DatabaseEngine::Sqlite]);
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["deploy.sql", "revert.sql", "verify.sql"]);
        assert!(files[0].1.contains("BEGIN;") && files[0].1.contains("COMMIT;"));
        assert!(files[2].1.contains("ROLLBACK;"));

        let files = scripts("x", &[DatabaseEngine::Postgres, DatabaseEngine::MySQL]);
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "deploy.sql",
                "deploy.mysql.sql",
                "revert.sql",
                "revert.mysql.sql",
                "verify.sql",
                "verify.mysql.sql"
            ]
        );
        assert!(!files[1].1.contains("BEGIN"));
    }

    #[test]
    fn change_toml_splits_shared_and_engine_requires() {
        let requires = (
            vec!["@v1".to_string(), "a".to_string()],
            BTreeMap::from([(DatabaseEngine::Sqlite, vec!["b".to_string()])]),
        );
        assert_eq!(
            render_change(Some("Add \"x\""), &requires),
            "description = 'Add \"x\"'\nrequires = [\"@v1\", \"a\"]\n\n[engine.sqlite]\nrequires = [\"b\"]\n"
        );
        assert_eq!(render_change(None, &Default::default()), "requires = []\n");
    }
}
