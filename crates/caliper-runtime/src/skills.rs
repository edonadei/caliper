//! Resolving, ablating, and installing the skill neighbourhood (docs/adr/0013, 0015, 0017, 0025).

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use caliper_core::{McpServer, PlantedTurn, SkillEntry, SkillRef, TaskSpec, MCP_ABLATION_PREFIX};
use fancy_regex::Regex as FancyRegex;
use indexmap::IndexMap;
use regex::Regex;
use thiserror::Error;
use walkdir::WalkDir;

use crate::fs_util::{expand_tilde, resolve_path, to_posix};
use crate::skillfetch::{SkillFetcher, SkillResolutionError, SkillResolutionErrorKind};

/// Directories always excluded from skill installation and snapshotting.
pub const EXCLUDE_DIRS: &[&str] = &[".caliper", ".git", "__pycache__", "node_modules", ".venv"];

/// Maximum single file size (5 MiB) copied when installing or snapshotting a skill.
pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;

fn frontmatter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\A---\r?\n(.*?)\r?\n---").expect("valid regex"))
}

fn name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)^name:[ \t]*([^\r\n\s][^\r\n]*?)(?:[ \t]+#[^\r\n]*)?[ \t]*\r?$")
            .expect("valid regex")
    })
}

/// Error raised when `--ablate` specifies an unknown or ambiguous skill/MCP name.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct AblationError(pub String);

impl AblationError {
    /// Human-facing panel title matching Python `AblationError.title`.
    pub const TITLE: &'static str = "Invalid ablation";

    pub fn title(&self) -> &'static str {
        Self::TITLE
    }
}

impl From<AblationError> for SkillResolutionError {
    fn from(err: AblationError) -> Self {
        Self {
            message: err.0,
            title: Some(AblationError::TITLE.to_string()),
            kind: SkillResolutionErrorKind::Ablation,
        }
    }
}

/// Return the body of a `SKILL.md` document with leading YAML frontmatter stripped.
pub fn skill_body(text: &str) -> String {
    match frontmatter_re().find(text) {
        Some(m) => text[m.end()..].trim().to_string(),
        None => text.trim().to_string(),
    }
}

/// Parse the leading YAML frontmatter block as a YAML mapping, or empty mapping if absent/invalid.
pub fn frontmatter(text: &str) -> serde_yaml::Mapping {
    let Some(caps) = frontmatter_re().captures(text) else {
        return serde_yaml::Mapping::new();
    };
    let Some(block) = caps.get(1) else {
        return serde_yaml::Mapping::new();
    };
    match serde_yaml::from_str::<serde_yaml::Value>(block.as_str()) {
        Ok(serde_yaml::Value::Mapping(map)) => map,
        _ => serde_yaml::Mapping::new(),
    }
}

/// Extract the frontmatter `name:` value from `SKILL.md` text, falling back to line parsing on invalid YAML.
pub fn frontmatter_name(text: &str) -> Option<String> {
    let data = frontmatter(text);
    if !data.is_empty() {
        let key = serde_yaml::Value::String("name".to_string());
        return match data.get(&key) {
            Some(serde_yaml::Value::String(s)) => Some(s.trim().to_string()),
            _ => None,
        };
    }
    let block = frontmatter_re().captures(text)?.get(1)?.as_str();
    let matched = name_re().captures(block)?.get(1)?.as_str();
    Some(matched.trim_matches(|c| c == '"' || c == '\'').to_string())
}

/// Resolve all declared `skills:` entries (local paths and git sources) into validated [`SkillRef`]s.
pub fn resolve_skills(
    entries: &[SkillEntry],
    spec_dir: &Path,
    fetcher: Option<&mut SkillFetcher>,
    forbidden_files: &[String],
) -> Result<Vec<SkillRef>, SkillResolutionError> {
    resolve_skills_with_max_bytes(entries, spec_dir, fetcher, forbidden_files, MAX_FILE_BYTES)
}

