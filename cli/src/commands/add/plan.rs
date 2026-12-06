use clap::Args;
use runway::build::{Node, Project, validate_name};
use std::fs;

#[derive(Args)]
pub(crate) struct AddPlanCommand {
    /// Name of the plan.
    pub name: String,

    /// The changes it targets, instead of the graph's current end points
    /// (comma-separated)
    #[arg(short, long, value_delimiter = ',')]
    pub targets: Option<Vec<String>>,

    /// Its parent plan, instead of the latest one
    #[arg(long, conflicts_with = "no_parent")]
    pub parent: Option<String>,

    /// No parent plan
    #[arg(long)]
    pub no_parent: bool,
}

impl AddPlanCommand {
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
        validate_name("plan", name).map_err(|e| e.to_string())?;
        let plan_dir = project.root().join("plans").join(name);
        if plan_dir.exists() {
            return Err(format!("plan `{name}` already exists at {plan_dir:?}"));
        }

        let parent = if self.no_parent {
            None
        } else if let Some(parent) = &self.parent {
            if project.plan(parent).is_none() {
                return Err(format!("there's no plan `{parent}`"));
            }
            Some(parent.clone())
        } else {
            project
                .latest_plan()
                .map_err(|e| e.to_string())?
                .map(|p| p.name().to_string())
        };

        // The changes among every engine's end points, in order.
        let targets = match &self.targets {
            Some(targets) => targets.clone(),
            None => {
                let mut targets: Vec<String> = Vec::new();
                for engine in project.engines() {
                    for node in project.end_points(engine).map_err(|e| e.to_string())? {
                        if let Node::Change(change) = node
                            && !targets.contains(&change)
                        {
                            targets.push(change);
                        }
                    }
                }
                targets
            }
        };

        let mut text = String::new();
        if let Some(parent) = &parent {
            text += &format!("parent = {}\n", toml::Value::String(parent.clone()));
        }
        let quoted: Vec<String> = targets
            .iter()
            .map(|t| toml::Value::String(t.clone()).to_string())
            .collect();
        text += &format!("targets = [{}]\n", quoted.join(", "));

        fs::create_dir_all(&plan_dir).map_err(|e| format!("{plan_dir:?}: {e}"))?;
        let path = plan_dir.join("plan.toml");
        fs::write(&path, text).map_err(|e| format!("{path:?}: {e}"))?;

        println!("Added plan `@{name}` in {}", plan_dir.display());
        if let Some(parent) = &parent {
            println!("  parent @{parent}");
        }
        for target in &targets {
            println!("  targets {target}");
        }
        if targets.is_empty() {
            match &parent {
                Some(parent) => {
                    eprintln!("warning: nothing has been added since @{parent}; the plan is empty")
                }
                None => eprintln!("warning: there are no changes yet; the plan is empty"),
            }
        }
        Ok(())
    }
}
