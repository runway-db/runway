use crate::commands::ExecutableCommand;
use crate::utils::source::load_source;
use crate::utils::url::{resolve_engine, sqlite_path};
use clap::Parser;
use runway::{DatabaseEngine, Migrator, adapters};
use std::path::PathBuf;

/// Revert migrations from the database
#[derive(Parser)]
pub(crate) struct DownCommand {
    /// Path to the runway project or package (defaults to current directory)
    #[arg(short, long, default_value = ".")]
    path: PathBuf,

    /// Database engine (inferred from the URL scheme if omitted)
    #[arg(short, long)]
    engine: Option<DatabaseEngine>,

    /// Database connection URL, e.g. `postgres://user@host/db` or `sqlite://dev.db`
    #[arg(short, long, env = "DATABASE_URL")]
    url: String,

    /// Target migration to revert down to (exclusive, this migration remains applied)
    #[arg(short, long)]
    to: Option<String>,
}

impl ExecutableCommand for DownCommand {
    fn run(&self) -> u8 {
        let mut source = match load_source(&self.path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Error loading source: {}", e);
                return 1;
            }
        };

        let engine = match resolve_engine(self.engine.as_ref(), &self.url) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("Error: {}", e);
                return 1;
            }
        };

        match engine {
            #[cfg(feature = "rusqlite")]
            DatabaseEngine::Sqlite => {
                let conn = match rusqlite::Connection::open(sqlite_path(&self.url)) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("Error connecting to SQLite: {}", e);
                        return 1;
                    }
                };
                let adapter = adapters::Rusqlite::new(&conn);
                let mut migrator = Migrator::new(adapter, &mut source);
                if let Err(e) = migrator.revert(self.to.as_deref()) {
                    eprintln!("Error reverting migrations: {}", e);
                    return 1;
                }
            }
            #[cfg(feature = "postgres")]
            DatabaseEngine::Postgres => {
                let mut client = match postgres::Client::connect(&self.url, postgres::NoTls) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("Error connecting to Postgres: {}", e);
                        return 1;
                    }
                };
                let adapter = adapters::Postgres::new(&mut client);
                let mut migrator = Migrator::new(adapter, &mut source);
                if let Err(e) = migrator.revert(self.to.as_deref()) {
                    eprintln!("Error reverting migrations: {}", e);
                    return 1;
                }
            }
            _ => {
                eprintln!("Unsupported engine: {}", engine);
                return 1;
            }
        }

        println!("Migrations reverted successfully");
        0
    }
}
