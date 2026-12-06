//! A database connection for the commands that inspect a database directly
//! (`test`, `check`), rather than only through the migrator.

use crate::utils::url::sqlite_path;
use runway::adapters::{PostgresAdapter, SqliteAdapter};
use runway::migrate::adapter::DbError;
use runway::migrate::{MigrateError, Migrator, Options, Report};
use runway::{DatabaseEngine, Package};

pub(crate) enum Db {
    Sqlite(rusqlite::Connection),
    Postgres(postgres::Client),
}

impl Db {
    pub fn connect(engine: &DatabaseEngine, url: &str) -> Result<Self, String> {
        match engine {
            DatabaseEngine::Sqlite => rusqlite::Connection::open(sqlite_path(url))
                .map(Db::Sqlite)
                .map_err(|e| format!("can't open SQLite database: {e}")),
            DatabaseEngine::Postgres => postgres::Client::connect(url, postgres::NoTls)
                .map(Db::Postgres)
                .map_err(|e| format!("can't connect to Postgres: {}", DbError::new(e))),
            other => Err(format!("{other} isn't supported yet")),
        }
    }

    pub fn engine(&self) -> DatabaseEngine {
        match self {
            Db::Sqlite(_) => DatabaseEngine::Sqlite,
            Db::Postgres(_) => DatabaseEngine::Postgres,
        }
    }

    pub fn batch(&mut self, sql: &str) -> Result<(), String> {
        match self {
            Db::Sqlite(c) => c.execute_batch(sql).map_err(|e| e.to_string()),
            Db::Postgres(c) => c
                .batch_execute(sql)
                .map_err(|e| DbError::new(e).to_string()),
        }
    }

    /// Run one statement, returning its rows as text (NULL as `NULL`).
    pub fn query(&mut self, sql: &str) -> Result<Vec<Vec<String>>, String> {
        match self {
            Db::Sqlite(c) => {
                let mut stmt = c.prepare(sql).map_err(|e| e.to_string())?;
                let columns = stmt.column_count();
                let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                    let mut values = Vec::with_capacity(columns);
                    for i in 0..columns {
                        use rusqlite::types::ValueRef;
                        let value = match row.get_ref(i).map_err(|e| e.to_string())? {
                            ValueRef::Null => "NULL".to_string(),
                            ValueRef::Integer(v) => v.to_string(),
                            ValueRef::Real(v) => v.to_string(),
                            ValueRef::Text(v) => String::from_utf8_lossy(v).into_owned(),
                            ValueRef::Blob(v) => format!("<{} bytes>", v.len()),
                        };
                        values.push(value);
                    }
                    out.push(values);
                }
                Ok(out)
            }
            Db::Postgres(c) => {
                let messages = c
                    .simple_query(sql)
                    .map_err(|e| DbError::new(e).to_string())?;
                Ok(messages
                    .iter()
                    .filter_map(|m| match m {
                        postgres::SimpleQueryMessage::Row(row) => Some(
                            (0..row.len())
                                .map(|i| row.get(i).unwrap_or("NULL").to_string())
                                .collect(),
                        ),
                        _ => None,
                    })
                    .collect())
            }
        }
    }

    /// Apply packages (the first is the main one) with the migrator.
    pub fn apply<'p>(
        &mut self,
        packages: impl IntoIterator<Item = &'p Package>,
        options: Options,
    ) -> Result<Report, MigrateError> {
        match self {
            Db::Sqlite(c) => Migrator::new(SqliteAdapter::new(c), packages)
                .with_options(options)
                .blocking()
                .apply(None),
            Db::Postgres(c) => Migrator::new(PostgresAdapter::new(c), packages)
                .with_options(options)
                .blocking()
                .apply(None),
        }
    }

    /// A description of the schema, one sorted line per object or property,
    /// for comparing two databases. Runway's own tables are left out.
    pub fn schema(&mut self) -> Result<Vec<String>, String> {
        let queries: &[&str] = match self {
            Db::Sqlite(_) => &[
                "SELECT type || ' ' || name || ': ' || COALESCE(sql, '') FROM sqlite_master
                 WHERE name NOT LIKE '\\_runway\\_%' ESCAPE '\\' AND name NOT LIKE 'sqlite_%'",
                "SELECT 'column ' || m.name || '.' || p.cid || ' ' || p.name || ' ' || p.type
                     || CASE WHEN p.\"notnull\" THEN ' not null' ELSE '' END
                     || COALESCE(' default ' || p.dflt_value, '')
                 FROM sqlite_master m, pragma_table_info(m.name) p
                 WHERE m.type = 'table' AND m.name NOT LIKE '\\_runway\\_%' ESCAPE '\\'",
            ],
            Db::Postgres(_) => POSTGRES_SCHEMA,
        };
        let mut lines = Vec::new();
        for query in queries {
            for row in self.query(query)? {
                lines.push(row.join(" "));
            }
        }
        // Statement text in sqlite_master keeps its original spacing.
        let lines: Vec<String> = lines
            .into_iter()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let mut lines = lines;
        lines.sort();
        Ok(lines)
    }
}

