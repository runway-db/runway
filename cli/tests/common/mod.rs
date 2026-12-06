#![allow(dead_code)]

use std::fs;
use std::path::Path;
use tempfile::TempDir;

/// Write a project from `(path, contents)` pairs into a fresh temp dir.
pub fn project(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::Builder::new()
        .prefix("runway_test")
        .tempdir()
        .unwrap();
    for (path, contents) in files {
        write(dir.path(), path, contents);
    }
    dir
}

/// Write one file under `root`, creating directories.
pub fn write(root: &Path, path: &str, contents: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}
