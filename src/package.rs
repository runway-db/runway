//! Reading format 2 packages, exploded (a directory) or zipped.

pub mod format;

#[cfg(feature = "generation")]
pub(crate) mod writer;

use crate::DatabaseEngine;
use crate::errors::PackageError;
use format::{
    ChangeManifest, ChangeRef, EngineMetadata, FORMAT_VERSION, PackageManifest, PlanManifest,
    Script, SequenceEntry,
};
use std::collections::BTreeMap;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Raw file access inside a package.
trait Files: Send + Sync {
    /// The file's bytes, or `None` if it doesn't exist.
    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, PackageError>;
}

struct DirFiles {
    root: PathBuf,
}

impl Files for DirFiles {
    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, PackageError> {
        let full = self.root.join(path);
        match std::fs::read(&full) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(PackageError::Io { path: full, source }),
        }
    }
}

struct MemFiles(std::collections::BTreeMap<String, Vec<u8>>);

impl Files for MemFiles {
    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, PackageError> {
        Ok(self.0.get(path).cloned())
    }
}

trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

struct ZipFiles {
    archive: Mutex<zip::ZipArchive<Box<dyn ReadSeek>>>,
}

impl Files for ZipFiles {
    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, PackageError> {
        let mut archive = self.archive.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = match archive.by_name(path) {
            Ok(file) => file,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(e) => return Err(PackageError::Zip(e)),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|source| PackageError::Io {
                path: PathBuf::from(path),
                source,
            })?;
        Ok(Some(bytes))
    }
}

/// A change as packaged for one engine.
#[derive(Clone, Debug)]
pub struct PackagedChange {
    pub manifest: ChangeManifest,
    pub deploy: Script,
    pub revert: Option<Script>,
    pub verify: Option<Script>,
}

/// Everything a package contains for one engine.
#[derive(Clone, Debug, Default)]
pub struct EnginePackage {
    pub metadata: EngineMetadata,
    /// Keyed by `(name, revision)`.
    pub changes: BTreeMap<(String, u32), PackagedChange>,
    pub plans: BTreeMap<String, PlanManifest>,
}

impl EnginePackage {
    pub fn change(&self, name: &str, revision: u32) -> Option<&PackagedChange> {
        self.changes.get(&(name.to_string(), revision))
    }

    /// Whether the sequence contains a change with this name (any revision).
    pub fn has_change(&self, name: &str) -> bool {
        self.changes.keys().any(|(n, _)| n == name)
    }
}

/// A loaded package.
pub struct Package {
    manifest: PackageManifest,
    engines: BTreeMap<DatabaseEngine, EnginePackage>,
    files: Box<dyn Files>,
}

impl std::fmt::Debug for Package {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Package")
            .field("manifest", &self.manifest)
            .finish_non_exhaustive()
    }
}

impl Package {
    /// Load a package from a directory (exploded) or a zip file.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, PackageError> {
        let path = path.as_ref();
        if path.is_dir() {
            return Self::from_files(Box::new(DirFiles {
                root: path.to_path_buf(),
            }));
        }
        let file = std::fs::File::open(path).map_err(|source| PackageError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_reader(Box::new(std::io::BufReader::new(file)))
    }

    /// Load a zipped package from memory, e.g. from `include_bytes!`.
    pub fn from_bytes(bytes: impl AsRef<[u8]>) -> Result<Self, PackageError> {
        Self::from_reader(Box::new(std::io::Cursor::new(bytes.as_ref().to_vec())))
    }

    /// Load a package from files in memory (path inside the package → bytes).
    pub fn from_memory(files: BTreeMap<String, Vec<u8>>) -> Result<Self, PackageError> {
        Self::from_files(Box::new(MemFiles(files)))
    }

    fn from_reader(reader: Box<dyn ReadSeek>) -> Result<Self, PackageError> {
        let archive = zip::ZipArchive::new(reader)?;
        Self::from_files(Box::new(ZipFiles {
            archive: Mutex::new(archive),
        }))
    }

