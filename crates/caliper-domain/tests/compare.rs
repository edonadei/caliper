use caliper_core::{
    AggregateScore, AttemptRecord, FileSnapshot, Outcome, PooledCount, RunMeta, RunResults,
    SkillSnapshot, TaskResult, ERA_INSTALL_AND_DISCOVER,
};
use caliper_domain::{diff_runs, IncomparableRunsError};
use chrono::{TimeZone, Utc};
use indexmap::IndexMap;

const P: Outcome = Outcome::Pass;
const F: Outcome = Outcome::TaskFail;
const INF: Outcome = Outcome::InfraError;

fn attempt(i: usize, outcome: Outcome) -> AttemptRecord {
    AttemptRecord {
        attempt: i,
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
        tool_seconds: None,
        retries: 0,
    }
}

fn task(name: &str, outcomes: &[Outcome], task_id: &str) -> TaskResult {
    TaskResult {
        task_id: task_id.to_string(),
        task_name: name.to_string(),
        attempts: outcomes
            .iter()
            .enumerate()
            .map(|(i, &o)| attempt(i + 1, o))
            .collect(),
        activation_expected: None,
        expect: None,
        prompt: None,
    }
}

fn meta(spec: &str, k: usize) -> RunMeta {
    RunMeta {
        spec: spec.to_string(),
        timestamp: Utc.with_ymd_and_hms(2026, 7, 1, 12, 0, 0).unwrap(),
        k,
        backend: "claude-code".to_string(),
        model: Some("claude-opus-5-5".to_string()),
        effort: None,
        effort_source: None,
        era: Some(ERA_INSTALL_AND_DISCOVER.to_string()),
        ablated: vec![],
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
    }
}

fn run(tasks: Vec<TaskResult>, spec: &str, k: usize) -> RunResults {
    let aggregate = AggregateScore::from_task_results(&tasks, k, None);
    RunResults {
        run: meta(spec, k),
        skill_snapshots: vec![SkillSnapshot {
            name: String::new(),
            path: "/fake/SKILL.md".to_string(),
            source_kind: "path".to_string(),
            git_repo: None,
            git_sha: None,
            files: IndexMap::new(),
        }],
        task_results: tasks,
        aggregate,
    }
}

fn snapshot(name: &str, body: &str, source_kind: &str, git_sha: Option<&str>) -> SkillSnapshot {
    let mut files = IndexMap::new();
    files.insert(
        "SKILL.md".to_string(),
        FileSnapshot {
            content: Some(body.to_string()),
            hash: format!("sha256:{body}"),
        },
    );
    SkillSnapshot {
        name: name.to_string(),
        path: format!("/x/{name}/SKILL.md"),
        source_kind: source_kind.to_string(),
        git_repo: None,
        git_sha: git_sha.map(str::to_string),
        files,
    }
}

// --------------------------------------------------------------------------
// Core diff_runs behavior (test_compare.py)
// --------------------------------------------------------------------------

#[test]
fn identical_runs_have_zero_deltas_and_no_regression() {
    let mk = || {
        run(
            vec![
                task("alpha", &[P, P, F, P, F], "task-001"),
                task("beta", &[P, P, P, P, P], "task-002"),
            ],
            "demo",
            5,
        )
    };
    let comp = diff_runs(&mk(), &mk()).unwrap();
    assert!(!comp.has_regression());
    assert_eq!(comp.matched.len(), 2);
    assert_eq!(comp.matched[0].task_name, "alpha");
    assert_eq!(comp.matched[0].a_score, Some(0.6));
    assert_eq!(comp.matched[0].b_score, Some(0.6));
    assert_eq!(comp.matched[0].delta, Some(0.0));
    assert!(!comp.matched[0].regression);
    assert_eq!(comp.aggregate_delta(), 0.0);
    assert!(comp.unmatched_a.is_empty());
    assert!(comp.unmatched_b.is_empty());
    assert!(comp.warnings.is_empty());
}

