//! Forbidden-file rules for cheat detection and install filtering (docs/CONTEXT.md → Sandbox).

use std::path::{Component, Path, PathBuf};

use caliper_core::{ConversationTurn, EvalSpec};
use fancy_regex::Regex;
use serde_json::{Map, Value};

const CALIPER_DIR: &str = ".caliper";
const RESULTS_DIR: &str = "results";
const MAX_WALK_DEPTH: usize = 5;

const PATH_KEYS: [&str; 7] = [
    "path",
    "paths",
    "file",
    "file_path",
    "filename",
    "command",
    "cmd",
];

/// Interface for checking a transcript against forbidden-file rules.
pub trait Sandbox {
    fn violations(&self, transcript: &[ConversationTurn]) -> Vec<String>;
}

/// Resolve a path like Python's `Path.resolve(strict=False)`, canonicalizing the deepest
/// existing prefix and appending any non-existent suffix components lexically.
fn resolve_non_strict(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    let mut clean = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other.as_os_str()),
        }
    }

    let mut existing = clean.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }

    let mut base = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for part in tail.into_iter().rev() {
        base.push(part);
    }
    base
}

fn saved_results_pattern() -> Regex {
    // Matches any saved results dir across discovered roots (docs/adr/0022).
    let c_dir = fancy_regex::escape(CALIPER_DIR);
    let r_dir = fancy_regex::escape(RESULTS_DIR);
    let raw = format!(r"(?<![\w.-]){c_dir}[/\\]{r_dir}[/\\]");
    Regex::new(&raw).expect("saved results regex must compile")
}

/// Forbidden-file sandbox built from spec `sandbox.forbidden_files` and auto-forbidden paths.
#[derive(Debug, Clone)]
pub struct SpecSandbox {
    declared: Vec<String>,
    auto: Vec<String>,
    declared_pats: Vec<Regex>,
    compiled_pats: Vec<Regex>,
}

impl SpecSandbox {
    /// Construct a sandbox from declared regex patterns and literal auto-forbidden paths.
    ///
    /// # Panics
    /// Panics if any pattern in `declared` is not a valid regex. Use [`SpecSandbox::try_new`]
    /// to handle invalid patterns fallibly.
    pub fn new<D, A>(declared: D, auto: A) -> Self
    where
        D: IntoIterator,
        D::Item: Into<String>,
        A: IntoIterator,
        A::Item: Into<String>,
    {
        Self::try_new(declared, auto).expect("declared forbidden_files regex must compile")
    }

    /// Fallible constructor compiling all declared patterns with `fancy_regex`.
    pub fn try_new<D, A>(declared: D, auto: A) -> Result<Self, Box<fancy_regex::Error>>
    where
        D: IntoIterator,
        D::Item: Into<String>,
        A: IntoIterator,
        A::Item: Into<String>,
    {
        let declared: Vec<String> = declared.into_iter().map(Into::into).collect();
        let auto: Vec<String> = auto.into_iter().map(Into::into).collect();

        let mut declared_pats = Vec::with_capacity(declared.len());
        for pattern in &declared {
            declared_pats.push(Regex::new(pattern).map_err(Box::new)?);
        }

        let mut compiled_pats = Vec::with_capacity(declared_pats.len() + auto.len() + 1);
        compiled_pats.extend(declared_pats.iter().cloned());
        for path in &auto {
            let escaped = fancy_regex::escape(path);
            compiled_pats.push(Regex::new(&escaped).map_err(Box::new)?);
        }
        compiled_pats.push(saved_results_pattern());

        Ok(Self {
            declared,
            auto,
            declared_pats,
            compiled_pats,
        })
    }

    /// Build a sandbox from a validated [`EvalSpec`] and its file path.
    pub fn from_spec(spec: &EvalSpec, spec_path: &Path) -> Self {
        let resolved = resolve_non_strict(spec_path);
        Self::new(
            spec.sandbox.forbidden_files.iter().cloned(),
            [resolved.to_string_lossy().into_owned()],
        )
    }

    pub fn declared(&self) -> &[String] {
        &self.declared
    }

    pub fn auto(&self) -> &[String] {
        &self.auto
    }

    /// Return every path-like string in tool inputs matching a declared, auto, or saved-results rule.
    pub fn violations(&self, transcript: &[ConversationTurn]) -> Vec<String> {
        let mut found = Vec::new();
        let mut candidates = Vec::new();
        for turn in transcript {
            let Some(data) = turn.tool_input.as_ref().filter(|m| !m.is_empty()) else {
                continue;
            };
            candidates.clear();
            paths_in_map(data, &mut candidates);
            for path in candidates.drain(..) {
                if self
                    .compiled_pats
                    .iter()
                    .any(|pat| pat.is_match(&path).unwrap_or(false))
                {
                    found.push(path);
                }
            }
        }
        found
    }

    /// Return `true` when installing a skill file at `rel_posix` violates no declared pattern.
    pub fn permits_install(&self, rel_posix: &str) -> bool {
        let dot_slash = format!("./{rel_posix}");
        let alts = [rel_posix, dot_slash.as_str()];
        !self
            .declared_pats
            .iter()
            .any(|pat| alts.iter().any(|alt| pat.is_match(alt).unwrap_or(false)))
    }
}

impl Sandbox for SpecSandbox {
    fn violations(&self, transcript: &[ConversationTurn]) -> Vec<String> {
        SpecSandbox::violations(self, transcript)
    }
}

fn is_path_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    PATH_KEYS.contains(&lower.as_str())
}

fn paths_in_map(map: &Map<String, Value>, out: &mut Vec<String>) {
    // Top-level tool_input map is depth 0; its values begin at depth 1.
    for (key, val) in map {
        paths_in(val, 1, is_path_key(key), out);
    }
}

fn paths_in(val: &Value, depth: usize, path_key: bool, out: &mut Vec<String>) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    match val {
        Value::String(s) => {
            if path_key || s.contains('/') || s.contains('.') {
                out.push(s.clone());
            }
        }
        Value::Object(map) => {
            for (key, v) in map {
                paths_in(v, depth + 1, is_path_key(key), out);
            }
        }
        Value::Array(items) => {
            for item in items {
                paths_in(item, depth + 1, path_key, out);
            }
        }
        _ => {}
    }
}
