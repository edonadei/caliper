use std::collections::{BTreeMap, BTreeSet};

use caliper_core::{
    AggregateScore, AttemptRecord, FileSnapshot, Outcome, RunComparison, RunMeta, RunResults,
    SkillSnapshot, TaskResult,
};
use caliper_domain::diff_runs;
use chrono::{TimeZone, Utc};
use indexmap::IndexMap;
use proptest::prelude::*;
use proptest::sample::select;

const NAMES: &[&str] = &["alpha", "beta", "gamma", "delta"];

type AttemptInput = (Outcome, Option<f64>);
type TaskInput = (String, Vec<AttemptInput>);

fn outcome_strategy() -> impl Strategy<Value = Outcome> {
    select(Outcome::ALL.to_vec())
}

fn tool_secs_strategy() -> impl Strategy<Value = Option<f64>> {
    prop_oneof![
        Just(None),
        (0u32..=100_000u32).prop_map(|n| Some(n as f64 / 10.0)),
    ]
}

fn attempts_strategy() -> impl Strategy<Value = Vec<AttemptInput>> {
    prop::collection::vec((outcome_strategy(), tool_secs_strategy()), 1..=5)
}

fn tasks_strategy() -> impl Strategy<Value = Vec<TaskInput>> {
    let name = select(NAMES.iter().map(|s| (*s).to_string()).collect::<Vec<_>>());
    prop::collection::vec((name, attempts_strategy()), 0..=6)
}

fn unique_tasks_strategy() -> impl Strategy<Value = Vec<TaskInput>> {
    prop::collection::vec((0usize..NAMES.len(), attempts_strategy()), 0..=NAMES.len()).prop_map(
        |items| {
            let mut seen = BTreeSet::new();
            let mut out = Vec::new();
            for (idx, atts) in items {
                if seen.insert(idx) {
                    out.push((NAMES[idx].to_string(), atts));
                }
            }
            out
        },
    )
}

fn snapshots_strategy() -> impl Strategy<Value = Vec<(String, String, String)>> {
    let kind = prop_oneof![Just("path".to_string()), Just("git".to_string())];
    let hash = prop_oneof![
        Just("h1".to_string()),
        Just("h2".to_string()),
        Just("h3".to_string()),
    ];
    prop::collection::vec((0usize..NAMES.len(), kind, hash), 0..=4).prop_map(|items| {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (idx, k, h) in items {
            if seen.insert(idx) {
                out.push((NAMES[idx].to_string(), k, h));
            }
        }
        out
    })
}

fn build_run(
    task_specs: &[TaskInput],
    snapshot_specs: &[(String, String, String)],
    ablated: &[String],
) -> RunResults {
    let task_results: Vec<TaskResult> = task_specs
        .iter()
        .enumerate()
        .map(|(i, (name, attempts))| TaskResult {
            task_id: format!("task-{i:03}"),
            task_name: name.clone(),
            attempts: attempts
                .iter()
                .enumerate()
                .map(|(n, &(outcome, tool_seconds))| AttemptRecord {
                    attempt: n + 1,
                    output: String::new(),
                    duration_seconds: 1.0,
                    outcome,
                    hook_failures: vec![],
                    usage: None,
                    transcript: None,
                    cheat_evidence: vec![],
                    activated: None,
                    activation_passed: None,
                    builtin_activated: None,
                    assert_passed: None,
                    assert_evidence: None,
                    autorater_passed: None,
                    autorater_reasoning: None,
                    autorater_script: None,
                    judge_seconds: None,
                    tool_seconds,
                    retries: 0,
                })
                .collect(),
            activation_expected: None,
            expect: None,
            prompt: None,
        })
        .collect();
    let aggregate = AggregateScore::from_task_results(&task_results, 5, None);
    let skill_snapshots = snapshot_specs
        .iter()
        .map(|(name, kind, digest)| {
            let mut files = IndexMap::new();
            files.insert(
                "SKILL.md".to_string(),
                FileSnapshot {
                    content: None,
                    hash: digest.clone(),
                },
            );
            SkillSnapshot {
                name: name.clone(),
                path: format!("/skills/{name}/SKILL.md"),
                source_kind: kind.clone(),
                git_repo: None,
                git_sha: None,
                files,
            }
        })
        .collect();
    RunResults {
        run: RunMeta {
            spec: "demo".to_string(),
            timestamp: Utc.with_ymd_and_hms(2026, 7, 1, 12, 0, 0).unwrap(),
            k: 5,
            backend: "claude-code".to_string(),
            model: None,
            effort: None,
            effort_source: None,
            era: None,
            ablated: ablated.to_vec(),
            mcp_servers: None,
            user_customizations: false,
            loaded_user_customizations: None,
            judge_backend: None,
            judge_model: None,
            judge_effort: None,
            judge_prompt_version: None,
            cli_version: None,
            judge_cli_version: None,
            interrupted: false,
            hook_failures: vec![],
        },
        skill_snapshots,
        task_results,
        aggregate,
    }
}