#[test]
fn single_task_regression_flags_only_that_task() {
    let a = run(
        vec![
            task("alpha", &[P, P, P, P, P], "task-001"),
            task("beta", &[P, P, P, P, F], "task-002"),
        ],
        "demo",
        5,
    );
    let b = run(
        vec![
            task("alpha", &[P, P, P, P, P], "task-001"),
            task("beta", &[P, F, F, F, F], "task-002"),
        ],
        "demo",
        5,
    );
    let comp = diff_runs(&a, &b).unwrap();
    assert!(comp.has_regression());
    assert_eq!(comp.regressions(), vec!["beta"]);
    assert!((comp.matched[1].delta.unwrap() - (-0.6)).abs() < 1e-12);
    assert!((comp.aggregate_delta() - (-0.3)).abs() < 1e-12);
}

#[test]
fn matching_by_name_not_id_and_duplicate_names_positionally() {
    let a = run(
        vec![
            task("alpha", &[P, P, P, P, P], "task-001"),
            task("beta", &[F, F, F, F, F], "task-002"),
            task("alpha", &[F, F, F, F, F], "task-003"),
        ],
        "demo",
        5,
    );
    let b = run(
        vec![
            task("beta", &[F, F, F, F, F], "task-001"),
            task("alpha", &[P, P, P, P, P], "task-002"),
        ],
        "demo",
        5,
    );
    let comp = diff_runs(&a, &b).unwrap();
    let names: Vec<&str> = comp.matched.iter().map(|t| t.task_name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "beta"]);
    assert_eq!(comp.matched[0].delta, Some(0.0));
    assert_eq!(comp.matched[1].delta, Some(0.0));
    assert_eq!(comp.unmatched_a, vec!["alpha"]);
    assert!(comp.unmatched_b.is_empty());
}

#[test]
fn infra_noise_unmeasured_probes_and_pooling() {
    let a = run(
        vec![
            task("alpha", &[P, P, F, INF, P], "task-001"),
            task("beta", &[P, P, P, P, P], "task-002"),
            task("probe", &[Outcome::NotChecked; 5], "task-003"),
        ],
        "demo",
        5,
    );
    let b = run(
        vec![
            task("alpha", &[P, F, F, F, F], "task-001"),
            task("beta", &[INF; 5], "task-002"),
            task("probe", &[Outcome::NotChecked; 5], "task-003"),
        ],
        "demo",
        5,
    );
    let comp = diff_runs(&a, &b).unwrap();
    assert_eq!(comp.unmeasured(), vec!["beta"]);
    assert_eq!(
        comp.a_pooled(),
        PooledCount {
            successes: 3,
            usable: 4,
            tasks: 1
        }
    );
    assert_eq!(
        comp.b_pooled(),
        PooledCount {
            successes: 1,
            usable: 5,
            tasks: 1
        }
    );
}

#[test]
fn era_mismatch_raises_incomparable_runs_error() {
    let mut a = run(vec![task("alpha", &[P], "task-001")], "demo", 1);
    let b = run(vec![task("alpha", &[P], "task-001")], "demo", 1);
    a.run.era = None;

    let err: IncomparableRunsError = diff_runs(&a, &b).unwrap_err();
    assert_eq!(
        err.0,
        "Runs were produced under different loading disciplines:\n  A: pre-install-and-discover (force-loaded)\n  B: install-and-discover\n\nRe-run the older side to compare."
    );
}

#[test]
fn spec_k_and_interrupted_warnings() {
    let mut a = run(vec![task("alpha", &[P; 5], "task-001")], "full", 5);
    let mut b = run(vec![task("alpha", &[P; 3], "task-001")], "short", 3);
    a.run.interrupted = true;
    b.run.interrupted = true;

    let comp = diff_runs(&a, &b).unwrap();
    assert!(comp.spec_mismatch);
    assert!(comp.k_mismatch);
    assert_eq!(
        comp.warnings,
        vec![
            "comparing different specs: full vs short",
            "A ran k=5, B ran k=3 — success rates still compare; pass@k and pass^k don't",
            "A and B stopped before every attempt ran — shallower sample",
        ]
    );
}

