//! Pure comparison of two saved runs (docs/CONTEXT.md → Run comparison).

use std::collections::{BTreeMap, BTreeSet};

use caliper_core::{
    RunComparison, RunMeta, RunResults, SkillDriftRecord, SkillSnapshot, TaskComparison, TaskResult,
};
use indexmap::IndexMap;
use thiserror::Error;

use crate::refusal::truncate_chars;

const NO_USER_CUSTOMIZATIONS_FLAG: &str = "--no-user-customizations";
const LEGACY_ERA_LABEL: &str = "pre-install-and-discover (force-loaded)";

/// Two runs cannot be diffed at all — refused rather than warned about.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct IncomparableRunsError(pub String);

fn has_custom(run: &RunMeta) -> bool {
    run.user_customizations && !matches!(run.loaded_user_customizations.as_deref(), Some([]))
}

fn judge_label(meta: &RunMeta) -> String {
    let eff = match meta.judge_effort.as_deref() {
        Some(e) if !e.is_empty() => format!("@{e}"),
        _ => String::new(),
    };
    let tail = match meta.judge_model.as_deref() {
        Some(m) if !m.is_empty() => format!(":{m}{eff}"),
        _ => format!("{eff} (default model)"),
    };
    let backend = meta.judge_backend.as_deref().unwrap_or("None");
    format!("{backend}{tail}")
}

fn format_py_str(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{}\"", s.replace('\\', "\\\\"))
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

