mod commands;
mod utils;

use commands::Cli;
use std::process::ExitCode;

fn main() -> ExitCode {
    env_logger::init();
    Cli::run()
}