// --------------------------------------------------------------------------
// Judge mismatch warnings
// --------------------------------------------------------------------------

fn judged_run(
    backend: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    graded: bool,
) -> RunResults {
    let mut r = run(vec![task("alpha", &[P, P], "task-001")], "demo", 2);
    r.run.judge_backend = backend.map(str::to_string);
    r.run.judge_model = model.map(str::to_string);
    r.run.judge_effort = effort.map(str::to_string);
    for att in &mut r.task_results[0].attempts {
        att.judge_seconds = graded.then_some(1.0);
    }
    r
}

#[test]
fn judge_mismatch_cases() {
    let a = judged_run(Some("claude-code"), Some("claude-opus-5-5"), None, true);
    let b = judged_run(Some("claude-code"), Some("claude-sonnet-5"), None, true);
    let comp = diff_runs(&a, &b).unwrap();
    assert!(comp.judge_mismatch);
    assert!(comp.warnings[0].contains("claude-code:claude-opus-5-5 vs claude-code:claude-sonnet-5"));

    let def_a = judged_run(Some("codex"), None, None, true);
    let def_b = judged_run(Some("pi"), None, None, true);
    let comp_def = diff_runs(&def_a, &def_b).unwrap();
    assert!(comp_def.judge_mismatch);
    assert!(comp_def.warnings[0].contains("codex (default model) vs pi (default model)"));

    let eff_a = judged_run(Some("codex"), Some("gpt-5-codex"), Some("low"), true);
    let eff_b = judged_run(Some("codex"), Some("gpt-5-codex"), Some("high"), true);
    let comp_eff = diff_runs(&eff_a, &eff_b).unwrap();
    assert!(comp_eff.judge_mismatch);
    assert!(comp_eff.warnings[0].contains("codex:gpt-5-codex@low vs codex:gpt-5-codex@high"));

    let ungraded = judged_run(Some("claude-code"), Some("claude-opus-5-5"), None, false);
    assert!(!diff_runs(&ungraded, &eff_b).unwrap().judge_mismatch);
}

// --------------------------------------------------------------------------
// Ablation recognition (test_ablation.py)
// --------------------------------------------------------------------------

fn ablated_run(skills: &[&str], ablated: &[&str], mcp_servers: Option<&[&str]>) -> RunResults {
    let mut r = run(vec![task("shared", &[P], "task-001")], "demo", 3);
    r.run.ablated = ablated.iter().map(|s| (*s).to_string()).collect();
    r.run.mcp_servers = mcp_servers.map(|ms| ms.iter().map(|s| (*s).to_string()).collect());
    r.skill_snapshots = skills
        .iter()
        .map(|n| SkillSnapshot {
            name: (*n).to_string(),
            path: format!("/x/{n}/SKILL.md"),
            source_kind: "path".to_string(),
            git_repo: None,
            git_sha: None,
            files: IndexMap::new(),
        })
        .collect();
    r
}