/// Resolve declared skills with a custom maximum file-size cap (exposed for testing oversized `SKILL.md`).
pub fn resolve_skills_with_max_bytes(
    entries: &[SkillEntry],
    spec_dir: &Path,
    fetcher: Option<&mut SkillFetcher>,
    forbidden_files: &[String],
    max_file_bytes: u64,
) -> Result<Vec<SkillRef>, SkillResolutionError> {
    let mut default_fetcher = SkillFetcher::new();
    let fetcher = fetcher.unwrap_or(&mut default_fetcher);
    let compiled_forbidden = compile_forbidden(forbidden_files)?;
    let mut seen: IndexMap<String, SkillRef> = IndexMap::new();

    for entry in entries {
        let (raw, path, source_kind, git_repo, git_sha) = match entry {
            SkillEntry::Git(src) => {
                let Some(fetched) = fetcher.materialize(src)? else {
                    continue;
                };
                let raw = format!("{}:{}", src.repo, src.path);
                let bad = links_escaping(&fetched.path, &fetched.checkout);
                if !bad.is_empty() {
                    return Err(SkillResolutionError::new(format!(
                        "{raw}: symlinks point outside the repo: {}",
                        bad.join(", ")
                    )));
                }
                (
                    raw,
                    fetched.path,
                    "git".to_string(),
                    Some(fetched.repo),
                    Some(fetched.sha),
                )
            }
            SkillEntry::Path(entry_str) => {
                let joined = spec_dir.join(expand_tilde(Path::new(entry_str)));
                let path = resolve_path(&joined);
                (entry_str.clone(), path, "path".to_string(), None, None)
            }
        };

        if path.file_name().and_then(|s| s.to_str()) != Some("SKILL.md") {
            return Err(SkillResolutionError::new(format!(
                "'{raw}' is not a SKILL.md (install SKILL.md)."
            )));
        }
        if !path.is_file() {
            let why = if path.exists() {
                "is not a file"
            } else {
                "does not exist"
            };
            return Err(SkillResolutionError::new(format!(
                "skill '{raw}' {why}: {}",
                path.display()
            )));
        }
        let bytes = fs::read(&path).map_err(|err| {
            SkillResolutionError::new(format!("cannot read UTF-8 {}: {err}", path.display()))
        })?;
        let text = String::from_utf8(bytes).map_err(|err| {
            SkillResolutionError::new(format!("cannot read UTF-8 {}: {err}", path.display()))
        })?;

        let name = frontmatter_name(&text);
        let valid_name = name
            .as_deref()
            .filter(|n| is_valid_skill_name(n))
            .map(str::to_string);
        let Some(name) = valid_name else {
            let repr = match name {
                Some(ref s) => format!("'{s}'"),
                None => "None".to_string(),
            };
            return Err(SkillResolutionError::new(format!(
                "{}: invalid frontmatter name {repr}.",
                path.display()
            )));
        };

        let parent = path.parent().unwrap_or_else(|| Path::new(""));
        if !copies(
            parent,
            Path::new("SKILL.md"),
            &compiled_forbidden,
            max_file_bytes,
        ) {
            return Err(SkillResolutionError::new(format!(
                "{}: SKILL.md would not be installed.",
                path.display()
            )));
        }

        let key = name.to_lowercase();
        if let Some(prev) = seen.get(&key) {
            return Err(SkillResolutionError::new(format!(
                "two skills both declare name: '{}'/'{}' ({}, {}).",
                prev.name,
                name,
                prev.path.display(),
                path.display()
            )));
        }

        seen.insert(
            key,
            SkillRef {
                name,
                path,
                source_kind,
                git_repo,
                git_sha,
            },
        );
    }

    Ok(seen.into_values().collect())
}

/// Result of applying `--ablate` flags to resolved skills and declared MCP servers.
pub type AblationOutcome = (
    Vec<SkillRef>,
    IndexMap<String, McpServer>,
    Vec<String>,
    bool,
);

