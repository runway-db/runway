#![allow(dead_code)]

use std::fs;
use std::path::Path;
use tempfile::TempDir;

pub fn setup_fixture(fixture_name: &str) -> TempDir {
    let tmp_dir = tempfile::Builder::new()
        .prefix(&format!("runway_test_{}", fixture_name))
        .tempdir()
        .unwrap();
    let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(fixture_name);

    copy_dir_all(&fixture_path, tmp_dir.path()).expect("Failed to copy fixture");

    tmp_dir
}

fn copy_dir_all(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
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

/// The Postgres server for this test binary: `DATABASE_URL` if it's set, or
/// else, with the `integration-tests` feature, a container started on first
/// use and removed when the binary exits. `None` means skip.
pub fn postgres_url() -> Option<String> {
    if let Some(url) = std::env::var("DATABASE_URL")
        .ok()
        .filter(|u| u.starts_with("postgres"))
    {
        return Some(url);
    }
    container::url()
}

#[cfg(not(feature = "integration-tests"))]
mod container {
    pub fn url() -> Option<String> {
        None
    }
}

#[cfg(feature = "integration-tests")]
mod container {
    use std::sync::{Mutex, OnceLock};
    use testcontainers_modules::postgres::Postgres;
    use testcontainers_modules::testcontainers::runners::SyncRunner;
    use testcontainers_modules::testcontainers::{Container, ImageExt};

    static CONTAINER: Mutex<Option<Container<Postgres>>> = Mutex::new(None);
    static URL: OnceLock<String> = OnceLock::new();

    /// The test harness never drops statics, so remove the container at exit.
    extern "C" fn remove() {
        if let Ok(mut container) = CONTAINER.lock() {
            container.take();
        }
    }

    pub fn url() -> Option<String> {
        let url = URL.get_or_init(|| {
            let container = Postgres::default()
                .with_user("runway")
                .with_password("runway")
                .with_db_name("runway")
                .with_tag("18-alpine")
                .start()
                .expect("starting a Postgres container (is Docker or Podman running?)");
            let url = format!(
                "postgres://runway:runway@{}:{}/runway",
                container.get_host().unwrap(),
                container.get_host_port_ipv4(5432).unwrap()
            );
            *CONTAINER.lock().unwrap() = Some(container);
            unsafe { libc::atexit(remove) };
            url
        });
        Some(url.clone())
    }
}
