//! Stage and inventory the machine's user layer for an attempt (docs/adr/0028, 0020).

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use caliper_core::{RunContext, SkillRef};
use caliper_runtime::{frontmatter_name, install_skills};
use indexmap::IndexMap;

use crate::base::{AgentReport, CliHarnessHooks, HarnessError};
use crate::path_util::{lexical_normalize, resolve_path};

/// Sentinel recorded when a backend cannot list its loaded user MCP servers.
pub const UNLISTED_MCP: &str = "mcp:(not listed)";

/// Snapshot of user customizations staged into one isolated attempt home.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagedUserLayer {
    pub loads_user_layer: bool,
    pub spec_skill_names: BTreeSet<String>,
    pub spec_mcp_names: BTreeSet<String>,
    pub files: Vec<String>,
    pub skills: Vec<String>,
    pub plugin_skill_paths: IndexMap<String, String>,
    pub synced_skill_prefix: Option<String>,
}

impl StagedUserLayer {
    /// Sorted union of staged user skills and plugin command names.
    pub fn skill_names(&self) -> Vec<String> {
        let mut set: BTreeSet<String> = self.skills.iter().cloned().collect();
        for name in self.plugin_skill_paths.keys() {
            set.insert(name.clone());
        }
        set.into_iter().collect()
    }

    /// Account-synced skills exposed by the CLI matching `synced_skill_prefix`.
    pub fn synced(&self, report: &AgentReport) -> BTreeSet<String> {
        let Some(ref pfx) = self.synced_skill_prefix else {
            return BTreeSet::new();
        };
        if pfx.is_empty() {
            return BTreeSet::new();
        }
        report
            .exposed_skills
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter(|n| n.starts_with(pfx.as_str()))
            .cloned()
            .collect()
    }

    /// All user skill names (staged + plugin + synced when user layer is loaded).
    pub fn user_skill_names(&self, report: &AgentReport) -> Vec<String> {
        let mut set: BTreeSet<String> = self.skill_names().into_iter().collect();
        if self.loads_user_layer {
            set.extend(self.synced(report));
        }
        set.into_iter().collect()
    }

    /// Sorted prefixed customization inventory (`rules:`, `settings:`, `plugin:`, `skill:`, `mcp:`),
    /// or `None` when the attempt ran isolated without the user layer.
    pub fn loaded(&self, report: &AgentReport) -> Option<Vec<String>> {
        if !self.loads_user_layer {
            return None;
        }
        let mut items: BTreeSet<String> = self.files.iter().cloned().collect();
        for name in self.user_skill_names(report) {
            items.insert(format!("skill:{name}"));
        }
        match report.mcp_servers {
            None => {
                items.insert(UNLISTED_MCP.to_string());
            }
            Some(ref servers) => {
                for srv in servers {
                    if !self.spec_mcp_names.contains(srv) {
                        items.insert(format!("mcp:{srv}"));
                    }
                }
            }
        }
        Some(items.into_iter().collect())
    }

    /// Built-in skills exposed by the CLI that are neither declared, user, nor account-synced.
    pub fn builtin(&self, report: &AgentReport) -> Option<Vec<String>> {
        let exposed = report.exposed_skills.as_ref()?;
        let mut known: BTreeSet<String> = self.spec_skill_names.clone();
        known.extend(self.skill_names());
        known.extend(self.synced(report));
        let mut out: BTreeSet<String> = BTreeSet::new();
        for name in exposed {
            if !known.contains(name) {
                out.insert(name.clone());
            }
        }
        Some(out.into_iter().collect())
    }
}

/// Discover user skills across `sources`, skipping hidden/bundled directories and spec clashes.
pub fn discover_user_skills(
    sources: &[PathBuf],
    spec_skill_names: &BTreeSet<String>,
    recursive: bool,
    skill_name_from_dir: bool,
    bundled_manifest: Option<&str>,
) -> Result<Vec<SkillRef>, HarnessError> {
    let mut refs: Vec<SkillRef> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut visited: BTreeSet<PathBuf> = BTreeSet::new();

    for src in sources {
        if !src.is_dir() {
            continue;
        }
        let mut bundled: BTreeSet<String> = BTreeSet::new();
        if let Some(manifest) = bundled_manifest {
            let mf = src.join(manifest);
            if mf.is_file() {
                if let Ok(text) = fs::read_to_string(&mf) {
                    for line in text.lines() {
                        if !line.trim().is_empty() {
                            let entry = line.split_once(':').map(|(a, _)| a).unwrap_or(line).trim();
                            if !entry.is_empty() {
                                bundled.insert(entry.to_string());
                            }
                        }
                    }
                }
            }
        }

        let mut skip = spec_skill_names.clone();
        skip.extend(bundled);

        walk_skill_dir(
            src,
            true,
            recursive,
            skill_name_from_dir,
            &skip,
            &mut seen,
            &mut visited,
            &mut refs,
        )?;
    }

    Ok(refs)
}

