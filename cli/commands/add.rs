mod change;
mod plan;

pub(crate) use change::AddChangeCommand;
pub(crate) use plan::AddPlanCommand;

use crate::commands::ExecutableCommand;
use clap::{Args, Subcommand};
use runway::build::Project;
use std::path::PathBuf;

/// Add a new change or plan to the project.
#[derive(Args)]
pub(crate) struct AddCommand {
    #[command(subcommand)]
    command: AddSubcommand,

    /// Path to the runway project.
    #[arg(short, long, global = true)]
    path: Option<PathBuf>,
}

#[derive(Subcommand)]
pub(crate) enum AddSubcommand {
    /// Add a new change to the project.
    Change(AddChangeCommand),
    /// Add a new plan to the project.
    Plan(AddPlanCommand),
}

impl ExecutableCommand for AddCommand {
    fn run(&self) -> u8 {
        let target_path = self.path.clone().unwrap_or_else(|| PathBuf::from("."));
        let project = match Project::load(&target_path) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("Error loading project at {:?}: {e}", target_path);
                return 1;
            }
        };

        match &self.command {
            AddSubcommand::Change(cmd) => cmd.run(&project),
            AddSubcommand::Plan(cmd) => cmd.run(&project),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn setup_test_project() -> TempDir {
        let tmp_dir = tempfile::Builder::new()
            .prefix("runway_add_test")
            .tempdir()
            .unwrap();
        let fixture_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("empty");

        fn copy_dir_all(
            src: impl AsRef<std::path::Path>,
            dst: impl AsRef<std::path::Path>,
        ) -> std::io::Result<()> {
            fs::create_dir_all(&dst)?;
            for entry in fs::read_dir(src)? {
                let entry = entry?;
                let ty = entry.file_type()?;
                if ty.is_dir() {
                    copy_dir_all(entry.path(), dst.as_ref().join(entry.file_name()))?;
                } else {
                    fs::copy(entry.path(), dst.as_ref().join(entry.file_name()))?;
                }
            }
            Ok(())
        }

        copy_dir_all(fixture_path, tmp_dir.path()).unwrap();
        tmp_dir
    }

    #[test]
    fn test_add_change() {
        let tmp_dir = setup_test_project();
        let cmd = AddCommand {
            command: AddSubcommand::Change(AddChangeCommand {
                name: "new_change".to_string(),
                requires: None,
                no_requires: false,
                description: None,
            }),
            path: Some(tmp_dir.path().to_path_buf()),
        };

        assert_eq!(cmd.run(), 0);
        assert!(tmp_dir.path().join("changes/new_change").is_dir());
        assert!(
            tmp_dir
                .path()
                .join("changes/new_change/change.toml")
                .exists()
        );
        assert!(
            tmp_dir
                .path()
                .join("changes/new_change/deploy.sql")
                .exists()
        );
    }

    #[test]
    fn test_add_plan() {
        let tmp_dir = setup_test_project();
        let cmd = AddCommand {
            command: AddSubcommand::Plan(AddPlanCommand {
                name: "new_plan".to_string(),
                targets: None,
                parent: None,
                no_parent: false,
            }),
            path: Some(tmp_dir.path().to_path_buf()),
        };

        assert_eq!(cmd.run(), 0);
        assert!(tmp_dir.path().join("plans/new_plan").is_dir());
        assert!(tmp_dir.path().join("plans/new_plan/plan.toml").exists());
    }

    fn add_change(dir: &std::path::Path, name: &str) {
        let cmd = AddCommand {
            command: AddSubcommand::Change(AddChangeCommand {
                name: name.to_string(),
                requires: None,
                no_requires: false,
                description: None,
            }),
            path: Some(dir.to_path_buf()),
        };
        assert_eq!(cmd.run(), 0);
    }

    fn add_plan(dir: &std::path::Path, name: &str) {
        let cmd = AddCommand {
            command: AddSubcommand::Plan(AddPlanCommand {
                name: name.to_string(),
                targets: None,
                parent: None,
                no_parent: false,
            }),
            path: Some(dir.to_path_buf()),
        };
        assert_eq!(cmd.run(), 0);
    }

    fn read(dir: &std::path::Path, path: &str) -> String {
        fs::read_to_string(dir.join(path)).unwrap()
    }

    #[test]
    fn new_changes_and_plans_follow_the_end_points() {
        let tmp_dir = setup_test_project();
        let dir = tmp_dir.path();
        add_change(dir, "a");
        assert_eq!(read(dir, "changes/a/change.toml"), "requires = []\n");
        add_change(dir, "b");
        assert_eq!(read(dir, "changes/b/change.toml"), "requires = [\"a\"]\n");
        // Two end points after a branch.
        fs::write(dir.join("changes/c/change.toml"), "").ok();
        let cmd = AddCommand {
            command: AddSubcommand::Change(AddChangeCommand {
                name: "c".to_string(),
                requires: Some(vec!["a".to_string()]),
                no_requires: false,
                description: None,
            }),
            path: Some(dir.to_path_buf()),
        };
        assert_eq!(cmd.run(), 0);
        add_plan(dir, "v1");
        assert_eq!(
            read(dir, "plans/v1/plan.toml"),
            "targets = [\"b\", \"c\"]\n"
        );

        // After a plan, it's the only end point.
        add_change(dir, "d");
        assert_eq!(read(dir, "changes/d/change.toml"), "requires = [\"@v1\"]\n");
        add_plan(dir, "v2");
        assert_eq!(
            read(dir, "plans/v2/plan.toml"),
            "parent = \"v1\"\ntargets = [\"d\"]\n"
        );
    }

    #[test]
    fn test_add_change_already_exists() {
        let tmp_dir = setup_test_project();
        fs::create_dir_all(tmp_dir.path().join("changes/existing")).unwrap();

        let cmd = AddCommand {
            command: AddSubcommand::Change(AddChangeCommand {
                name: "existing".to_string(),
                requires: None,
                no_requires: false,
                description: None,
            }),
            path: Some(tmp_dir.path().to_path_buf()),
        };

        assert_eq!(cmd.run(), 1);
    }

    #[test]
    fn test_add_plan_already_exists() {
        let tmp_dir = setup_test_project();
        fs::create_dir_all(tmp_dir.path().join("plans/existing")).unwrap();

        let cmd = AddCommand {
            command: AddSubcommand::Plan(AddPlanCommand {
                name: "existing".to_string(),
                targets: None,
                parent: None,
                no_parent: false,
            }),
            path: Some(tmp_dir.path().to_path_buf()),
        };

        assert_eq!(cmd.run(), 1);
    }
}
