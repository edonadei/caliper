//! Saved run storage under a discovered results root (docs/adr/0021, docs/adr/0022).

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use caliper_core::{is_usable_spec_name, spec_name, RunResults};
use thiserror::Error;

use crate::fs_util::resolve_path;

/// Project-local Caliper state directory name.
pub const CALIPER_DIR: &str = ".caliper";

/// Subdirectory under `.caliper/` where saved run JSON files live.
pub const RESULTS_DIR: &str = "results";

/// Raised when a saved run file cannot be read, parsed, or validated.
#[derive(Debug, Error)]
#[error("{}: {cause}", path.display())]
pub struct UnreadableRun {
    pub path: PathBuf,
    pub cause: String,
}

impl UnreadableRun {
    pub fn new(path: PathBuf, cause: impl Into<String>) -> Self {
        Self {
            path,
            cause: cause.into(),
        }
    }
}

/// Raised when `.caliper` or `.caliper/results` exists as a non-directory entry.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct UnusableResultsRoot(pub String);

/// Errors returned when saving runs into a [`RunStore`].
#[derive(Debug, Error)]
pub enum RunStoreError {
    #[error("{0}")]
    InvalidSpecName(String),
    #[error(transparent)]
    UnusableRoot(#[from] UnusableResultsRoot),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Persisted evaluation results store rooted at a project or working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStore {
    root: PathBuf,
}

impl Default for RunStore {
    fn default() -> Self {
        Self {
            root: PathBuf::new(),
        }
    }
}

impl RunStore {
    /// Construct a store rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Return the store's root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return `<root>/.caliper`.
    pub fn caliper_dir(&self) -> PathBuf {
        self.root.join(CALIPER_DIR)
    }

    /// Return `<root>/.caliper/results`.
    pub fn results_dir(&self) -> PathBuf {
        self.caliper_dir().join(RESULTS_DIR)
    }

    /// Walk upward from `start` (or CWD) looking for `.caliper/` or `.git`; falls back to `start`.
    pub fn discover(start: Option<&Path>) -> Self {
        let base = match start {
            Some(p) => p.to_path_buf(),
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        let resolved = resolve_path(&base);
        for directory in resolved.ancestors() {
            if directory.join(CALIPER_DIR).is_dir() || directory.join(".git").exists() {
                return Self::new(directory);
            }
        }
        Self::new(resolved)
    }

    /// Verify that neither `.caliper` nor `.caliper/results` is blocked by a non-directory file.
    pub fn check(&self) -> Result<(), UnusableResultsRoot> {
        for path in [self.caliper_dir(), self.results_dir()] {
            if path.exists() && !path.is_dir() {
                return Err(UnusableResultsRoot(format!(
                    "{} is not a directory.",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    /// Return `<root>/.caliper/results/<spec>`.
    pub fn spec_dir(&self, spec: &str) -> PathBuf {
        self.results_dir().join(spec)
    }

    /// Produce a human-readable diagnostic when `reference` resolves to no results file.
    pub fn no_results(&self, reference: &str) -> String {
        let path = Path::new(reference);
        let is_json = path.extension().and_then(|s| s.to_str()) == Some("json");
        if path.is_file() && !is_json && !reference.ends_with(".eval.yaml") {
            return format!("{reference} is not a results file.");
        }
        if !self.results_dir().is_dir() {
            return format!("No evaluation results under {}.", self.root.display());
        }
        format!(
            "No results found for '{}' under {}",
            reference,
            self.root.display()
        )
    }

    /// Return `true` if the results directory for `spec` exists.
    pub fn has_spec(&self, spec: &str) -> bool {
        self.spec_dir(spec).is_dir()
    }

    /// Atomically save `results` under `<root>/.caliper/results/<spec>/<timestamp>[-N].json`.
    pub fn save(&self, results: &RunResults) -> Result<PathBuf, RunStoreError> {
        if !is_usable_spec_name(&results.run.spec) {
            return Err(RunStoreError::InvalidSpecName(format!(
                "invalid spec name '{}'",
                results.run.spec
            )));
        }
        self.check()?;
        let out_dir = self.spec_dir(&results.run.spec);
        fs::create_dir_all(&out_dir)?;
        let payload = serde_json::to_string_pretty(results)?;
        let stamp = results.run.timestamp.format("%Y-%m-%dT%H-%M-%SZ");
        let mut n: u64 = 1;
        loop {
            let file_name = if n == 1 {
                format!("{stamp}.json")
            } else {
                format!("{stamp}-{n}.json")
            };
            let out_file = out_dir.join(file_name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&out_file)
            {
                Ok(mut fh) => {
                    fh.write_all(payload.as_bytes())?;
                    fh.flush()?;
                    return Ok(out_file);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    n += 1;
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Read, parse, and validate a saved run JSON file.
    pub fn load(path: &Path) -> Result<RunResults, UnreadableRun> {
        let raw = fs::read_to_string(path)
            .map_err(|err| UnreadableRun::new(path.to_path_buf(), err.to_string()))?;
        let results: RunResults = serde_json::from_str(&raw)
            .map_err(|err| UnreadableRun::new(path.to_path_buf(), err.to_string()))?;
        results
            .validate()
            .map_err(|err| UnreadableRun::new(path.to_path_buf(), err.to_string()))?;
        Ok(results)
    }

    /// Convert a `.eval.yaml` path reference into its logical spec name; pass bare names through.
    pub fn spec_ref(reference: &str) -> String {
        if reference.ends_with(".eval.yaml") {
            spec_name(Path::new(reference))
        } else {
            reference.to_string()
        }
    }

    /// Resolve a JSON path, spec path, or bare spec name (plus optional run stem) to an existing file.
    pub fn resolve(&self, spec_or_file: &str, run: Option<&str>) -> Option<PathBuf> {
        let mut path = PathBuf::from(spec_or_file);
        let is_json = path.extension().and_then(|s| s.to_str()) == Some("json");
        if !is_json {
            let spec = Self::spec_ref(spec_or_file);
            match run {
                None | Some("") => return self.runs(&spec).into_iter().last(),
                Some(run_id) => {
                    path = self.spec_dir(&spec).join(format!("{run_id}.json"));
                }
            }
        }
        path.exists().then_some(path)
    }

    /// List all saved `.json` run files for `spec`, sorted chronologically including `-2`, `-3`, ...
    pub fn runs(&self, spec: &str) -> Vec<PathBuf> {
        let dir = self.spec_dir(spec);
        let Ok(entries) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|name| name.ends_with(".json"))
            })
            .collect();
        files.sort_by(|a, b| {
            run_order_key(a)
                .cmp(&run_order_key(b))
                .then_with(|| a.cmp(b))
        });
        files
    }

    /// Return sorted spec names that hold at least one saved `.json` run file.
    pub fn specs(&self) -> Result<Vec<String>, UnusableResultsRoot> {
        self.check()?;
        let results_dir = self.results_dir();
        if !results_dir.exists() {
            return Ok(Vec::new());
        }
        let Ok(entries) = fs::read_dir(&results_dir) else {
            return Ok(Vec::new());
        };
        let mut names = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && dir_has_json(&path) {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    names.push(name.to_string());
                }
            }
        }
        names.sort();
        Ok(names)
    }
}

fn run_order_key(path: &Path) -> (String, u64) {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if let Some((prefix, num_str)) = stem.rsplit_once('-') {
        if prefix.ends_with('Z')
            && !num_str.is_empty()
            && num_str.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(num) = num_str.parse::<u64>() {
                return (prefix.to_string(), num);
            }
        }
    }
    (stem.to_string(), 1)
}

fn dir_has_json(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".json"))
    })
}