#[allow(
    clippy::too_many_arguments,
    reason = "recursive directory-walk state passed explicitly without heap wrapper"
)]
fn walk_skill_dir(
    cur: &Path,
    is_root: bool,
    recursive: bool,
    skill_name_from_dir: bool,
    skip: &BTreeSet<String>,
    seen: &mut BTreeSet<String>,
    visited: &mut BTreeSet<PathBuf>,
    refs: &mut Vec<SkillRef>,
) -> Result<(), HarnessError> {
    let resolved = resolve_path(cur);
    if !visited.insert(resolved) {
        return Ok(());
    }

    let Ok(entries) = fs::read_dir(cur) else {
        return Ok(());
    };

    let mut subdirs: Vec<PathBuf> = Vec::new();
    let mut has_skill_md = false;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if path.is_dir() {
            if !name_str.starts_with('.') {
                subdirs.push(path);
            }
        } else if name_str == "SKILL.md" {
            has_skill_md = true;
        }
    }

    subdirs.sort();

    if has_skill_md && !(is_root && !recursive) {
        let md = cur.join("SKILL.md");
        let name = if skill_name_from_dir {
            cur.file_name().and_then(|n| n.to_str()).map(str::to_string)
        } else {
            let text = fs::read_to_string(&md).map_err(|e| {
                HarnessError::Configuration(format!("failed to read {}: {e}", md.display()))
            })?;
            frontmatter_name(&text)
        };

        if let Some(name) = name.filter(|n| !n.is_empty()) {
            if !skip.contains(&name) && !seen.contains(&name) {
                if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
                    return Err(HarnessError::Configuration(format!(
                        "Invalid user skill name: '{name}'"
                    )));
                }
                seen.insert(name.clone());
                refs.push(SkillRef::from_path(name, md));
            }
        }
        return Ok(());
    }

    if is_root || recursive {
        for sub in subdirs {
            walk_skill_dir(
                &sub,
                false,
                recursive,
                skill_name_from_dir,
                skip,
                seen,
                visited,
                refs,
            )?;
        }
    }

    Ok(())
}

/// Copy the machine's user layer into the attempt's isolated home before the agent runs.
pub fn stage<H: CliHarnessHooks + ?Sized>(
    harness: &H,
    ctx: &RunContext,
) -> Result<StagedUserLayer, HarnessError> {
    let mut layer = StagedUserLayer {
        loads_user_layer: false,
        spec_skill_names: ctx.spec_skill_names.clone(),
        spec_mcp_names: ctx.spec_mcp_names.clone(),
        files: Vec::new(),
        skills: Vec::new(),
        plugin_skill_paths: IndexMap::new(),
        synced_skill_prefix: harness.synced_skill_prefix().map(str::to_string),
    };

    if !(ctx.user_customizations && harness.supports_mcp()) {
        return Ok(layer);
    }

    let target = harness.attempt_config_home(ctx);
    let source = harness.user_path(&target, ctx);
    let mut files: Vec<String> = Vec::new();

    for name in harness.user_rules() {
        let src_file = source.join(name);
        if src_file.is_file() {
            let dst_file = target.join(name);
            if let Some(parent) = dst_file.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    HarnessError::Configuration(format!(
                        "failed to create rules dir {}: {e}",
                        parent.display()
                    ))
                })?;
            }
            fs::copy(&src_file, &dst_file).map_err(|e| {
                HarnessError::Configuration(format!(
                    "failed to copy user rules {}: {e}",
                    src_file.display()
                ))
            })?;
            files.push(format!("rules:{name}"));
        }
    }

    for setting in harness.user_settings_files() {
        if source.join(setting).is_file() {
            files.push(format!("settings:{setting}"));
        }
    }

    let (plugins, plugin_skill_paths) = harness.stage_plugins(ctx)?;
    layer.loads_user_layer = true;
    files.extend(plugins);
    layer.files = files;
    layer.plugin_skill_paths = plugin_skill_paths;

    let sources = harness.user_skill_sources(ctx);
    let refs = discover_user_skills(
        &sources,
        &ctx.spec_skill_names,
        harness.recursive_user_skills(),
        harness.skill_name_from_dir(),
        harness.bundled_manifest(),
    )?;

    if !refs.is_empty() {
        install_skills(&refs, &harness.skills_root(ctx), &ctx.forbidden_files).map_err(|e| {
            HarnessError::Configuration(format!("failed to install user skills: {e}"))
        })?;
    }

    let mut skill_names: Vec<String> = refs.into_iter().map(|r| r.name).collect();
    skill_names.sort();
    layer.skills = skill_names;
    Ok(layer)
}

/// Copy a user directory preserving symlinks, repointing relative symlinks that escape `source`.
pub fn copy_user_tree(source: &Path, copy: &Path) -> io::Result<()> {
    copy_dir_preserving_symlinks(source, copy)?;
    repoint_escaping_symlinks(source, copy, copy)
}

fn copy_dir_preserving_symlinks(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&src_path)?;
            if fs::symlink_metadata(&dst_path).is_ok() {
                if dst_path.is_dir() && !fs::symlink_metadata(&dst_path)?.file_type().is_symlink() {
                    fs::remove_dir_all(&dst_path)?;
                } else {
                    fs::remove_file(&dst_path)?;
                }
            }
            create_symlink(&target, &dst_path, src_path.is_dir())?;
        } else if meta.is_dir() {
            copy_dir_preserving_symlinks(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn repoint_escaping_symlinks(source_root: &Path, copy_root: &Path, cur: &Path) -> io::Result<()> {
    let norm_source = lexical_normalize(source_root);
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path)?;
            if target.is_absolute() {
                continue;
            }
            let rel = path
                .parent()
                .and_then(|p| p.strip_prefix(copy_root).ok())
                .unwrap_or_else(|| Path::new(""));
            let resolved = lexical_normalize(&norm_source.join(rel).join(&target));
            if !resolved.starts_with(&norm_source) {
                let is_dir = resolved.is_dir();
                fs::remove_file(&path)?;
                create_symlink(&resolved, &path, is_dir)?;
            }
        } else if meta.is_dir() {
            repoint_escaping_symlinks(source_root, copy_root, &path)?;
        }
    }
    Ok(())
}

fn create_symlink(target: &Path, link: &Path, _is_dir: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        if _is_dir {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
}
