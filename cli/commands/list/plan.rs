use crate::commands::OutputFormat;
use clap::Args;
use runway::build::Project;
use serde::Serialize;
use tabled::Tabled;

#[derive(Args)]
pub(crate) struct ListPlanCommand {}

#[derive(Tabled, Serialize)]
struct PlanRow {
    #[tabled(rename = "Name")]
    name: String,
    #[tabled(rename = "Parent")]
    parent: String,
}

impl ListPlanCommand {
    pub fn run(&self, project: &Project, format: &OutputFormat) -> u8 {
        let plans: Vec<_> = project.plans().collect();

        match format {
            OutputFormat::List => {
                for plan in plans {
                    println!("{}", plan.name());
                }
            }
            OutputFormat::Json => {
                let rows: Vec<_> = plans
                    .iter()
                    .map(|p| PlanRow {
                        name: p.name().to_string(),
                        parent: p.parent().unwrap_or_default().to_string(),
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows).unwrap());
            }
            OutputFormat::Table => {
                let rows: Vec<_> = plans
                    .iter()
                    .map(|p| PlanRow {
                        name: p.name().to_string(),
                        parent: p.parent().unwrap_or_default().to_string(),
                    })
                    .collect();
                println!("{}", tabled::Table::new(rows));
            }
        }
        0
    }
}