/// Apply `--ablate` entries (`name`, `skill:name`, `mcp:name`) to skills and MCP servers.
///
/// Returns `(kept_refs, kept_mcp, sorted_markers, ablated_any_skill)`.
pub fn apply_ablation(
    refs: &[SkillRef],
    ablate: &[String],
    mcp: &IndexMap<String, McpServer>,
) -> Result<AblationOutcome, AblationError> {
    let s_names: HashSet<&str> = refs.iter().map(|r| r.name.as_str()).collect();
    let m_names: HashSet<&str> = mcp.keys().map(String::as_str).collect();
    let mut rm_s: HashSet<String> = HashSet::new();
    let mut rm_m: HashSet<String> = HashSet::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut ambig: Vec<String> = Vec::new();

    for entry in ablate {
        let (kind, rest) = match entry.split_once(':') {
            Some((k @ ("skill" | "mcp"), r)) => (k, r),
            _ => ("", entry.as_str()),
        };
        let hit_s = kind != "mcp" && s_names.contains(rest);
        let hit_m = kind != "skill" && m_names.contains(rest);
        if hit_s && hit_m {
            ambig.push(rest.to_string());
        } else if hit_s {
            rm_s.insert(rest.to_string());
        } else if hit_m {
            rm_m.insert(rest.to_string());
        } else {
            unknown.push(entry.clone());
        }
    }

    if !unknown.is_empty() {
        return Err(AblationError(format!(
            "--ablate unknown: {}",
            unknown.join(", ")
        )));
    }
    if !ambig.is_empty() {
        let qual = ambig
            .iter()
            .map(|n| format!("skill:{n}/mcp:{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(AblationError(format!("--ablate ambiguous ({qual})")));
    }

    let mut markers: Vec<String> = rm_s
        .iter()
        .cloned()
        .chain(rm_m.iter().map(|n| format!("{MCP_ABLATION_PREFIX}{n}")))
        .collect();
    markers.sort();

    let kept_refs: Vec<SkillRef> = refs
        .iter()
        .filter(|r| !rm_s.contains(&r.name))
        .cloned()
        .collect();
    let kept_mcp: IndexMap<String, McpServer> = mcp
        .iter()
        .filter(|(k, _)| !rm_m.contains(k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    Ok((kept_refs, kept_mcp, markers, !rm_s.is_empty()))
}

/// Validate that every name in `task.activates` is declared in `refs` when `closed` is `true`.
pub fn validate_activates(
    tasks: &[TaskSpec],
    refs: &[SkillRef],
    closed: bool,
) -> Result<(), SkillResolutionError> {
    if !closed {
        return Ok(());
    }
    let declared: BTreeSet<&str> = refs.iter().map(|r| r.name.as_str()).collect();
    for task in tasks {
        if let Some(ref activates) = task.activates {
            let unknown: Vec<&str> = activates
                .iter()
                .map(String::as_str)
                .filter(|n| !declared.contains(n))
                .collect();
            if !unknown.is_empty() {
                let listed = if declared.is_empty() {
                    "(none)".to_string()
                } else {
                    declared.iter().copied().collect::<Vec<_>>().join(", ")
                };
                return Err(SkillResolutionError::new(format!(
                    "Task '{}': {} not declared ({listed}).",
                    task.name,
                    unknown.join(", ")
                )));
            }
        }
    }
    Ok(())
}

/// Return `(skill_name, args)` if `turn` invokes a slash command naming a declared skill.
pub fn declared_slash_command(turn: &PlantedTurn, refs: &[SkillRef]) -> Option<(String, String)> {
    let cmd = turn.slash_command()?;
    refs.iter().any(|r| r.name == cmd.0).then_some(cmd)
}

/// Return warning strings for any planted `/<name>` slash command not declared in `refs`.
pub fn undeclared_slash_commands(
    histories: &IndexMap<String, Vec<PlantedTurn>>,
    refs: &[SkillRef],
) -> Vec<String> {
    let declared: HashSet<&str> = refs.iter().map(|r| r.name.as_str()).collect();
    let mut warnings = Vec::new();
    for (task_name, turns) in histories {
        for turn in turns {
            if let Some((cmd_name, _)) = turn.slash_command() {
                if !declared.contains(cmd_name.as_str()) {
                    warnings.push(format!(
                        "Task '{task_name}' plants /{cmd_name}, undeclared in skills:."
                    ));
                }
            }
        }
    }
    warnings
}

/// Copy every installable file from each skill in `refs` into `root/<skill.name>/`.
pub fn install_skills(refs: &[SkillRef], root: &Path, forbidden: &[String]) -> io::Result<()> {
    for skill_ref in refs {
        for rel in installed_files(skill_ref.directory(), forbidden) {
            let target = root.join(&skill_ref.name).join(&rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(skill_ref.directory().join(&rel), &target)?;
        }
    }
    Ok(())
}

/// Return sorted relative paths of every file inside `directory` permitted for installation.
pub fn installed_files(directory: &Path, forbidden: &[String]) -> Vec<PathBuf> {
    let compiled = compile_forbidden(forbidden).unwrap_or_default();
    let mut files = Vec::new();
    for entry in WalkDir::new(directory).follow_links(false) {
        let Ok(entry) = entry else {
            continue;
        };
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(rel) = path.strip_prefix(directory) else {
            continue;
        };
        if copies(directory, rel, &compiled, MAX_FILE_BYTES) {
            files.push(rel.to_path_buf());
        }
    }
    files.sort();
    files
}

fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn compile_forbidden(patterns: &[String]) -> Result<Vec<FancyRegex>, SkillResolutionError> {
    patterns
        .iter()
        .map(|pat| {
            FancyRegex::new(pat).map_err(|err| {
                SkillResolutionError::new(format!("invalid forbidden_files regex '{pat}': {err}"))
            })
        })
        .collect()
}

fn permits_install(rel_posix: &str, forbidden: &[FancyRegex]) -> bool {
    let dot_alt = format!("./{rel_posix}");
    for pat in forbidden {
        if pat.is_match(rel_posix).unwrap_or(false) || pat.is_match(&dot_alt).unwrap_or(false) {
            return false;
        }
    }
    true
}

fn permitted(path: &Path, forbidden: &[FancyRegex]) -> bool {
    for comp in path.components() {
        if let Component::Normal(seg) = comp {
            if seg.to_str().is_some_and(|s| EXCLUDE_DIRS.contains(&s)) {
                return false;
            }
        }
    }
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with(".eval.yaml"))
    {
        return false;
    }
    permits_install(&to_posix(path), forbidden)
}

fn copies(directory: &Path, rel: &Path, forbidden: &[FancyRegex], max_bytes: u64) -> bool {
    let item = directory.join(rel);
    let mut paths = vec![rel.to_path_buf()];
    let Ok(sym_meta) = fs::symlink_metadata(&item) else {
        return false;
    };
    if sym_meta.file_type().is_symlink() {
        let dest = resolve_path(&item);
        let root = resolve_path(directory);
        match dest.strip_prefix(&root) {
            Ok(stripped) => paths.push(stripped.to_path_buf()),
            Err(_) => paths.push(dest),
        }
    }
    if !paths.iter().all(|p| permitted(p, forbidden)) {
        return false;
    }
    fs::metadata(&item).is_ok_and(|meta| meta.len() <= max_bytes)
}

/// Detect symlinks along `skill_md`'s path or inside its directory escaping `checkout`.
pub(crate) fn links_escaping(skill_md: &Path, checkout: &Path) -> Vec<String> {
    let root = resolve_path(checkout);
    let is_bad = |path: &Path| -> bool {
        fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
            && !resolve_path(path).starts_with(&root)
    };

    if let Ok(rel_skill) = skill_md.strip_prefix(checkout) {
        let mut prefix = checkout.to_path_buf();
        let mut selected_bad = Vec::new();
        for comp in rel_skill.components() {
            prefix.push(comp.as_os_str());
            if is_bad(&prefix) {
                if let Ok(rel) = prefix.strip_prefix(checkout) {
                    selected_bad.push(to_posix(rel));
                }
            }
        }
        if !selected_bad.is_empty() {
            return selected_bad;
        }
    }

    let sdir = skill_md.parent().unwrap_or(checkout);
    let mut found = Vec::new();
    for entry in WalkDir::new(sdir).follow_links(false) {
        let Ok(entry) = entry else {
            continue;
        };
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        let Ok(rel_in_sdir) = path.strip_prefix(sdir) else {
            continue;
        };
        if is_bad(path) && !path.is_dir() && permitted(rel_in_sdir, &[]) {
            if let Ok(rel_in_checkout) = path.strip_prefix(checkout) {
                found.push(to_posix(rel_in_checkout));
            }
        }
    }
    found.sort();
    found
}
