//! Database adapters for the migrator.

#[cfg(any(feature = "postgres", feature = "tokio-postgres"))]
mod postgres;
#[cfg(feature = "rusqlite")]
mod sqlite;

#[cfg(feature = "postgres")]
pub use postgres::PostgresAdapter;
#[cfg(feature = "tokio-postgres")]
pub use postgres::TokioPostgresAdapter;
#[cfg(feature = "rusqlite")]
pub use sqlite::SqliteAdapter;