fn deltas_map(comp: &RunComparison) -> BTreeMap<String, Vec<Option<f64>>> {
    let mut out: BTreeMap<String, Vec<Option<f64>>> = BTreeMap::new();
    for tc in &comp.matched {
        out.entry(tc.task_name.clone()).or_default().push(tc.delta);
    }
    out
}

fn skill_set_strategy() -> impl Strategy<Value = BTreeSet<String>> {
    prop::collection::btree_set(
        select(NAMES.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()),
        0..=NAMES.len(),
    )
}

fn ablation_sides_strategy(
) -> impl Strategy<Value = (BTreeSet<String>, BTreeSet<String>, BTreeSet<String>)> {
    (
        skill_set_strategy(),
        skill_set_strategy().prop_filter("non-empty", |s| !s.is_empty()),
        any::<bool>(),
        skill_set_strategy(),
    )
        .prop_map(|(full, removed, exact, alt_cut)| {
            let cut = if exact {
                full.difference(&removed).cloned().collect()
            } else {
                alt_cut
            };
            (full, removed, cut)
        })
}

fn installed_snaps(names: &BTreeSet<String>) -> Vec<(String, String, String)> {
    names
        .iter()
        .map(|n| (n.clone(), "path".to_string(), "h1".to_string()))
        .collect()
}

