//! Run environment resolved once before any attempt (docs/adr/0028, 0036).

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use caliper_core::{
    EvalSpec, PlantedTurn, RunContext, SpecError, TaskSpec, DEFAULT_USER_CUSTOMIZATIONS,
};
use caliper_runtime::{
    apply_ablation, resolve_skills, undeclared_slash_commands, validate_activates, AblationError,
    AttemptWorkdir, SkillFetcher, SkillResolutionError,
};
use indexmap::IndexMap;
use thiserror::Error;

use crate::base::{HarnessBackend, HarnessError};
use crate::mcp::resolve_declared_paths;
use crate::path_util::resolve_path;

/// Where the effective `user_customizations` boolean came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserCustomizationsSource {
    Flag,
    Spec,
    Default,
}

impl UserCustomizationsSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Spec => "spec",
            Self::Default => "default",
        }
    }
}

impl fmt::Display for UserCustomizationsSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolved user-customizations decision before staging attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserCustomizations {
    pub load: bool,
    pub source: UserCustomizationsSource,
    pub ignored: bool,
}

impl UserCustomizations {
    pub fn explicit(self) -> bool {
        self.source != UserCustomizationsSource::Default
    }
}

/// Decide whether attempts should load user customizations: CLI flag > spec > default.
pub fn choose_user_customizations(
    flag: Option<bool>,
    spec: &EvalSpec,
    harness: &dyn HarnessBackend,
) -> UserCustomizations {
    let (wanted, source) = if let Some(val) = flag {
        (val, UserCustomizationsSource::Flag)
    } else if let Some(val) = spec.user_customizations {
        (val, UserCustomizationsSource::Spec)
    } else {
        (
            DEFAULT_USER_CUSTOMIZATIONS,
            UserCustomizationsSource::Default,
        )
    };
    let ignored = wanted && !harness.supports_mcp();
    UserCustomizations {
        load: !ignored && wanted,
        source,
        ignored,
    }
}

