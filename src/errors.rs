use std::path::PathBuf;
use wherror::Error;

/// Errors reading a package.
#[derive(Debug, Error)]
pub enum PackageError {
    #[error("I/O error at {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid JSON in {path}: {source}")]
    Json {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("missing file in package: {0}")]
    MissingFile(String),
    #[error("unsupported package format {0}; this version of Runway reads format 2")]
    UnsupportedFormat(u32),
    #[error("{path}: step {index} must have exactly one of `sql` or `copy`")]
    InvalidStep { path: String, index: usize },
    #[error("{path} names {name}@{revision}, which isn't in the sequence")]
    UnknownChange {
        path: String,
        name: String,
        revision: u32,
    },
}