proptest! {
    #[test]
    fn swapping_the_sides_negates_every_delta(
        a_tasks in tasks_strategy(),
        b_tasks in tasks_strategy(),
    ) {
        let forward = diff_runs(&build_run(&a_tasks, &[], &[]), &build_run(&b_tasks, &[], &[])).unwrap();
        let backward = diff_runs(&build_run(&b_tasks, &[], &[]), &build_run(&a_tasks, &[], &[])).unwrap();

        prop_assert!((backward.aggregate_delta() + forward.aggregate_delta()).abs() < 1e-12);
        let fd = deltas_map(&forward);
        let bd = deltas_map(&backward);
        prop_assert_eq!(fd.keys().collect::<Vec<_>>(), bd.keys().collect::<Vec<_>>());
        for (name, f_list) in &fd {
            let b_list = &bd[name];
            prop_assert_eq!(f_list.len(), b_list.len());
            for (fv, bv) in f_list.iter().zip(b_list.iter()) {
                match (fv, bv) {
                    (None, None) => {}
                    (Some(x), Some(y)) => prop_assert!((x + y).abs() < 1e-12),
                    _ => prop_assert!(false, "mismatched None/Some"),
                }
            }
        }
        match (forward.tool_delta(), backward.tool_delta()) {
            (None, None) => {}
            (Some(x), Some(y)) => prop_assert!((x + y).abs() < 1e-9),
            _ => prop_assert!(false, "mismatched tool_delta"),
        }
    }

    #[test]
    fn tool_delta_never_flips_has_regression(
        a_tasks in tasks_strategy(),
        b_tasks in tasks_strategy(),
    ) {
        let strip = |xs: &[TaskInput]| -> Vec<TaskInput> {
            xs.iter()
                .map(|(n, row)| (n.clone(), row.iter().map(|&(o, _)| (o, None)).collect()))
                .collect()
        };
        let c1 = diff_runs(&build_run(&a_tasks, &[], &[]), &build_run(&b_tasks, &[], &[])).unwrap();
        let c2 = diff_runs(&build_run(&strip(&a_tasks), &[], &[]), &build_run(&strip(&b_tasks), &[], &[])).unwrap();
        prop_assert_eq!(c1.has_regression(), c2.has_regression());
        prop_assert_eq!(c1.regressions(), c2.regressions());

        let heavier: Vec<TaskInput> = a_tasks
            .iter()
            .map(|(n, row)| {
                (
                    n.clone(),
                    row.iter()
                        .map(|&(o, ts)| (o, Some(ts.unwrap_or(0.0) + 50.0)))
                        .collect(),
                )
            })
            .collect();
        let same = diff_runs(&build_run(&a_tasks, &[], &[]), &build_run(&heavier, &[], &[])).unwrap();
        prop_assert!(!same.has_regression());
    }

    #[test]
    fn a_regression_one_way_is_never_one_the_other(
        a_tasks in unique_tasks_strategy(),
        b_tasks in unique_tasks_strategy(),
    ) {
        let forward = diff_runs(&build_run(&a_tasks, &[], &[]), &build_run(&b_tasks, &[], &[])).unwrap();
        let backward = diff_runs(&build_run(&b_tasks, &[], &[]), &build_run(&a_tasks, &[], &[])).unwrap();
        let f_set: BTreeSet<String> = forward.regressions().into_iter().collect();
        let b_set: BTreeSet<String> = backward.regressions().into_iter().collect();
        prop_assert!(f_set.is_disjoint(&b_set));
    }

    #[test]
    fn swapping_the_sides_mirrors_unmatched_tasks(
        a_tasks in tasks_strategy(),
        b_tasks in tasks_strategy(),
    ) {
        let forward = diff_runs(&build_run(&a_tasks, &[], &[]), &build_run(&b_tasks, &[], &[])).unwrap();
        let backward = diff_runs(&build_run(&b_tasks, &[], &[]), &build_run(&a_tasks, &[], &[])).unwrap();
        prop_assert_eq!(forward.unmatched_a, backward.unmatched_b);
        prop_assert_eq!(forward.unmatched_b, backward.unmatched_a);
    }

    #[test]
    fn swapping_the_sides_swaps_each_drift_record(
        a_skills in snapshots_strategy(),
        b_skills in snapshots_strategy(),
    ) {
        let forward = diff_runs(&build_run(&[], &a_skills, &[]), &build_run(&[], &b_skills, &[])).unwrap().skill_drift;
        let backward = diff_runs(&build_run(&[], &b_skills, &[]), &build_run(&[], &a_skills, &[])).unwrap().skill_drift;
        let f_map: BTreeMap<_, _> = forward
            .into_iter()
            .map(|r| (r.name, (r.source_kind, r.a_ref, r.b_ref)))
            .collect();
        let b_map: BTreeMap<_, _> = backward
            .into_iter()
            .map(|r| (r.name, (r.source_kind, r.b_ref, r.a_ref)))
            .collect();
        prop_assert_eq!(f_map, b_map);
    }

    #[test]
    fn reordering_b_changes_nothing(
        a_tasks in unique_tasks_strategy(),
        b_tasks in unique_tasks_strategy(),
        rotate in 0usize..10,
    ) {
        let mut shuffled = b_tasks.clone();
        if !shuffled.is_empty() {
            let k = rotate % shuffled.len();
            shuffled.rotate_left(k);
        }
        let original = diff_runs(&build_run(&a_tasks, &[], &[]), &build_run(&b_tasks, &[], &[])).unwrap();
        let reordered = diff_runs(&build_run(&a_tasks, &[], &[]), &build_run(&shuffled, &[], &[])).unwrap();

        prop_assert_eq!(deltas_map(&reordered), deltas_map(&original));
        prop_assert!((reordered.aggregate_delta() - original.aggregate_delta()).abs() < 1e-12);
        let mut orig_ub = original.unmatched_b.clone();
        let mut reord_ub = reordered.unmatched_b.clone();
        orig_ub.sort();
        reord_ub.sort();
        prop_assert_eq!(reord_ub, orig_ub);
        match (original.tool_delta(), reordered.tool_delta()) {
            (None, None) => {}
            (Some(d0), Some(d1)) => {
                let tol = 1e-12 * original.a_usage.tool_seconds.max(original.b_usage.tool_seconds).max(1.0);
                prop_assert!((d1 - d0).abs() <= tol);
            }
            _ => prop_assert!(false, "mismatched tool_delta"),
        }
    }

    #[test]
    fn ablation_pair_is_exact_difference_and_swapping_swaps_labels(
        (full, removed, cut) in ablation_sides_strategy(),
        cut_first in any::<bool>(),
    ) {
        let removed_vec: Vec<String> = removed.iter().cloned().collect();
        let full_run = build_run(&[], &installed_snaps(&full), &[]);
        let cut_run = build_run(&[], &installed_snaps(&cut), &removed_vec);
        let (a, b) = if cut_first { (&cut_run, &full_run) } else { (&full_run, &cut_run) };
        let comp = diff_runs(a, b).unwrap();
        let full_label = if cut_first { &comp.b_label } else { &comp.a_label };

        let expected_cut: BTreeSet<String> = full.difference(&removed).cloned().collect();
        if removed.is_subset(&full) && cut == expected_cut {
            let expected = format!("with {}", removed_vec.join(", "));
            prop_assert_eq!(full_label.as_deref(), Some(expected.as_str()));
        } else {
            prop_assert_eq!((&comp.a_label, &comp.b_label), (&None, &None));
        }

        let fwd = diff_runs(&cut_run, &full_run).unwrap();
        let bwd = diff_runs(&full_run, &cut_run).unwrap();
        prop_assert_eq!((fwd.a_label, fwd.b_label), (bwd.b_label, bwd.a_label));
    }
}
