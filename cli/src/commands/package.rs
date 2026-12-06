use crate::commands::ExecutableCommand;
use clap::Parser;
use runway::build::{PackageOptions, check_package, package};
use std::path::PathBuf;

/// Package migrations into a distributable archive
#[derive(Parser)]
pub(crate) struct PackageCommand {
    /// Path to the runway project (defaults to current directory)
    #[arg(short, long, default_value = ".")]
    path: PathBuf,

    /// Output path for the generated package
    #[arg(short, long)]
    output: PathBuf,

    /// Create an exploded package (a directory instead of a ZIP file)
    #[arg(short, long)]
    exploded: bool,

    /// Build a release: every change must be in a locked plan, and
    /// dependencies must be released too
    #[arg(long)]
    release: bool,

    /// Don't write anything; fail if the package at --output is out of date
    #[arg(long)]
    check: bool,
}

impl ExecutableCommand for PackageCommand {
    fn run(&self) -> u8 {
        let options = PackageOptions {
            exploded: self.exploded,
            release: self.release,
        };
        let result = if self.check {
            check_package(&self.path, &self.output, options)
                .map(|_| format!("Package at {:?} is up to date", self.output))
        } else {
            package(&self.path, &self.output, options)
                .map(|_| format!("Package created at {:?}", self.output))
        };
        match result {
            Ok(message) => {
                println!("{message}");
                0
            }
            Err(e) => {
                eprintln!("Error: {e}");
                1
            }
        }
    }
}