#[test]
fn ablation_pairing_bare_agent_servers_and_rejections() {
    // Skill ablation pair
    let a = ablated_run(&["keeper"], &["subject"], Some(&[]));
    let b = ablated_run(&["keeper", "subject"], &[], Some(&[]));
    let comp = diff_runs(&a, &b).unwrap();
    assert!(!comp.neighbourhood_mismatch);
    assert!(comp.warnings.is_empty());
    assert_eq!(comp.a_label.as_deref(), Some("without subject"));
    assert_eq!(comp.b_label.as_deref(), Some("with subject"));

    // Reversed order
    let rev = diff_runs(&b, &a).unwrap();
    assert_eq!(rev.a_label.as_deref(), Some("with subject"));
    assert_eq!(rev.b_label.as_deref(), Some("without subject"));

    // Bare agent label when no skills, empty mcp_servers, no user customizations
    let bare_a = ablated_run(&[], &["subject", "keeper"], Some(&[]));
    let bare_comp = diff_runs(&bare_a, &b).unwrap();
    assert_eq!(
        bare_comp.a_label.as_deref(),
        Some("without any skills or servers")
    );
    assert_eq!(bare_comp.b_label.as_deref(), Some("with keeper, subject"));

    // Server-only ablation
    let srv_a = ablated_run(&["keeper"], &["mcp:weather"], Some(&[]));
    let srv_b = ablated_run(&["keeper"], &[], Some(&["weather"]));
    let srv_comp = diff_runs(&srv_a, &srv_b).unwrap();
    assert!(!srv_comp.mcp_mismatch);
    assert!(srv_comp.warnings.is_empty());
    assert_eq!(srv_comp.a_label.as_deref(), Some("without mcp:weather"));
    assert_eq!(srv_comp.b_label.as_deref(), Some("with mcp:weather"));

    // Surviving server prevents bare label
    let surv_a = ablated_run(&[], &["subject"], Some(&["weather"]));
    let surv_b = ablated_run(&["subject"], &[], Some(&["weather"]));
    assert_eq!(
        diff_runs(&surv_a, &surv_b).unwrap().a_label.as_deref(),
        Some("without subject")
    );

    // Legacy mcp_servers = None prevents bare label, still pairs
    let legacy_cut = ablated_run(&[], &["subject"], None);
    let full_with_mcp = ablated_run(&["subject"], &[], Some(&[]));
    assert_eq!(
        diff_runs(&legacy_cut, &full_with_mcp)
            .unwrap()
            .a_label
            .as_deref(),
        Some("without subject")
    );

    // Inconsistent server marker (full never had it)
    let bad_a = ablated_run(&["keeper"], &["mcp:weather"], Some(&[]));
    let bad_b = ablated_run(&["keeper"], &[], Some(&[]));
    let bad_comp = diff_runs(&bad_a, &bad_b).unwrap();
    assert_eq!(bad_comp.a_label, None);
    assert_eq!(bad_comp.b_label, None);

    // Different recorded MCP servers warn
    let m_a = ablated_run(&["keeper"], &[], Some(&["weather"]));
    let m_b = ablated_run(&["keeper"], &[], Some(&[]));
    let m_comp = diff_runs(&m_a, &m_b).unwrap();
    assert!(m_comp.mcp_mismatch);
    assert_eq!(
        m_comp.warnings,
        vec!["different MCP servers configured: ['weather'] vs ['(none)']"]
    );

    // Server marker that the ablated side still ran with is not a pair
    let still_a = ablated_run(&["keeper"], &["mcp:weather"], Some(&["weather"]));
    let still_b = ablated_run(&["keeper"], &[], Some(&["weather"]));
    assert_eq!(diff_runs(&still_a, &still_b).unwrap().a_label, None);

    // Server difference between skill-ablated runs is not a pair
    let diff_srv_a = ablated_run(&["keeper"], &["subject"], Some(&["weather"]));
    let diff_srv_b = ablated_run(&["keeper", "subject"], &[], Some(&[]));
    assert_eq!(diff_runs(&diff_srv_a, &diff_srv_b).unwrap().a_label, None);

    // Legacy full run without recorded servers still pairs
    let leg_cut = ablated_run(&["keeper"], &["subject"], Some(&[]));
    let leg_full = ablated_run(&["keeper", "subject"], &[], None);
    let leg_comp = diff_runs(&leg_cut, &leg_full).unwrap();
    assert_eq!(leg_comp.a_label.as_deref(), Some("without subject"));
    assert_eq!(leg_comp.b_label.as_deref(), Some("with subject"));

    // Unrecorded MCP membership does not warn
    let unrec_a = ablated_run(&["keeper"], &[], Some(&["weather", "other"]));
    let unrec_b = ablated_run(&["keeper"], &[], None);
    let unrec_comp = diff_runs(&unrec_a, &unrec_b).unwrap();
    assert!(!unrec_comp.mcp_mismatch);
    assert!(unrec_comp.warnings.is_empty());

    // Two runs that ablated different skills still warn
    let both_a = ablated_run(&["keeper"], &["subject"], Some(&[]));
    let both_b = ablated_run(&["subject"], &["keeper"], Some(&[]));
    let both_comp = diff_runs(&both_a, &both_b).unwrap();
    assert!(both_comp.neighbourhood_mismatch);
    assert_eq!(both_comp.a_label, None);

    // Inconsistent skill ablation marker falls back to neighbourhood warning
    let inc_a = ablated_run(&["keeper"], &["subject"], Some(&[]));
    let inc_b = ablated_run(&["keeper", "subject", "rival"], &[], Some(&[]));
    let inc_comp = diff_runs(&inc_a, &inc_b).unwrap();
    assert!(inc_comp.neighbourhood_mismatch);
    assert_eq!(inc_comp.a_label, None);
}

