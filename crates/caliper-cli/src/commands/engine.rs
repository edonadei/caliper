//! Engine resolution from `--model` / `--judge-model` (docs/adr/0004, docs/adr/0034).

use caliper_core::{
    get_backend, is_valid_backend, parse_target, EvalSpec, DEFAULT_BACKEND, VALID_BACKENDS,
};
use caliper_harness::{get_harness, EvalJudge, HarnessBackend, HarnessError};
use caliper_runtime::{find_python, python_executable};

use crate::commands::diagnosis::{py_repr, CommandError};

const EFFORTS: &[&str] = &[
    "off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// Resolved runtime agent backend and judge backend configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Engine {
    pub backend: String,
    pub model: Option<String>,
    pub judge_backend: String,
    pub judge_model: Option<String>,
    pub judge_named: bool,
    pub effort: Option<String>,
    pub judge_effort: Option<String>,
}

impl Engine {
    /// Instantiate the configured agent harness.
    pub fn harness(&self) -> Result<Box<dyn HarnessBackend>, HarnessError> {
        get_harness(&self.backend, self.model.as_deref(), self.effort.as_deref())
    }

    /// Instantiate the configured evaluation judge.
    pub fn judge(&self) -> EvalJudge {
        EvalJudge::new(
            &self.judge_backend,
            self.judge_model.as_deref(),
            self.judge_effort.as_deref(),
        )
    }
}

/// Parse `--model` and `--judge-model`, rejecting unknown backends, efforts, or pi suffixes.
pub fn resolve_engine(
    model: Option<&str>,
    judge_model: Option<&str>,
) -> Result<Engine, CommandError> {
    let (raw_backend, m_name, effort) = match model {
        Some(target) if !target.is_empty() => parse_target(target),
        _ => (None, None, None),
    };
    let backend = raw_backend.unwrap_or_else(|| DEFAULT_BACKEND.to_string());

    let (j_back, j_mod, j_eff) = match judge_model {
        Some(target) if !target.is_empty() => {
            let (jb, jm, je) = parse_target(target);
            (jb.unwrap_or_else(|| DEFAULT_BACKEND.to_string()), jm, je)
        }
        _ => (backend.clone(), None, None),
    };

    let targets = [
        (
            "--model",
            backend.as_str(),
            m_name.as_deref(),
            effort.as_deref(),
        ),
        (
            "--judge-model",
            j_back.as_str(),
            j_mod.as_deref(),
            j_eff.as_deref(),
        ),
    ];

    for (flag, chosen, chosen_m, chosen_e) in targets {
        if !is_valid_backend(chosen) {
            let mut known: Vec<&str> = VALID_BACKENDS.to_vec();
            known.sort_unstable();
            let known_str = known.join(", ");
            let msg = format!(
                "Unknown backend {} in {flag}.\n\nKnown backends: {known_str}.\nPass {flag} <backend>[:<model>], e.g. {flag} codex:gpt-5-codex, or a bare model name for the default {DEFAULT_BACKEND} backend.",
                py_repr(chosen)
            );
            return Err(CommandError::cannot_run_titled(msg, "Unknown backend"));
        }

        let Some(levels) = get_backend(chosen).and_then(|b| b.effort_levels) else {
            continue;
        };

        if let Some(e) = chosen_e {
            if !levels.contains(&e) {
                let mut ordered_levels: Vec<&str> = levels.to_vec();
                ordered_levels.sort_by_key(|&lv| {
                    let rank = EFFORTS.iter().position(|&w| w == lv).unwrap_or(99);
                    (rank, lv)
                });
                let ordered = ordered_levels.join(", ");
                let msg = format!(
                    "{chosen} has no effort level {} (in {flag}).\n\n{chosen} accepts: {ordered}.\nPass {flag} {chosen}[:<model>]@<level>, or leave @<level> off for the CLI's default.",
                    py_repr(e)
                );
                return Err(CommandError::cannot_run_titled(msg, "Unknown effort"));
            }
        }

        if chosen == "pi" {
            if let Some(cm) = chosen_m {
                if let Some((head, suffix)) = cm.rsplit_once(':') {
                    if !head.is_empty() && levels.contains(&suffix) {
                        let msg = format!(
                            "{flag} pi:{cm} names pi's thinking level as a model suffix, which the run would not record.\n\nPass {flag} pi:{head}@{suffix} instead."
                        );
                        return Err(CommandError::cannot_run_titled(
                            msg,
                            "Effort as a model suffix",
                        ));
                    }
                }
            }
        }
    }

    Ok(Engine {
        backend,
        model: m_name,
        judge_backend: j_back,
        judge_model: j_mod,
        judge_named: judge_model.is_some(),
        effort,
        judge_effort: j_eff,
    })
}

/// Refuse an `expect:` spec before any attempt when its judge CLI is missing.
pub fn check_judge_cli(engine: &Engine, spec: &EvalSpec) -> Result<(), CommandError> {
    check_judge_cli_with(engine, spec, |backend, model| {
        get_harness(backend, model, None)
            .map(|h| h.prompt_cli_missing())
            .unwrap_or(false)
    })
}

/// Testable seam for [`check_judge_cli`] accepting a custom missing-CLI probe.
pub fn check_judge_cli_with<F>(
    engine: &Engine,
    spec: &EvalSpec,
    is_missing: F,
) -> Result<(), CommandError>
where
    F: FnOnce(&str, Option<&str>) -> bool,
{
    let has_expect = spec
        .tasks
        .iter()
        .any(|t| t.expect.as_deref().is_some_and(|s| !s.is_empty()));
    if !has_expect {
        return Ok(());
    }
    if !is_missing(&engine.judge_backend, engine.judge_model.as_deref()) {
        return Ok(());
    }

    let j = &engine.judge_backend;
    let (head, way) = if !engine.judge_named {
        (
            format!(
                "The {j} CLI isn't installed. It would run the agent (--model) and, with no --judge-model, grade the `expect:` checks too."
            ),
            "pick an installed one with --model".to_string(),
        )
    } else {
        let way = if j == &engine.backend {
            "point --judge-model at an installed backend".to_string()
        } else {
            format!(
                "remove --judge-model and {} (your --model) will grade too",
                engine.backend
            )
        };
        (
            format!(
                "--judge-model {j} asks {j} to grade the `expect:` checks, but the {j} CLI isn't installed."
            ),
            way,
        )
    };
    let msg = format!("{head}\n\nInstall and sign in to the {j} CLI, or {way}.");
    Err(CommandError::cannot_run_titled(msg, "No judge"))
}

/// Refuse an `assert:` spec before any attempt when no working Python 3 interpreter is available.
pub fn check_assert_python(spec: &EvalSpec) -> Result<(), CommandError> {
    check_assert_python_with(spec, find_python)
}

/// Testable seam for [`check_assert_python`] accepting a custom Python 3 probe.
pub fn check_assert_python_with<F>(spec: &EvalSpec, probe: F) -> Result<(), CommandError>
where
    F: FnOnce() -> Result<String, String>,
{
    let has_assert = spec
        .tasks
        .iter()
        .any(|t| t.assert_script.as_deref().is_some_and(|s| !s.is_empty()));
    if !has_assert {
        return Ok(());
    }
    match probe() {
        Ok(_) => Ok(()),
        Err(detail) => {
            let exe = python_executable();
            let msg = format!(
                "This spec has `assert:` checks, which run under Python 3, but no working Python 3 interpreter was found ({detail}).\n\nInstall Python 3 and ensure `{exe}` is on your PATH, then rerun."
            );
            Err(CommandError::cannot_run_titled(msg, "No Python"))
        }
    }
}