/// Catalog queries for user schemas: everything that order could affect,
/// including privileges and row-level security.
const POSTGRES_SCHEMA: &[&str] = &[
    "SELECT 'relation', n.nspname, c.relname, c.relkind::text, c.relrowsecurity::text,
            COALESCE(array_to_string(c.relacl, ','), '')
     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
     WHERE n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
       AND n.nspname NOT LIKE 'pg\\_temp%' AND n.nspname NOT LIKE 'pg\\_toast\\_temp%'
       AND c.relname NOT LIKE '\\_runway\\_%' AND c.relkind <> 'i'",
    "SELECT 'column', table_schema, table_name, ordinal_position::text, column_name, data_type, is_nullable,
            COALESCE(column_default, ''), COALESCE(collation_name, '')
     FROM information_schema.columns
     WHERE table_schema NOT IN ('pg_catalog', 'information_schema')
       AND table_name NOT LIKE '\\_runway\\_%'",
    "SELECT 'index', schemaname, tablename, indexdef FROM pg_indexes
     WHERE schemaname NOT IN ('pg_catalog', 'information_schema')
       AND tablename NOT LIKE '\\_runway\\_%'",
    "SELECT 'constraint', n.nspname, c.conrelid::regclass::text, c.conname,
            pg_get_constraintdef(c.oid)
     FROM pg_constraint c JOIN pg_namespace n ON n.oid = c.connamespace
     WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
       AND c.conrelid::regclass::text NOT LIKE '%\\_runway\\_%'",
    "SELECT 'view', schemaname, viewname, definition FROM pg_views
     WHERE schemaname NOT IN ('pg_catalog', 'information_schema')",
    "SELECT 'function', n.nspname, p.proname, pg_get_function_identity_arguments(p.oid),
            pg_get_functiondef(p.oid), COALESCE(array_to_string(p.proacl, ','), '')
     FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
     WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND p.prokind IN ('f', 'p')",
    "SELECT 'trigger', event_object_schema, event_object_table, trigger_name, action_timing,
            event_manipulation, action_statement
     FROM information_schema.triggers
     WHERE trigger_schema NOT IN ('pg_catalog', 'information_schema')",
    "SELECT 'enum', n.nspname, t.typname, e.enumsortorder::text, e.enumlabel
     FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid
     JOIN pg_namespace n ON n.oid = t.typnamespace",
    "SELECT 'policy', schemaname, tablename, policyname, permissive, array_to_string(roles, ','),
            cmd, COALESCE(qual, ''), COALESCE(with_check, '')
     FROM pg_policies",
    "SELECT 'schema', nspname, COALESCE(array_to_string(nspacl, ','), '') FROM pg_namespace
     WHERE nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
       AND nspname NOT LIKE 'pg\\_temp%' AND nspname NOT LIKE 'pg\\_toast\\_temp%'",
    "SELECT 'extension', extname, extversion FROM pg_extension",
];

/// Parses `--engine`, listing the engines in `--help`.
pub fn engine_parser() -> impl clap::builder::TypedValueParser<Value = runway::DatabaseEngine> {
    use clap::builder::{PossibleValue, PossibleValuesParser, TypedValueParser};
    PossibleValuesParser::new([
        PossibleValue::new("postgres").alias("postgresql"),
        PossibleValue::new("sqlite"),
        PossibleValue::new("mssql").alias("sqlserver"),
        PossibleValue::new("mysql").alias("mariadb"),
    ])
    .map(|s| s.parse().expect("a listed engine"))
}