// --------------------------------------------------------------------------
// User customizations & cross-backend (test_user_customizations.py)
// --------------------------------------------------------------------------

fn custom_run(
    loads: bool,
    loaded: Option<&[&str]>,
    skills: &[&str],
    ablated: &[&str],
    backend: &str,
) -> RunResults {
    let mut r = ablated_run(skills, ablated, Some(&[]));
    r.run.backend = backend.to_string();
    r.run.user_customizations = loads;
    r.run.loaded_user_customizations =
        loaded.map(|items| items.iter().map(|s| (*s).to_string()).collect());
    r
}

#[test]
fn user_customizations_warnings_cross_backend_and_ablation_gating() {
    // Flag mismatch
    let a = custom_run(false, None, &["subject", "keeper"], &[], "claude-code");
    let b = custom_run(
        true,
        Some(&["gmail"]),
        &["subject", "keeper"],
        &[],
        "claude-code",
    );
    let comp = diff_runs(&a, &b).unwrap();
    assert!(comp.user_customizations_mismatch);
    assert_eq!(
        comp.warnings,
        vec![
            "only B loaded user customizations — re-run B with --no-user-customizations to match A"
        ]
    );

    // Order-independent loaded sets do not warn
    let c1 = custom_run(
        true,
        Some(&["mcp:gmail", "settings:config.toml"]),
        &["subject"],
        &[],
        "claude-code",
    );
    let c2 = custom_run(
        true,
        Some(&["settings:config.toml", "mcp:gmail"]),
        &["subject"],
        &[],
        "claude-code",
    );
    assert!(!diff_runs(&c1, &c2).unwrap().user_customizations_mismatch);

    // Cross-backend warns once even when flag also mismatches
    let xb_a = custom_run(true, Some(&["gmail"]), &["subject"], &[], "claude-code");
    let xb_b = custom_run(false, None, &["subject"], &[], "codex");
    let xb_comp = diff_runs(&xb_a, &xb_b).unwrap();
    assert!(xb_comp.cross_backend_user_customizations);
    assert!(xb_comp.user_customizations_mismatch);
    let cust_warnings: Vec<&String> = xb_comp
        .warnings
        .iter()
        .filter(|w| w.contains("customizations"))
        .collect();
    assert_eq!(cust_warnings.len(), 1);
    assert!(cust_warnings[0].contains("different backends (claude-code vs codex)"));

    // Both empty loaded customizations across backends -> no warning
    let e_a = custom_run(true, Some(&[]), &["subject"], &[], "claude-code");
    let e_b = custom_run(true, Some(&[]), &["subject"], &[], "codex");
    assert!(
        !diff_runs(&e_a, &e_b)
            .unwrap()
            .cross_backend_user_customizations
    );

    // Bare agent claimed only when loaded is known empty ([]), not None or non-empty
    for (loaded, expected) in [
        (Some(&["gmail"][..]), "without subject"),
        (None, "without subject"),
        (Some(&[][..]), "without any skills or servers"),
    ] {
        let full = custom_run(true, loaded, &["subject"], &[], "claude-code");
        let cut = custom_run(true, loaded, &[], &["subject"], "claude-code");
        assert_eq!(
            diff_runs(&full, &cut).unwrap().b_label.as_deref(),
            Some(expected)
        );
    }

    // Customizations mismatch suppresses ablation pairing
    let full = custom_run(
        true,
        Some(&["gmail"]),
        &["subject", "keeper"],
        &[],
        "claude-code",
    );
    let cut = custom_run(
        true,
        Some(&["gmail", "drive"]),
        &["keeper"],
        &["subject"],
        "claude-code",
    );
    let cm_comp = diff_runs(&full, &cut).unwrap();
    assert_eq!(cm_comp.b_label, None);
    assert!(cm_comp.user_customizations_mismatch);
    assert!(cm_comp.warnings.iter().any(|w| {
        w == "different user customizations: ['gmail'] vs ['gmail', 'drive'] — re-run both with --no-user-customizations for a portable comparison"
    }));

    // Empty vs non-empty loaded customizations formats empty as ['(none)']
    let empty_loaded = custom_run(true, Some(&[]), &["subject"], &[], "claude-code");
    let non_empty_loaded = custom_run(true, Some(&["gmail"]), &["subject"], &[], "claude-code");
    let en_comp = diff_runs(&empty_loaded, &non_empty_loaded).unwrap();
    assert_eq!(
        en_comp.warnings,
        vec!["different user customizations: ['(none)'] vs ['gmail'] — re-run both with --no-user-customizations for a portable comparison"]
    );

    // Only A loaded user customizations
    let only_a = custom_run(true, Some(&["gmail"]), &["subject"], &[], "claude-code");
    let only_b = custom_run(false, None, &["subject"], &[], "claude-code");
    assert_eq!(
        diff_runs(&only_a, &only_b).unwrap().warnings,
        vec![
            "only A loaded user customizations — re-run A with --no-user-customizations to match B"
        ]
    );
}