fn format_py_list(items: &[String]) -> String {
    if items.is_empty() {
        return "['(none)']".to_string();
    }
    let inner = items
        .iter()
        .map(|s| format_py_str(s))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

/// Compute `(delta, regression)` for a pair of optional task scores in `[0.0, 1.0]`.
pub fn compare_optional_scores(a_score: Option<f64>, b_score: Option<f64>) -> (Option<f64>, bool) {
    let delta = match (a_score, b_score) {
        (Some(a_val), Some(b_val)) => Some(b_val - a_val),
        _ => None,
    };
    let regression = delta.is_some_and(|d| d < 0.0);
    (delta, regression)
}

fn match_tasks(
    a_tasks: &[TaskResult],
    b_tasks: &[TaskResult],
) -> (Vec<TaskComparison>, Vec<String>, Vec<String>) {
    let mut a_by: IndexMap<&str, Vec<&TaskResult>> = IndexMap::new();
    let mut b_by: IndexMap<&str, Vec<&TaskResult>> = IndexMap::new();
    for task in a_tasks {
        a_by.entry(task.task_name.as_str()).or_default().push(task);
    }
    for task in b_tasks {
        b_by.entry(task.task_name.as_str()).or_default().push(task);
    }

    let mut matched = Vec::new();
    for (name, a_group) in &a_by {
        let b_group = b_by.get(name).map(Vec::as_slice).unwrap_or(&[]);
        for (a_task, b_task) in a_group.iter().zip(b_group.iter()) {
            let a_sc = a_task.score();
            let b_sc = b_task.score();
            let a_ac = a_task.activation_score();
            let b_ac = b_task.activation_score();
            let (delta, regression) = compare_optional_scores(a_sc, b_sc);
            let (act_delta, activation_regression) = compare_optional_scores(a_ac, b_ac);
            matched.push(TaskComparison {
                task_name: (*name).to_string(),
                a_score: a_sc,
                b_score: b_sc,
                delta,
                regression,
                a_outcomes: a_task.outcomes(),
                b_outcomes: b_task.outcomes(),
                a_activation: a_ac,
                b_activation: b_ac,
                activation_delta: act_delta,
                activation_regression,
            });
        }
    }

    let collect_unmatched = |left: &IndexMap<&str, Vec<&TaskResult>>,
                             right: &IndexMap<&str, Vec<&TaskResult>>| {
        let mut out = Vec::new();
        for (name, grp) in left {
            let right_len = right.get(name).map_or(0, Vec::len);
            for _ in right_len..grp.len() {
                out.push((*name).to_string());
            }
        }
        out
    };
    let unmatched_a = collect_unmatched(&a_by, &b_by);
    let unmatched_b = collect_unmatched(&b_by, &a_by);
    (matched, unmatched_a, unmatched_b)
}

fn ablation_matches(full: &[String], cut: &[String], removed: &[String]) -> bool {
    let full_set: BTreeSet<&str> = full.iter().map(String::as_str).collect();
    let cut_set: BTreeSet<&str> = cut.iter().map(String::as_str).collect();
    let rem_set: BTreeSet<&str> = removed.iter().map(String::as_str).collect();
    if !rem_set.is_subset(&full_set) {
        return false;
    }
    let expected_cut: BTreeSet<&str> = full_set.difference(&rem_set).copied().collect();
    cut_set == expected_cut
}

fn ablation_labels(
    a_run: &RunMeta,
    a_nb: &[String],
    b_run: &RunMeta,
    b_nb: &[String],
) -> Option<(String, String)> {
    let a_has = !a_run.ablated.is_empty();
    let b_has = !b_run.ablated.is_empty();
    if a_has == b_has {
        return None;
    }
    let ((cut_run, cut_nb), (full_run, full_nb)) = if a_has {
        ((a_run, a_nb), (b_run, b_nb))
    } else {
        ((b_run, b_nb), (a_run, a_nb))
    };

    if !ablation_matches(full_nb, cut_nb, &cut_run.ablated_skills()) {
        return None;
    }
    if let (Some(cut_mcp), Some(full_mcp)) = (&cut_run.mcp_servers, &full_run.mcp_servers) {
        if !ablation_matches(full_mcp, cut_mcp, &cut_run.ablated_servers()) {
            return None;
        }
    }

    let bare = cut_nb.is_empty()
        && matches!(cut_run.mcp_servers.as_deref(), Some([]))
        && !has_custom(cut_run);
    let mut sorted_ablated = cut_run.ablated.clone();
    sorted_ablated.sort();
    let subject = sorted_ablated.join(", ");
    let cut_lbl = if bare {
        "without any skills or servers".to_string()
    } else {
        format!("without {subject}")
    };
    let full_lbl = format!("with {subject}");

    if a_has {
        Some((cut_lbl, full_lbl))
    } else {
        Some((full_lbl, cut_lbl))
    }
}

/// Diff two saved runs (A vs B), matching tasks by `task_name`.
pub fn diff_runs(a: &RunResults, b: &RunResults) -> Result<RunComparison, IncomparableRunsError> {
    let (a_run, b_run) = (&a.run, &b.run);
    if a_run.era != b_run.era {
        fn era_text(era: Option<&str>) -> &str {
            match era {
                Some(s) if !s.is_empty() => s,
                _ => LEGACY_ERA_LABEL,
            }
        }
        let msg = format!(
            "Runs were produced under different loading disciplines:\n  A: {}\n  B: {}\n\nRe-run the older side to compare.",
            era_text(a_run.era.as_deref()),
            era_text(b_run.era.as_deref()),
        );
        return Err(IncomparableRunsError(msg));
    }

    let a_skills: Vec<String> = a
        .skill_snapshots
        .iter()
        .filter(|snap| !snap.name.is_empty())
        .map(|snap| snap.name.clone())
        .collect();
    let b_skills: Vec<String> = b
        .skill_snapshots
        .iter()
        .filter(|snap| !snap.name.is_empty())
        .map(|snap| snap.name.clone())
        .collect();
    let mut a_nb = a_skills.clone();
    a_nb.sort();
    let mut b_nb = b_skills.clone();
    b_nb.sort();

    let (matched, unmatched_a, unmatched_b) = match_tasks(&a.task_results, &b.task_results);
    let (a_usage, b_usage) = (a.usage(), b.usage());

    let a_names = a_run.loaded_user_customizations.as_deref();
    let b_names = b_run.loaded_user_customizations.as_deref();
    let custom_warn: Option<String> = if a_run.user_customizations != b_run.user_customizations {
        let (side, other) = if a_run.user_customizations {
            ("A", "B")
        } else {
            ("B", "A")
        };
        Some(format!(
            "only {side} loaded user customizations — re-run {side} with {NO_USER_CUSTOMIZATIONS_FLAG} to match {other}"
        ))
    } else if a_run.user_customizations {
        match (a_names, b_names) {
            (Some(a_list), Some(b_list)) => {
                let a_set: BTreeSet<&str> = a_list.iter().map(String::as_str).collect();
                let b_set: BTreeSet<&str> = b_list.iter().map(String::as_str).collect();
                if a_set != b_set {
                    Some(format!(
                        "different user customizations: {} vs {} — re-run both with {NO_USER_CUSTOMIZATIONS_FLAG} for a portable comparison",
                        format_py_list(a_list),
                        format_py_list(b_list),
                    ))
                } else {
                    None
                }
            }
            _ => None,
        }
    } else {
        None
    };

    let cross_warn: Option<String> = if a_run.backend != b_run.backend
        && (has_custom(a_run) || has_custom(b_run))
    {
        Some(format!(
                "different backends ({} vs {}) with user customizations — re-run both with {NO_USER_CUSTOMIZATIONS_FLAG} for a harness comparison",
                a_run.backend, b_run.backend
            ))
    } else {
        None
    };

    let spec_mismatch = a_run.spec != b_run.spec;
    let k_mismatch = a_run.k != b_run.k;
    let labels = if custom_warn.is_some() {
        None
    } else {
        ablation_labels(a_run, &a_nb, b_run, &b_nb)
    };
    let (a_label, b_label) = match labels {
        Some((al, bl)) => (Some(al), Some(bl)),
        None => (None, None),
    };
    let nb_mismatch = a_label.is_none() && a_nb != b_nb;

    let (a_mcp, b_mcp) = (a_run.mcp_servers.as_deref(), b_run.mcp_servers.as_deref());
    let mcp_mismatch = match (a_label.is_none(), a_mcp, b_mcp) {
        (true, Some(am), Some(bm)) => {
            let a_set: BTreeSet<&str> = am.iter().map(String::as_str).collect();
            let b_set: BTreeSet<&str> = bm.iter().map(String::as_str).collect();
            a_set != b_set
        }
        _ => false,
    };

    let mut stopped = Vec::new();
    if a_run.interrupted {
        stopped.push("A");
    }
    if b_run.interrupted {
        stopped.push("B");
    }

    let mut b_by: BTreeMap<&str, &SkillSnapshot> = BTreeMap::new();
    for snap in &b.skill_snapshots {
        if !snap.name.is_empty() {
            b_by.insert(snap.name.as_str(), snap);
        }
    }
    let mut skill_drift = Vec::new();
    for left in &a.skill_snapshots {
        if left.name.is_empty() {
            continue;
        }
        let Some(right) = b_by.get(left.name.as_str()) else {
            continue;
        };
        let a_dig = left.content_digest();
        let b_dig = right.content_digest();
        if (left.files.is_empty() && right.files.is_empty()) || a_dig == b_dig {
            continue;
        }
        let kind = if left.source_kind == "git" || right.source_kind == "git" {
            "git"
        } else {
            "path"
        };
        let a_src = left
            .git_sha
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&a_dig);
        let b_src = right
            .git_sha
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&b_dig);
        skill_drift.push(SkillDriftRecord {
            name: left.name.clone(),
            source_kind: kind.to_string(),
            a_ref: truncate_chars(a_src, 7).to_string(),
            b_ref: truncate_chars(b_src, 7).to_string(),
        });
    }

    let mut unknown_model_sides = Vec::new();
    if a_run.model.as_deref().is_none_or(str::is_empty) {
        unknown_model_sides.push("A");
    }
    if b_run.model.as_deref().is_none_or(str::is_empty) {
        unknown_model_sides.push("B");
    }
    let unknown_model = !unknown_model_sides.is_empty();

    let judged = a_usage.judged_attempts > 0 && b_usage.judged_attempts > 0;
    let judge_warn: Option<String> = if judged
        && a_run.judge_backend.is_some()
        && b_run.judge_backend.is_some()
    {
        let a_judge = judge_label(a_run);
        let b_judge = judge_label(b_run);
        if a_judge != b_judge {
            Some(format!(
                    "different judges: {a_judge} vs {b_judge} — re-run with the same --judge-model for a like-for-like comparison"
                ))
        } else {
            None
        }
    } else {
        None
    };

    let mut warnings = Vec::new();
    if spec_mismatch {
        warnings.push(format!(
            "comparing different specs: {} vs {}",
            a_run.spec, b_run.spec
        ));
    }
    if k_mismatch {
        warnings.push(format!(
            "A ran k={}, B ran k={} — success rates still compare; pass@k and pass^k don't",
            a_run.k, b_run.k
        ));
    }
    if !stopped.is_empty() {
        warnings.push(format!(
            "{} stopped before every attempt ran — shallower sample",
            stopped.join(" and ")
        ));
    }
    if nb_mismatch {
        warnings.push(format!(
            "different skill neighbourhoods: {} vs {}",
            format_py_list(&a_nb),
            format_py_list(&b_nb),
        ));
    }
    if mcp_mismatch {
        warnings.push(format!(
            "different MCP servers configured: {} vs {}",
            format_py_list(a_mcp.unwrap_or(&[])),
            format_py_list(b_mcp.unwrap_or(&[])),
        ));
    }
    if let Some(active) = cross_warn.as_ref().or(custom_warn.as_ref()) {
        warnings.push(active.clone());
    }
    // Warn on drifted git sources only (docs/adr/0017).
    for rec in &skill_drift {
        if rec.source_kind == "git" {
            warnings.push(rec.message());
        }
    }
    if let Some(ref warn) = judge_warn {
        warnings.push(warn.clone());
    }
    if unknown_model {
        let reason = if a_run.backend == b_run.backend {
            "the two runs may have used different models"
        } else {
            "unknown which model produced the scores"
        };
        warnings.push(format!(
            "{} did not record a model — {reason}",
            unknown_model_sides.join(" and ")
        ));
    }

    Ok(RunComparison {
        a: a_run.clone(),
        b: b_run.clone(),
        a_label,
        b_label,
        a_skills,
        b_skills,
        matched,
        unmatched_a,
        unmatched_b,
        k_mismatch,
        spec_mismatch,
        neighbourhood_mismatch: nb_mismatch,
        mcp_mismatch,
        user_customizations_mismatch: custom_warn.is_some(),
        cross_backend_user_customizations: cross_warn.is_some(),
        judge_mismatch: judge_warn.is_some(),
        unknown_model,
        skill_drift,
        warnings,
        a_usage,
        b_usage,
    })
}
