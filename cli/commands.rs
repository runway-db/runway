mod add;
mod check;
mod init;
mod list;
mod lock;
mod migrate;
mod package;
mod rework;

use crate::commands::add::AddCommand;
use crate::commands::check::{CheckCommand, TestCommand};
use crate::commands::init::InitCommand;
use crate::commands::list::ListCommand;
use crate::commands::lock::LockCommand;
use crate::commands::migrate::{
    BaselineCommand, DownCommand, RebaseCommand, ResolveCommand, StatusCommand, UnlockCommand,
    UpCommand,
};
use crate::commands::package::PackageCommand;
use crate::commands::rework::ReworkCommand;
use clap::{Parser, Subcommand, ValueEnum};
use std::process::ExitCode;

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub(crate) enum OutputFormat {
    /// Output as a table
    Table,
    /// Output as JSON
    Json,
    /// Output as a simple list
    List,
}

trait ExecutableCommand {
    fn run(&self) -> u8;
}

/// A database migration tool for the rest of us.
#[derive(Parser)]
#[command(author, version, about, long_about = None)]
pub(crate) struct Cli {
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    pub(crate) fn run() -> ExitCode {
        let instance = Self::parse();
        ExitCode::from(instance.command.run())
    }
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Initialize a new runway project
    Init(InitCommand),
    /// Lock a plan to prevent further changes
    Lock(LockCommand),
    /// Start a new revision of a released change
    Rework(ReworkCommand),
    /// Add a new change or plan
    Add(AddCommand),
    /// List changes or plans
    List(ListCommand),
    /// Package migrations into a distributable archive
    Package(PackageCommand),
    /// Apply pending migrations
    Up(UpCommand),
    /// Revert applied migrations, newest first
    Down(DownCommand),
    /// Record migrations as applied without running them
    Baseline(BaselineCommand),
    /// Show the migration history
    Status(StatusCommand),
    /// Settle a migration left running by an interrupted run
    Resolve(ResolveCommand),
    /// Remove the migration lock
    Unlock(UnlockCommand),
    /// Revert and re-apply edited unreleased changes (development databases)
    Rebase(RebaseCommand),
    /// Run the database tests in tests/ against a database
    Test(TestCommand),
    /// Check that the schema doesn't depend on the order changes ran in (CI)
    Check(CheckCommand),
}

impl ExecutableCommand for Command {
    fn run(&self) -> u8 {
        match self {
            Command::Add(command) => command.run(),
            Command::Init(command) => command.run(),
            Command::Lock(command) => command.run(),
            Command::Rework(command) => command.run(),
            Command::List(command) => command.run(),
            Command::Package(command) => command.run(),
            Command::Up(command) => command.run(),
            Command::Down(command) => command.run(),
            Command::Baseline(command) => command.run(),
            Command::Status(command) => command.run(),
            Command::Resolve(command) => command.run(),
            Command::Unlock(command) => command.run(),
            Command::Rebase(command) => command.run(),
            Command::Test(command) => command.run(),
            Command::Check(command) => command.run(),
        }
    }
}