#[test]
fn activation_regression_and_single_side_interrupted_warning() {
    let mut a = run(vec![task("alpha", &[P, P], "task-001")], "demo", 2);
    let mut b = run(vec![task("alpha", &[P, P], "task-001")], "demo", 2);
    a.run.interrupted = true;
    for att in &mut a.task_results[0].attempts {
        att.activated = Some(vec!["mine".to_string()]);
        att.activation_passed = Some(true);
    }
    b.task_results[0].attempts[0].activated = Some(vec!["mine".to_string()]);
    b.task_results[0].attempts[0].activation_passed = Some(true);
    b.task_results[0].attempts[1].activated = Some(vec![]);
    b.task_results[0].attempts[1].activation_passed = Some(false);

    let comp = diff_runs(&a, &b).unwrap();
    assert!(comp.has_activation_regression());
    assert_eq!(comp.activation_regressions(), vec!["alpha"]);
    assert_eq!(comp.matched[0].a_activation, Some(1.0));
    assert_eq!(comp.matched[0].b_activation, Some(0.5));
    assert_eq!(comp.matched[0].activation_delta, Some(-0.5));
    assert_eq!(
        comp.warnings,
        vec!["A stopped before every attempt ran — shallower sample"]
    );
}

// --------------------------------------------------------------------------
// Skill drift (test_skill_drift.py)
// --------------------------------------------------------------------------