/// Errors produced while resolving a run's skills, ablations, histories, or backend capabilities.
#[derive(Debug, Error)]
pub enum EnvironmentError {
    #[error(transparent)]
    Skill(#[from] SkillResolutionError),
    #[error(transparent)]
    Ablation(#[from] AblationError),
    #[error(transparent)]
    Spec(#[from] SpecError),
    #[error(transparent)]
    Harness(#[from] HarnessError),
}

/// Resolved per-run inputs shared across all attempts of a run.
#[derive(Debug, Clone, PartialEq)]
pub struct RunEnvironment {
    pub base: RunContext,
    pub ablated: Vec<String>,
    pub ablated_skills: bool,
    pub histories: IndexMap<String, Vec<PlantedTurn>>,
}

impl RunEnvironment {
    pub fn user_customizations(&self) -> bool {
        self.base.user_customizations
    }

    /// Build a fresh per-attempt [`RunContext`] bound to `task`, `attempt`, and `wd`.
    pub fn context(&self, task: &TaskSpec, attempt: usize, wd: &AttemptWorkdir) -> RunContext {
        let mut ctx = self.base.clone();
        ctx.task_id = task.id.clone();
        ctx.attempt = attempt;
        ctx.prompt = task.prompt.clone();
        ctx.isolated_home = wd.home().to_string_lossy().into_owned();
        ctx.workdir = wd.path().to_string_lossy().into_owned();
        ctx.history = self.histories.get(&task.id).cloned();
        ctx
    }

    /// Expected activation list for `task`, cleared when any skill was ablated.
    pub fn expected_activation(&self, task: &TaskSpec) -> Option<Vec<String>> {
        if self.ablated_skills {
            None
        } else {
            task.activates.clone()
        }
    }
}

/// Generic hint listing every history-capable backend (synced with `test_architecture.py`).
pub const GENERIC_HISTORY_HINT: &str = "Use 'claude-code', 'codex', 'pi', or 'opencode' \
     (--model claude-code, --model codex, --model pi, --model opencode).";

/// Resolve skills, planted histories, ablations, MCP capability guards, and user customizations
/// once before any attempt starts (docs/adr/0028, 0036).
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors Python resolve_environment entry-point parameters"
)]
pub fn resolve_environment(
    spec: &EvalSpec,
    spec_path: &Path,
    harness: &dyn HarnessBackend,
    ablate: &[String],
    user_customizations: Option<bool>,
    timeout: u64,
    fetcher: Option<&mut SkillFetcher>,
    on_warning: Option<&dyn Fn(&str)>,
) -> Result<RunEnvironment, EnvironmentError> {
    let resolved_spec = resolve_path(spec_path);
    let sdir = resolved_spec
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let spec_parent = spec_path.parent().unwrap_or_else(|| Path::new("."));
    let forbid = &spec.sandbox.forbidden_files;

    let refs = resolve_skills(&spec.skills, spec_parent, fetcher, forbid)?;
    validate_activates(&spec.tasks, &refs, true)?;

    let mut histories: IndexMap<String, Vec<PlantedTurn>> = IndexMap::new();
    for task in &spec.tasks {
        if let Some(turns) = task.planted_history(&sdir)? {
            histories.insert(task.id.clone(), turns);
        }
    }

    if let Some(warn) = on_warning {
        if !histories.is_empty() {
            let mut planted: IndexMap<String, Vec<PlantedTurn>> = IndexMap::new();
            for task in &spec.tasks {
                if let Some(turns) = histories.get(&task.id) {
                    planted.insert(task.name.clone(), turns.clone());
                }
            }
            for msg in undeclared_slash_commands(&planted, &refs) {
                warn(&msg);
            }
        }
    }

    let (kept, mcp_kept, ablated, cut_skills) = apply_ablation(&refs, ablate, &spec.mcp)?;

    if !mcp_kept.is_empty() && !harness.supports_mcp() {
        let why = match harness.mcp_unsupported_hint() {
            Some(hint) => format!(".\n\n{hint}"),
            None => " yet (only 'claude-code' in this release).".to_string(),
        };
        return Err(HarnessError::Configuration(format!(
            "'{}' does not support MCP{why}",
            harness.name()
        ))
        .into());
    }

    if !histories.is_empty() && !harness.supports_history() {
        let hint = harness
            .history_unsupported_hint()
            .unwrap_or(GENERIC_HISTORY_HINT);
        return Err(HarnessError::Configuration(format!(
            "'{}' lacks history:.\n\n{hint}",
            harness.name()
        ))
        .into());
    }

    let custom = choose_user_customizations(user_customizations, spec, harness);
    if custom.ignored && custom.explicit() {
        if let Some(warn) = on_warning {
            warn(&format!(
                "User customizations have no effect on '{}'.",
                harness.name()
            ));
        }
    }

    let has_mcp = spec.has_mcp_field || !spec.mcp.is_empty();
    let mcp = has_mcp.then(|| resolve_declared_paths(&mcp_kept, &sdir));
    let extra_path: Vec<String> = spec
        .sandbox
        .extra_path
        .iter()
        .map(|p| resolve_path(&sdir.join(p)).to_string_lossy().into_owned())
        .collect();
    let spec_mcp_names: BTreeSet<String> = spec.mcp.keys().cloned().collect();
    let spec_skill_names: BTreeSet<String> = refs.iter().map(|r| r.name.clone()).collect();

    let base = RunContext {
        task_id: String::new(),
        attempt: 0,
        prompt: String::new(),
        skill_refs: kept,
        model: None,
        timeout,
        isolated_home: String::new(),
        workdir: String::new(),
        extra_path,
        forbidden_files: forbid.clone(),
        mcp_servers: mcp,
        user_customizations: custom.load,
        spec_mcp_names,
        spec_skill_names,
        history: None,
    };

    Ok(RunEnvironment {
        base,
        ablated,
        ablated_skills: cut_skills,
        histories,
    })
}
