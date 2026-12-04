// Used again by `up` and `down` once the format 2 migrator lands (M4).
#![allow(dead_code)]

//! Database URLs given to `up` and `down`.

use runway::DatabaseEngine;

/// The engine a URL's scheme names, if it names one.
pub fn engine_from_url(url: &str) -> Option<DatabaseEngine> {
    let scheme = url.split_once(':')?.0.to_ascii_lowercase();
    match scheme.as_str() {
        "postgres" | "postgresql" => Some(DatabaseEngine::Postgres),
        "sqlite" | "sqlite3" => Some(DatabaseEngine::Sqlite),
        "mysql" | "mariadb" => Some(DatabaseEngine::MySQL),
        "mssql" | "sqlserver" => Some(DatabaseEngine::MSSQL),
        _ => None,
    }
}

/// Pick the engine from `--engine`, or else from the URL scheme.
pub fn resolve_engine(
    explicit: Option<&DatabaseEngine>,
    url: &str,
) -> Result<DatabaseEngine, String> {
    match (explicit, engine_from_url(url)) {
        (Some(e), Some(from_url)) if *e != from_url => Err(format!(
            "--engine {e} doesn't match the URL, which is for {from_url}"
        )),
        (Some(e), _) => Ok(e.clone()),
        (None, Some(from_url)) => Ok(from_url),
        (None, None) => {
            Err("can't tell the database engine from the URL; pass --engine".to_string())
        }
    }
}

/// The path (or SQLite URI) to open for a SQLite URL.
///
/// - `sqlite://dev.db` and `sqlite:dev.db` → `dev.db` (relative)
/// - `sqlite:///var/db/dev.db` → `/var/db/dev.db`
/// - `sqlite::memory:` and `sqlite://:memory:` → `:memory:`
/// - anything else (a plain path, or a `file:` URI) is used as-is
pub fn sqlite_path(url: &str) -> &str {
    let rest = ["sqlite3:", "sqlite:"].iter().find_map(|scheme| {
        url.get(..scheme.len())
            .filter(|s| s.eq_ignore_ascii_case(scheme))
            .map(|_| &url[scheme.len()..])
    });
    match rest {
        Some(rest) => rest.strip_prefix("//").unwrap_or(rest),
        None => url,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_urls() {
        assert_eq!(sqlite_path("sqlite://dev.db"), "dev.db");
        assert_eq!(sqlite_path("sqlite:dev.db"), "dev.db");
        assert_eq!(sqlite_path("sqlite:///var/db/dev.db"), "/var/db/dev.db");
        assert_eq!(sqlite_path("SQLITE://dev.db"), "dev.db");
        assert_eq!(sqlite_path("sqlite3://dev.db"), "dev.db");
        assert_eq!(sqlite_path("sqlite::memory:"), ":memory:");
        assert_eq!(sqlite_path("sqlite://:memory:"), ":memory:");
        assert_eq!(sqlite_path("dev.db"), "dev.db");
        assert_eq!(sqlite_path("file:dev.db?mode=ro"), "file:dev.db?mode=ro");
    }

    #[test]
    fn engines_from_urls() {
        assert_eq!(
            engine_from_url("postgres://u@h/db"),
            Some(DatabaseEngine::Postgres)
        );
        assert_eq!(
            engine_from_url("postgresql://u@h/db"),
            Some(DatabaseEngine::Postgres)
        );
        assert_eq!(
            engine_from_url("sqlite://dev.db"),
            Some(DatabaseEngine::Sqlite)
        );
        assert_eq!(engine_from_url("dev.db"), None);
        // A Windows path's drive letter isn't a scheme we know.
        assert_eq!(engine_from_url("C:\\dev.db"), None);
    }

    #[test]
    fn resolving_engines() {
        let pg = DatabaseEngine::Postgres;
        assert_eq!(resolve_engine(None, "postgres://h/db"), Ok(pg.clone()));
        assert_eq!(
            resolve_engine(Some(&DatabaseEngine::Sqlite), "dev.db"),
            Ok(DatabaseEngine::Sqlite)
        );
        assert!(resolve_engine(Some(&pg), "sqlite://dev.db").is_err());
        assert!(resolve_engine(None, "dev.db").is_err());
    }
}