#[test]
fn skill_drift_records_path_and_git_but_warns_only_on_git() {
    let mut a = run(vec![task("alpha", &[P], "task-001")], "demo", 1);
    let mut b = run(vec![task("alpha", &[P], "task-001")], "demo", 1);
    let sha_a = "a".repeat(40);
    let sha_b = "b".repeat(40);
    a.skill_snapshots = vec![
        snapshot("mine", "v1", "path", None),
        snapshot("tdd", "v1", "git", Some(&sha_a)),
    ];
    b.skill_snapshots = vec![
        snapshot("mine", "v2", "path", None),
        snapshot("tdd", "v2", "git", Some(&sha_b)),
    ];

    let comp = diff_runs(&a, &b).unwrap();
    assert_eq!(comp.skill_drift.len(), 2);
    assert_eq!(comp.skill_drift[0].name, "mine");
    assert_eq!(comp.skill_drift[0].source_kind, "path");
    // Exact 7-char SHA-256 prefixes from test_skill_drift.py!
    assert_eq!(comp.skill_drift[0].a_ref, "4fc7951");
    assert_eq!(comp.skill_drift[0].b_ref, "bcbcbde");

    assert_eq!(comp.skill_drift[1].name, "tdd");
    assert_eq!(comp.skill_drift[1].source_kind, "git");
    assert_eq!(comp.skill_drift[1].a_ref, "aaaaaaa");
    assert_eq!(comp.skill_drift[1].b_ref, "bbbbbbb");

    assert_eq!(comp.warnings.len(), 1);
    assert!(comp.warnings[0].contains("tdd"));
    assert!(comp.warnings[0].contains("git source"));

    // Mixed source_kind (git -> path) graded as git and warns.
    let mut ma = run(vec![task("alpha", &[P], "task-001")], "demo", 1);
    let mut mb = run(vec![task("alpha", &[P], "task-001")], "demo", 1);
    ma.skill_snapshots = vec![snapshot("tdd", "v1", "git", Some(&sha_a))];
    mb.skill_snapshots = vec![snapshot("tdd", "v2", "path", None)];
    let mcomp = diff_runs(&ma, &mb).unwrap();
    assert_eq!(mcomp.skill_drift[0].source_kind, "git");
    assert_eq!(mcomp.warnings.len(), 1);

    // Empty files (legacy snapshots) do not report drift.
    let mut la = run(vec![task("alpha", &[P], "task-001")], "demo", 1);
    let mut lb = run(vec![task("alpha", &[P], "task-001")], "demo", 1);
    let empty_snap = SkillSnapshot {
        name: "mine".to_string(),
        path: "/x/SKILL.md".to_string(),
        source_kind: "path".to_string(),
        git_repo: None,
        git_sha: None,
        files: IndexMap::new(),
    };
    la.skill_snapshots = vec![empty_snap.clone()];
    lb.skill_snapshots = vec![empty_snap];
    assert!(diff_runs(&la, &lb).unwrap().skill_drift.is_empty());
}

#[test]
fn unknown_model_warnings_for_same_and_cross_backend_runs() {
    let mk = |backend: &str, model: Option<&str>| {
        let mut r = run(vec![task("alpha", &[P], "task-001")], "demo", 1);
        r.run.backend = backend.to_string();
        r.run.model = model.map(str::to_string);
        r
    };

    // Both sides unknown on same backend
    let both = diff_runs(&mk("antigravity", None), &mk("antigravity", None)).unwrap();
    assert!(both.unknown_model);
    assert_eq!(
        both.warnings,
        vec!["A and B did not record a model — the two runs may have used different models"]
    );

    // Only A unknown on same backend
    let only_a = diff_runs(
        &mk("antigravity", None),
        &mk("antigravity", Some("gemini-4-neon-high")),
    )
    .unwrap();
    assert!(only_a.unknown_model);
    assert_eq!(
        only_a.warnings,
        vec!["A did not record a model — the two runs may have used different models"]
    );

    // Only B empty string treated as unknown
    let only_b = diff_runs(
        &mk("antigravity", Some("gemini-4-neon-high")),
        &mk("antigravity", Some("")),
    )
    .unwrap();
    assert!(only_b.unknown_model);
    assert_eq!(
        only_b.warnings,
        vec!["B did not record a model — the two runs may have used different models"]
    );

    // Cross-backend with one unknown model
    let cross = diff_runs(&mk("antigravity", None), &mk("codex", Some("gpt-6.1-sol"))).unwrap();
    assert!(cross.unknown_model);
    assert_eq!(
        cross.warnings,
        vec!["A did not record a model — unknown which model produced the scores"]
    );

    // Both sides record concrete models -> no unknown-model flag or warning
    let known = diff_runs(
        &mk("antigravity", Some("gemini-4-neon-high")),
        &mk("antigravity", Some("gemini-4-neon-high")),
    )
    .unwrap();
    assert!(!known.unknown_model);
    assert!(known.warnings.is_empty());
}