    fn from_files(files: Box<dyn Files>) -> Result<Self, PackageError> {
        let manifest: PackageManifest = read_json(&*files, "package.json")?;
        if manifest.format != FORMAT_VERSION {
            return Err(PackageError::UnsupportedFormat(manifest.format));
        }

        let mut engines = BTreeMap::new();
        for engine in &manifest.engines {
            let base = format!("engines/{}", engine.as_str());
            let metadata: EngineMetadata = read_json(&*files, &format!("{base}/metadata.json"))?;
            let mut package = EnginePackage::default();
            for entry in &metadata.sequence {
                let dir = format!("{base}/{}", entry.dir());
                match entry {
                    SequenceEntry::Change { name, revision, .. } => {
                        let manifest: ChangeManifest =
                            read_json(&*files, &format!("{dir}/change.json"))?;
                        let change = PackagedChange {
                            manifest,
                            deploy: read_script(&*files, &format!("{dir}/deploy.json"))?
                                .ok_or_else(|| {
                                    PackageError::MissingFile(format!("{dir}/deploy.json"))
                                })?,
                            revert: read_script(&*files, &format!("{dir}/revert.json"))?,
                            verify: read_script(&*files, &format!("{dir}/verify.json"))?,
                        };
                        package.changes.insert((name.clone(), *revision), change);
                    }
                    SequenceEntry::Plan { name, .. } => {
                        let plan: PlanManifest = read_json(&*files, &format!("{dir}/plan.json"))?;
                        package.plans.insert(name.clone(), plan);
                    }
                }
            }
            // References to other changes must name ones the package has.
            let unknown = |path: String, r: &ChangeRef| {
                (!package.changes.contains_key(&(r.name.clone(), r.revision))).then(|| {
                    PackageError::UnknownChange {
                        path,
                        name: r.name.clone(),
                        revision: r.revision,
                    }
                })
            };
            for r in &metadata.verify_after {
                if let Some(e) = unknown(format!("{base}/metadata.json verify_after"), r) {
                    return Err(e);
                }
            }
            for ((name, revision), change) in &package.changes {
                for r in change.manifest.requires.iter().flatten() {
                    let path = format!("{base}/changes/{name}@{revision}/change.json requires");
                    if let Some(e) = unknown(path, r) {
                        return Err(e);
                    }
                }
            }
            package.metadata = metadata;
            engines.insert(engine.clone(), package);
        }

        Ok(Self {
            manifest,
            engines,
            files,
        })
    }

    pub fn manifest(&self) -> &PackageManifest {
        &self.manifest
    }

    pub fn name(&self) -> &str {
        &self.manifest.name
    }

    pub fn engines(&self) -> &[DatabaseEngine] {
        &self.manifest.engines
    }

    /// This package's contents for one engine, if it was built for it.
    pub fn engine(&self, engine: &DatabaseEngine) -> Option<&EnginePackage> {
        self.engines.get(engine)
    }

    /// Read a data file of a change, e.g. a CSV referenced by a copy step.
    pub fn read_change_file(
        &self,
        engine: &DatabaseEngine,
        name: &str,
        revision: u32,
        file: &str,
    ) -> Result<Vec<u8>, PackageError> {
        let path = format!(
            "engines/{}/{}/{file}",
            engine.as_str(),
            format::change_dir(name, revision)
        );
        self.files
            .read(&path)?
            .ok_or(PackageError::MissingFile(path))
    }
}

fn read_json<T: serde::de::DeserializeOwned>(
    files: &dyn Files,
    path: &str,
) -> Result<T, PackageError> {
    let bytes = files
        .read(path)?
        .ok_or_else(|| PackageError::MissingFile(path.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|source| PackageError::Json {
        path: path.to_string(),
        source,
    })
}

fn read_script(files: &dyn Files, path: &str) -> Result<Option<Script>, PackageError> {
    let Some(bytes) = files.read(path)? else {
        return Ok(None);
    };
    let script: Script = serde_json::from_slice(&bytes).map_err(|source| PackageError::Json {
        path: path.to_string(),
        source,
    })?;
    if let Some(index) = script.steps.iter().position(|s| s.action().is_none()) {
        return Err(PackageError::InvalidStep {
            path: path.to_string(),
            index,
        });
    }
    Ok(Some(script))
}
