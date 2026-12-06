use crate::commands::ExecutableCommand;
use clap::Args;
use runway::build::Project;
use std::path::PathBuf;

/// Start a new revision of a released change.
#[derive(Args)]
pub struct ReworkCommand {
    /// The change to rework (it must be in a locked plan).
    change: String,

    /// Path to the runway project.
    #[arg(short, long)]
    path: Option<PathBuf>,
}

impl ExecutableCommand for ReworkCommand {
    fn run(&self) -> u8 {
        let root = self.path.clone().unwrap_or_else(|| PathBuf::from("."));
        let result = Project::load(&root).and_then(|mut p| p.rework(&self.change));
        match result {
            Ok(revision) => {
                let name = &self.change;
                println!(
                    "Froze revision {} in changes/{name}@{}/; changes/{name}/ is now revision {revision}.",
                    revision - 1,
                    revision - 1
                );
                println!(
                    "Edit its deploy script. Its revert script now holds revision {}'s deploy script.",
                    revision - 1
                );
                0
            }
            Err(e) => {
                eprintln!("Error: {e}");
                1
            }
        }
    }
}
