use chrono::{TimeZone, Utc};
use indexmap::IndexMap;
use serde_json::json;

use caliper_core::{
    finite_number, finite_number_json, json_dict, json_dict_file, last_assistant, merge_intervals,
    pass_at_k, pass_hat_k, success_rate, valid_seconds, valid_seconds_json, AggregateScore,
    AttemptRecord, CliRefusal, ConversationTurn, EffortSource, FileSnapshot, HookFailure,
    HookPhase, McpUsage, ObservedActivation, Outcome, OutcomeCounts, PooledCount, RefusalKind,
    RunComparison, RunContext, RunMeta, RunResults, SkillActivationStats, SkillDriftRecord,
    SkillRef, SkillSnapshot, StepResult, TaskComparison, TaskResult, TokenUsage, ToolTimer,
    ToolUsage, TranscriptTurn, UsageTotals, ERA_INSTALL_AND_DISCOVER,
};

fn approx_eq(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-9
}

fn approx_opt(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => approx_eq(x, y),
        _ => false,
    }
}

fn make_attempt(attempt: usize, outcome: Outcome) -> AttemptRecord {
    AttemptRecord {
        attempt,
        output: "ok".to_string(),
        duration_seconds: 10.0,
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

fn make_turn(tool: Option<&str>, dur: Option<f64>, role: &str) -> TranscriptTurn {
    TranscriptTurn {
        role: role.to_string(),
        content: String::new(),
        tool_name: tool.map(str::to_string),
        tool_input: None,
        tool_output: None,
        duration_seconds: dur,
    }
}

fn make_task(id: &str, name: &str, outcomes: &[Outcome]) -> TaskResult {
    TaskResult {
        task_id: id.to_string(),
        task_name: name.to_string(),
        attempts: outcomes
            .iter()
            .enumerate()
            .map(|(i, &o)| make_attempt(i + 1, o))
            .collect(),
        activation_expected: None,
        expect: None,
        prompt: None,
    }
}

fn make_asserting_task(pairs: &[(Outcome, &[&str])], expected: Option<&[&str]>) -> TaskResult {
    let exp_vec = expected.map(|e| e.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let exp_set: std::collections::BTreeSet<&str> =
        expected.unwrap_or(&[]).iter().copied().collect();
    TaskResult {
        task_id: "t1".to_string(),
        task_name: "One".to_string(),
        attempts: pairs
            .iter()
            .enumerate()
            .map(|(i, (outcome, act))| {
                let act_set: std::collections::BTreeSet<&str> = act.iter().copied().collect();
                let mut att = make_attempt(i + 1, *outcome);
                att.duration_seconds = 0.0;
                att.output = String::new();
                att.activated = Some(act.iter().map(|s| s.to_string()).collect());
                att.activation_passed = Some(act_set == exp_set);
                att
            })
            .collect(),
        activation_expected: exp_vec,
        expect: None,
        prompt: None,
    }
}

fn make_meta(k: usize) -> RunMeta {
    RunMeta {
        spec: "demo".to_string(),
        timestamp: Utc.with_ymd_and_hms(2026, 7, 1, 12, 0, 0).unwrap(),
        k,
        backend: "claude-code".to_string(),
        model: None,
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

#[test]
fn scoring_formulas_and_aggregate_rollup() {
    assert!(approx_opt(
        pass_at_k(1, 3),
        Some(1.0 - (1.0 - 1.0 / 3.0_f64).powi(3))
    ));
    assert!(approx_opt(pass_hat_k(1, 3), Some((1.0 / 3.0_f64).powi(3))));
    assert_eq!(pass_hat_k(3, 3), Some(1.0));
    assert_eq!(pass_at_k(0, 3), Some(0.0));
    assert_eq!(success_rate(0, 0), None);
    assert_eq!(pass_at_k(0, 0), None);
    assert_eq!(pass_hat_k(0, 0), None);

    // 3 pass, 1 fail, 1 infra_error -> usable=4, rate=0.75.
    let agg = AggregateScore::from_task_results(
        &[make_task(
            "t1",
            "Task",
            &[
                Outcome::Pass,
                Outcome::Pass,
                Outcome::Pass,
                Outcome::TaskFail,
                Outcome::InfraError,
            ],
        )],
        5,
        None,
    );
    assert_eq!(agg.per_task[0].score, Some(0.75));
    assert_eq!(agg.per_task[0].k, 5);
    assert_eq!(agg.per_task[0].successes, 3);

    // Fully unusable task scores None and leaves average alone.
    let agg = AggregateScore::from_task_results(
        &[
            make_task("t1", "Throttled", &[Outcome::InfraError, Outcome::Timeout]),
            make_task("t2", "Clean", &[Outcome::Pass, Outcome::Pass]),
        ],
        2,
        None,
    );
    assert_eq!(agg.per_task[0].score, None);
    assert_eq!(agg.per_task[1].score, Some(1.0));
    assert_eq!(agg.avg_score, 1.0);
    assert_eq!(agg.scored_tasks, 1);

    // Empty run averages to 0.0.
    let empty = AggregateScore::from_task_results(&[], 3, None);
    assert_eq!(empty.avg_score, 0.0);
    assert_eq!(empty.scored_tasks, 0);
    assert!(!empty.measured());
}

#[test]
fn task_metrics_and_computed_field_roundtrip_and_tamper_resistance() {
    let task = make_task(
        "t1",
        "Task",
        &[
            Outcome::Pass,
            Outcome::Pass,
            Outcome::Pass,
            Outcome::TaskFail,
            Outcome::InfraError,
        ],
    );
    assert_eq!(
        (task.successes(), task.usable(), task.unusable()),
        (3, 4, 1)
    );

    let cheat_task = make_task("t1", "Task", &[Outcome::Pass, Outcome::Cheat]);
    assert_eq!(
        (
            cheat_task.successes(),
            cheat_task.usable(),
            cheat_task.unusable()
        ),
        (1, 2, 0)
    );
    assert_eq!(cheat_task.score(), Some(0.5));
    assert!(cheat_task.any_cheat());

    let probe = make_task("t1", "Task", &[Outcome::NotChecked, Outcome::Timeout]);
    assert!(probe.trigger_only());
    assert!(!probe.aborted(3));
    assert!(!make_task("t1", "Task", &[]).trigger_only());
    assert!(make_task("t1", "Task", &[Outcome::InfraError]).aborted(3));
    assert!(!make_task("t1", "Task", &[Outcome::Pass]).aborted(3));
    assert!(!make_task("t1", "Task", &[Outcome::InfraError, Outcome::InfraError]).aborted(2));

    // Computed fields serialized, tampered counts ignored on reload.
    let honest = make_task("t1", "Task", &[Outcome::Pass, Outcome::TaskFail]);
    let mut val = serde_json::to_value(&honest).unwrap();
    assert_eq!(val["successes"], 1);
    assert_eq!(val["usable"], 2);
    assert_eq!(val["unusable"], 0);
    assert_eq!(val["score"], 0.5);
    assert_eq!(val["pass_at_k"], 0.75);
    assert_eq!(val["pass_hat_k"], 0.25);
    assert_eq!(val["attempts"][0]["passed"], true);
    assert_eq!(val["attempts"][0]["cheated"], false);

    val["successes"] = json!(99);
    val["score"] = json!(1.0);
    let reloaded: TaskResult = serde_json::from_value(val).unwrap();
    assert_eq!(reloaded.successes(), 1);
    assert_eq!(reloaded.score(), Some(0.5));
}

#[test]
fn activation_scoreboards_and_per_skill_stats() {
    let agg = AggregateScore::from_task_results(
        &[make_asserting_task(
            &[(Outcome::Pass, &["a"]), (Outcome::TaskFail, &["a"])],
            Some(&["a"]),
        )],
        2,
        Some(&["a".to_string()]),
    );
    assert_eq!(agg.avg_score, 0.5);
    assert_eq!(agg.avg_activation_score, Some(1.0));
    assert_eq!(agg.activation_asserted, 1);
    assert_eq!(agg.activation_tasks, 1);
    assert_eq!(agg.activation_per_skill[0].skill, "a");

    // Dormant declared skill still gets a row.
    let dormant = AggregateScore::from_task_results(
        &[make_asserting_task(&[(Outcome::Pass, &[])], Some(&[]))],
        1,
        Some(&["dormant".to_string()]),
    );
    assert_eq!(dormant.activation_per_skill.len(), 1);
    assert_eq!(dormant.activation_per_skill[0].skill, "dormant");
    assert_eq!(dormant.activation_per_skill[0].recall(), None);
    assert_eq!(dormant.activation_per_skill[0].unwanted_rate(), Some(0.0));

    // Over-firing stats & JSON computed fields.
    let stats = SkillActivationStats {
        skill: "mine".to_string(),
        total: 11,
        expected: 1,
        fired: 2,
        hits: 1,
    };
    assert_eq!(stats.recall(), Some(1.0));
    assert_eq!(stats.precision(), Some(0.5));
    assert_eq!(stats.opportunities(), 10);
    assert_eq!(stats.unwanted(), 1);
    assert!(approx_opt(stats.unwanted_rate(), Some(0.1)));

    let dumped = serde_json::to_value(&stats).unwrap();
    assert_eq!(dumped["recall"], 1.0);
    assert_eq!(dumped["precision"], 0.5);
    assert_eq!(dumped["opportunities"], 10);
    assert_eq!(dumped["unwanted"], 1);
    assert!(approx_eq(dumped["unwanted_rate"].as_f64().unwrap(), 0.1));
}

#[test]
fn pooled_counts_and_run_results_properties() {
    let tasks = vec![
        make_task(
            "t1",
            "One",
            &[Outcome::Pass, Outcome::TaskFail, Outcome::Timeout],
        ),
        make_task("t2", "Two", &[Outcome::Pass, Outcome::Pass]),
        make_task("t3", "Three", &[Outcome::Timeout, Outcome::InfraError]),
    ];
    let run = RunResults {
        run: make_meta(3),
        skill_snapshots: vec![],
        aggregate: AggregateScore::from_task_results(&tasks, 3, None),
        task_results: tasks,
    };
    assert_eq!(
        run.pooled_success(),
        PooledCount {
            successes: 3,
            usable: 4,
            tasks: 2,
        }
    );
    assert_eq!(run.pooled_success().rate(), Some(0.75));
    let noise: Vec<(Outcome, usize)> = run.noise_counts().into_iter().collect();
    assert_eq!(noise, vec![(Outcome::InfraError, 1), (Outcome::Timeout, 2)]);
    assert!(!run.trigger_only());

    // Pooled activation.
    let act_tasks = vec![
        make_asserting_task(
            &[
                (Outcome::Pass, &["a"]),
                (Outcome::TaskFail, &[]),
                (Outcome::Timeout, &[]),
            ],
            Some(&["a"]),
        ),
        make_task("t2", "Two", &[Outcome::Pass]),
    ];
    let act_run = RunResults {
        run: make_meta(3),
        skill_snapshots: vec![],
        aggregate: AggregateScore::from_task_results(&act_tasks, 3, None),
        task_results: act_tasks,
    };
    assert_eq!(
        act_run.pooled_activation(),
        PooledCount {
            successes: 1,
            usable: 2,
            tasks: 1,
        }
    );
}

#[test]
fn tool_time_validation_usage_totals_mcp_and_tool_usage() {
    // Round-trip valid durations.
    for val in [None, Some(0.0), Some(0.04), Some(12.5)] {
        let mut att = make_attempt(1, Outcome::Pass);
        att.tool_seconds = val;
        att.transcript = Some(vec![make_turn(Some("bash"), val, "tool_use")]);
        let raw = serde_json::to_string(&att).unwrap();
        let rec: AttemptRecord = serde_json::from_str(&raw).unwrap();
        assert_eq!(rec.tool_seconds, val);
        assert_eq!(rec.transcript.unwrap()[0].duration_seconds, val);
    }

    // Reject invalid durations.
    for bad in [-0.001_f64, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut att = make_attempt(1, Outcome::Pass);
        att.tool_seconds = Some(bad);
        assert!(att.validate().is_err());
        assert!(make_turn(Some("bash"), Some(bad), "tool_use")
            .validate()
            .is_err());
    }
    assert!(serde_json::from_str::<AttemptRecord>(
        r#"{"attempt":1,"output":"ok","duration_seconds":1.0,"outcome":"pass","tool_seconds":-0.001}"#
    )
    .is_err());

    // All 6 UsageTotals cases from tests/test_tool_time_schema.py.
    type Row = (f64, Option<f64>, Outcome);
    type Expected = (f64, f64, usize, usize, Option<f64>, Option<f64>);
    let cases: Vec<(Vec<Row>, Expected)> = vec![
        (
            vec![(10.0, None, Outcome::Pass)],
            (0.0, 0.0, 0, 0, None, None),
        ),
        (
            vec![
                (10.0, Some(0.0), Outcome::Pass),
                (10.0, Some(0.0), Outcome::Pass),
            ],
            (0.0, 0.0, 2, 2, Some(0.0), Some(0.0)),
        ),
        (
            vec![
                (10.0, Some(4.0), Outcome::Pass),
                (20.0, Some(8.0), Outcome::TaskFail),
                (30.0, Some(24.0), Outcome::Timeout),
                (15.0, None, Outcome::Pass),
            ],
            (36.0, 12.0, 3, 2, Some(6.0), Some(0.6)),
        ),
        (
            vec![
                (10.0, None, Outcome::Pass),
                (20.0, Some(10.0), Outcome::InfraError),
            ],
            (10.0, 0.0, 1, 0, None, Some(0.5)),
        ),
        (
            vec![(0.0, Some(0.0), Outcome::Pass)],
            (0.0, 0.0, 1, 1, Some(0.0), None),
        ),
        (
            vec![(10.0, Some(14.5), Outcome::Pass)],
            (14.5, 14.5, 1, 1, Some(14.5), Some(1.0)),
        ),
    ];

    for (rows, exp) in cases {
        let attempts: Vec<AttemptRecord> = rows
            .into_iter()
            .enumerate()
            .map(|(i, (dur, tool, outcome))| {
                let mut a = make_attempt(i + 1, outcome);
                a.duration_seconds = dur;
                a.tool_seconds = tool;
                if outcome == Outcome::TaskFail {
                    a.usage = Some(TokenUsage {
                        input_tokens: Some(100),
                        ..Default::default()
                    });
                }
                a
            })
            .collect();
        let task = TaskResult {
            task_id: "t1".into(),
            task_name: "a".into(),
            attempts,
            activation_expected: None,
            expect: None,
            prompt: None,
        };
        let tot = UsageTotals::from_task_results(&[task]);
        let round: UsageTotals =
            serde_json::from_str(&serde_json::to_string(&tot).unwrap()).unwrap();
        for g in [&tot, &round] {
            assert!(approx_eq(g.tool_seconds, exp.0));
            assert!(approx_eq(g.usable_tool_seconds(), exp.1));
            assert_eq!(g.tool_timed_attempts, exp.2);
            assert_eq!(g.usable_tool_timed_attempts, exp.3);
            assert!(approx_opt(g.tool_per_attempt(), exp.4));
            assert!(approx_opt(g.tool_share(), exp.5));
        }
    }

    // McpUsage and ToolUsage aggregation (from test_tool_time_schema.py).
    assert_eq!(
        ToolUsage {
            tool: "bash".into(),
            calls: 2,
            timed_calls: 0,
            total_seconds: 0.0
        }
        .avg_seconds(),
        None
    );

    let mut a1 = make_attempt(1, Outcome::Pass);
    a1.transcript = Some(vec![
        make_turn(Some("mcp__a__s"), Some(1.2), "tool_use"),
        make_turn(Some("mcp__a__s"), Some(9.9), "tool_result"),
        make_turn(Some("mcp__a__f"), None, "tool_use"),
        make_turn(Some("mcp__b__p"), None, "tool_use"),
        make_turn(Some("mcp__z__n"), Some(0.0), "tool_use"),
        make_turn(Some("zeta"), Some(1.5), "tool_use"),
        make_turn(Some("alpha"), Some(1.5), "tool_use"),
    ]);
    let mut a2 = make_attempt(2, Outcome::Pass);
    a2.transcript = Some(vec![
        make_turn(Some("mcp__a__f"), Some(0.8), "tool_use"),
        make_turn(Some("read"), Some(2.0), "tool_use"),
        make_turn(Some("read"), None, "tool_use"),
    ]);
    let mut a3 = make_attempt(3, Outcome::Timeout);
    a3.transcript = Some(vec![
        make_turn(Some("mcp__b__p"), Some(5.0), "tool_use"),
        make_turn(Some("bash"), Some(15.0), "tool_use"),
        make_turn(Some("read"), Some(1.0), "tool_use"),
    ]);
    let a4 = make_attempt(4, Outcome::Pass);

    let mut meta = make_meta(4);
    meta.mcp_servers = Some(vec!["a".into(), "b".into(), "z".into(), "idle".into()]);
    let task = TaskResult {
        task_id: "t1".into(),
        task_name: "alpha".into(),
        attempts: vec![a1, a2, a3, a4],
        activation_expected: None,
        expect: None,
        prompt: None,
    };
    let agg = AggregateScore::from_task_results(std::slice::from_ref(&task), 4, None);
    let res = RunResults {
        run: meta,
        skill_snapshots: vec![],
        task_results: vec![task],
        aggregate: agg,
    };

    let srv: IndexMap<String, McpUsage> = McpUsage::from_run_results(&res)
        .into_iter()
        .map(|u| (u.server.clone(), u))
        .collect();
    assert_eq!(srv["a"].calls, 3);
    assert!(approx_opt(srv["a"].tool_seconds, Some(2.0)));
    assert_eq!(srv["b"].calls, 1);
    assert_eq!(srv["b"].tool_seconds, None);
    assert_eq!(srv["z"].tool_seconds, Some(0.0));
    assert_eq!(srv["idle"].tool_seconds, None);

    let tools: Vec<ToolUsage> = ToolUsage::from_run_results(&res)
        .into_iter()
        .filter(|r| r.tool != "mcp__b__p")
        .collect();
    let got: Vec<(&str, usize, usize, f64)> = tools
        .iter()
        .take(4)
        .map(|r| (r.tool.as_str(), r.calls, r.timed_calls, r.total_seconds))
        .collect();
    assert_eq!(
        got,
        vec![
            ("bash", 1, 1, 15.0),
            ("read", 3, 2, 3.0),
            ("alpha", 1, 1, 1.5),
            ("zeta", 1, 1, 1.5),
        ]
    );
    assert!(approx_opt(tools[1].avg_seconds(), Some(1.5)));
}

#[test]
fn legacy_json_compatibility_and_impossible_number_rejection() {
    // Legacy AggregateScore without scored_tasks backfills from per_task.
    let legacy_agg: AggregateScore = serde_json::from_value(json!({
        "avg_score": 0.75,
        "per_task": [
            {"task_id": "t1", "task_name": "One", "k": 2, "successes": 2, "score": 1.0},
            {"task_id": "t2", "task_name": "Two", "k": 2, "successes": 1, "score": 0.5}
        ]
    }))
    .unwrap();
    assert_eq!(legacy_agg.scored_tasks, 2);
    assert!(legacy_agg.measured());

    let unmeasured_agg: AggregateScore = serde_json::from_value(json!({
        "avg_score": 0.0,
        "per_task": [
            {"task_id": "t1", "task_name": "One", "k": 2, "successes": 0, "score": null}
        ]
    }))
    .unwrap();
    assert_eq!(unmeasured_agg.scored_tasks, 0);
    assert!(!unmeasured_agg.measured());

    // Explicit scored_tasks: 0 is preserved, not overwritten!
    let explicit_zero: AggregateScore = serde_json::from_value(json!({
        "avg_score": 0.0,
        "scored_tasks": 0,
        "per_task": [
            {"task_id": "t1", "task_name": "One", "k": 2, "successes": 2, "score": 1.0}
        ]
    }))
    .unwrap();
    assert_eq!(explicit_zero.scored_tasks, 0);
    assert!(!explicit_zero.measured());

    // Real legacy saved run with singular `skill_snapshot` and missing `source_kind` / `scored_tasks`.
    let legacy_run: RunResults = serde_json::from_value(json!({
        "run": {
            "spec": "mcp-smoke",
            "timestamp": "2026-07-09T03:24:25.027014Z",
            "k": 1,
            "backend": "claude-code",
            "model": null
        },
        "skill_snapshot": {
            "path": "/fake/SKILL.md",
            "git_repo": null,
            "git_sha": null,
            "files": {}
        },
        "task_results": [{
            "task_id": "task-001",
            "task_name": "Uses echo",
            "attempts": [{
                "attempt": 1,
                "output": "ok",
                "duration_seconds": 5.4,
                "outcome": "pass",
                "transcript": [{"role": "tool_use", "content": "", "tool_name": "read"}]
            }]
        }],
        "aggregate": {
            "avg_score": 1.0,
            "per_task": [{
                "task_id": "task-001",
                "task_name": "Uses echo",
                "k": 1,
                "successes": 1,
                "score": 1.0
            }]
        }
    }))
    .unwrap();
    // Python's RunResults ignores unknown legacy `skill_snapshot` and defaults `skill_snapshots` to [].
    assert!(legacy_run.skill_snapshots.is_empty());
    assert_eq!(legacy_run.aggregate.scored_tasks, 1);
    assert_eq!(legacy_run.task_results[0].attempts[0].tool_seconds, None);
    assert_eq!(
        legacy_run.task_results[0].attempts[0]
            .transcript
            .as_ref()
            .unwrap()[0]
            .duration_seconds,
        None
    );

    // Impossible numbers rejected on deserialization.
    let base = serde_json::to_value(&legacy_run).unwrap();
    for (section, field, bad) in [
        ("aggregate", "avg_score", json!(2.5)),
        ("aggregate", "avg_score", json!(-0.1)),
        ("aggregate", "scored_tasks", json!(-1)),
        ("run", "k", json!(0)),
    ] {
        let mut mutated = base.clone();
        mutated[section][field] = bad;
        assert!(
            serde_json::from_value::<RunResults>(mutated).is_err(),
            "expected error for {section}.{field}"
        );
    }

    // Legacy RunComparison missing a_skills / b_skills defaults to [].
    let comp: RunComparison = serde_json::from_value(json!({
        "a": make_meta(1),
        "b": make_meta(1),
        "matched": [{
            "task_name": "alpha",
            "a_score": 1.0,
            "b_score": 0.5,
            "delta": -0.5,
            "regression": true,
            "a_outcomes": ["pass"],
            "b_outcomes": ["task_fail"]
        }],
        "unmatched_a": [],
        "unmatched_b": [],
        "k_mismatch": false,
        "spec_mismatch": false,
        "warnings": [],
        "a_usage": {"wall_seconds": 10.0, "attempts": 1, "tool_seconds": 3.0, "tool_timed_attempts": 1},
        "b_usage": {"wall_seconds": 12.0, "attempts": 1, "tool_seconds": 9.0, "tool_timed_attempts": 1}
    }))
    .unwrap();
    assert!(comp.a_skills.is_empty());
    assert!(comp.b_skills.is_empty());
    let dumped = serde_json::to_value(&comp).unwrap();
    assert_eq!(dumped["a_matched_avg"], 1.0);
    assert_eq!(dumped["b_matched_avg"], 0.5);
    assert_eq!(dumped["aggregate_delta"], -0.5);
    assert_eq!(dumped["regressions"], json!(["alpha"]));
    assert_eq!(dumped["has_regression"], true);
    assert_eq!(dumped["has_activation_regression"], false);
    assert_eq!(dumped["unmeasured"], json!([]));
    assert_eq!(dumped["token_delta"], 0);
    assert_eq!(dumped["wall_delta"], 2.0);
    assert_eq!(dumped["tool_delta"], 6.0);
}

#[test]
fn skill_snapshot_digest_and_drift_messages_and_observed_activation() {
    let mut files_v1 = IndexMap::new();
    files_v1.insert(
        "SKILL.md".to_string(),
        FileSnapshot {
            content: Some("v1".into()),
            hash: "sha256:v1".into(),
        },
    );
    let snap_v1 = SkillSnapshot {
        name: "mine".into(),
        path: "/x/mine/SKILL.md".into(),
        source_kind: "path".into(),
        git_repo: None,
        git_sha: None,
        files: files_v1,
    };
    assert_eq!(&snap_v1.content_digest()[..7], "4fc7951");

    let mut files_v2 = IndexMap::new();
    files_v2.insert(
        "SKILL.md".to_string(),
        FileSnapshot {
            content: Some("v2".into()),
            hash: "sha256:v2".into(),
        },
    );
    let snap_v2 = SkillSnapshot {
        files: files_v2,
        ..snap_v1.clone()
    };
    assert_eq!(&snap_v2.content_digest()[..7], "bcbcbde");

    let git_drift = SkillDriftRecord {
        name: "tdd".into(),
        source_kind: "git".into(),
        a_ref: "aaaaaaa".into(),
        b_ref: "bbbbbbb".into(),
    };
    assert_eq!(
        git_drift.message(),
        "tdd changed between runs — git source, aaaaaaa → bbbbbbb; pin `ref:` to hold it fixed"
    );

    let path_drift = SkillDriftRecord {
        name: "mine".into(),
        source_kind: "path".into(),
        a_ref: "4fc7951".into(),
        b_ref: "bcbcbde".into(),
    };
    assert_eq!(
        path_drift.message(),
        "mine changed between runs — path, 4fc7951 → bcbcbde"
    );

    // RunMeta ablated split.
    let mut meta = make_meta(1);
    meta.ablated = vec!["my-skill".into(), "mcp:docs".into(), "other".into()];
    assert_eq!(meta.ablated_skills(), vec!["my-skill", "other"]);
    assert_eq!(meta.ablated_servers(), vec!["docs"]);

    // ObservedActivation & builtin_from_task_results.
    let mut att = make_attempt(1, Outcome::Pass);
    att.activated = Some(vec!["alpha".into()]);
    att.builtin_activated = Some(vec!["b".into(), "a".into()]);
    let task = TaskResult {
        task_id: "t1".into(),
        task_name: "T".into(),
        attempts: vec![att],
        activation_expected: None,
        expect: None,
        prompt: None,
    };
    let obs = ObservedActivation::from_task_results(
        std::slice::from_ref(&task),
        Some(&["zebra".into(), "alpha".into()]),
    );
    assert_eq!(
        obs,
        vec![
            ObservedActivation {
                skill: "zebra".into(),
                fired: 0,
                observed: 1
            },
            ObservedActivation {
                skill: "alpha".into(),
                fired: 1,
                observed: 1
            },
        ]
    );
    let builtins = ObservedActivation::builtin_from_task_results(&[task]);
    assert_eq!(
        builtins
            .iter()
            .map(|b| b.skill.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
}

#[test]
fn tool_time_primitives_and_live_timer() {
    assert_eq!(finite_number(0.0), Some(0.0));
    assert_eq!(finite_number(-0.0), Some(-0.0));
    assert_eq!(finite_number(f64::NAN), None);
    assert_eq!(finite_number(f64::INFINITY), None);
    assert_eq!(finite_number(f64::NEG_INFINITY), None);

    let z = valid_seconds(-0.0).unwrap();
    assert_eq!(z, 0.0);
    assert!(z.is_sign_positive());
    assert_eq!(valid_seconds(-0.001), None);
    assert_eq!(valid_seconds(1.25), Some(1.25));

    assert_eq!(finite_number_json(&json!(true)), None);
    assert_eq!(finite_number_json(&json!("1.5")), None);
    assert_eq!(finite_number_json(&json!(1.5)), Some(1.5));
    assert_eq!(valid_seconds_json(&json!(-1)), None);
    assert_eq!(valid_seconds_json(&json!(0)), Some(0.0));

    assert!(approx_eq(merge_intervals([]), 0.0));
    assert!(approx_eq(merge_intervals([(1.0, 3.5)]), 2.5));
    assert!(approx_eq(merge_intervals([(1.0, 2.0), (4.0, 6.5)]), 3.5));
    assert!(approx_eq(
        merge_intervals([(1.0, 4.0), (2.5, 6.0), (1.5, 3.0)]),
        5.0
    ));
    assert!(approx_eq(
        merge_intervals([(5.0, 7.0), (1.0, 3.0), (3.0, 5.5), (1.0, 3.0)]),
        6.0
    ));
    assert!(approx_eq(merge_intervals([(2.0, 2.0), (5.0, 1.0)]), 0.0));
    assert!(approx_eq(
        merge_intervals([
            (f64::NAN, 2.0),
            (1.0, f64::NAN),
            (f64::NEG_INFINITY, 2.0),
            (1.0, f64::INFINITY),
            (10.0, 12.5),
        ]),
        2.5
    ));

    // Live ToolTimer: parallel top-level overlap, nested subagent excluded, timeout close.
    let mut timer = ToolTimer::new();
    timer.start("t1", Some(10.0), Some(0), true);
    timer.start("sub", Some(10.5), Some(1), false);
    timer.start("t2", Some(12.0), Some(2), true);
    assert_eq!(timer.finish("sub", Some(11.5)), Some((Some(1), 1.0)));
    assert_eq!(timer.finish("t1", Some(13.0)), Some((Some(0), 3.0)));
    let closed = timer.close_pending(15.0);
    assert_eq!(closed, vec![(Some(2), 3.0)]);
    // Union of [10, 13] and [12, 15] is [10, 15] = 5.0s.
    assert!(approx_opt(timer.finalize(true, true), Some(5.0)));

    // Timed stream with zero tools -> Some(0.0); untimed stream -> None.
    let mut idle = ToolTimer::new();
    assert!(!idle.seen_top());
    assert!(!idle.has_intervals());
    assert!(idle.intervals().is_empty());
    assert_eq!(idle.pending_len(), 0);
    assert_eq!(idle.total_seconds(), None);
    assert_eq!(idle.finalize(true, true), Some(0.0));
    assert_eq!(idle.finalize(false, true), None);
    assert_eq!(idle.finalize(true, false), None);

    // Direct interval recording, mark_top_seen, non-monotonic finish, and NaN close.
    idle.mark_top_seen();
    assert!(idle.seen_top());
    assert_eq!(idle.finalize(true, true), None);
    idle.record_interval(1.0, 2.5);
    assert!(idle.has_intervals());
    assert_eq!(idle.intervals(), &[(1.0, 2.5)]);
    assert!(approx_opt(idle.total_seconds(), Some(1.5)));
    idle.start("rev", Some(5.0), Some(0), true);
    assert_eq!(idle.pending_len(), 1);
    assert_eq!(idle.finish("rev", Some(4.0)), None);
    idle.start("nan", Some(6.0), Some(1), true);
    assert!(idle.close_pending(f64::NAN).is_empty());
}

#[test]
fn shared_types_helpers() {
    let turns = vec![
        ConversationTurn::new("user", "hi"),
        ConversationTurn::new("assistant", "first"),
        ConversationTurn::new("assistant", ""),
    ];
    assert_eq!(last_assistant(&turns), "first");
    assert_eq!(last_assistant(&[]), "");

    assert!(json_dict(r#"{"a": 1}"#).is_some());
    assert!(json_dict("[1, 2]").is_none());
    assert!(json_dict("not json").is_none());

    let tmp = tempfile::TempDir::new().unwrap();
    let bom_file = tmp.path().join("bom.json");
    std::fs::write(&bom_file, "\u{feff}{\"ok\": true}").unwrap();
    assert_eq!(json_dict_file(&bom_file).unwrap()["ok"], json!(true));

    let s = StepResult {
        exit_code: 0,
        output: String::new(),
        timed_out_after: None,
    };
    assert!(s.ok());
    let timed = StepResult {
        timed_out_after: Some(30),
        ..s
    };
    assert!(!timed.ok());

    let sr = SkillRef::from_path("my-skill", "/tmp/my-skill/SKILL.md");
    assert_eq!(sr.directory(), std::path::Path::new("/tmp/my-skill"));

    let mut ctx = RunContext {
        task_id: "t1".into(),
        attempt: 1,
        prompt: "p".into(),
        skill_refs: vec![sr],
        model: None,
        timeout: 60,
        isolated_home: "/tmp/h".into(),
        workdir: "/tmp/w".into(),
        extra_path: vec![],
        forbidden_files: vec![],
        mcp_servers: None,
        user_customizations: false,
        spec_mcp_names: Default::default(),
        spec_skill_names: Default::default(),
        history: None,
    };
    ctx.populate_spec_names();
    assert!(ctx.spec_skill_names.contains("my-skill"));

    let ref_cap = CliRefusal::new(RefusalKind::SpendingCap, "quota reached");
    assert_eq!(ref_cap.kind.as_str(), "spending_cap");
    assert!(!ref_cap.login);

    let hf = HookFailure {
        task_id: "t1".into(),
        attempt: 1,
        phase: HookPhase::Cleanup,
        exit_code: 1,
        output: "boom".into(),
    };
    assert_eq!(hf.phase.as_str(), "cleanup");
    assert_eq!(EffortSource::Reported.as_str(), "reported");

    let tc = TaskComparison {
        task_name: "t".into(),
        a_score: Some(0.5),
        b_score: None,
        delta: None,
        regression: false,
        a_outcomes: vec![Outcome::Pass, Outcome::TaskFail, Outcome::Timeout],
        b_outcomes: vec![Outcome::NotChecked, Outcome::Timeout],
        a_activation: None,
        b_activation: None,
        activation_delta: None,
        activation_regression: false,
    };
    assert_eq!(tc.a_counts().score(), Some(0.5));
    assert!(tc.b_counts().trigger_only());
    assert!(!tc.probe());
    let mut oc = OutcomeCounts::default();
    oc.add(Outcome::Cheat);
    assert!(oc.cheated());
}

#[test]
fn serialized_json_keys_match_python_pydantic_schema_exactly() {
    use std::collections::BTreeSet;

    fn keys(val: &serde_json::Value) -> BTreeSet<String> {
        val.as_object()
            .expect("json object")
            .keys()
            .cloned()
            .collect()
    }

    let tok_keys = keys(&serde_json::to_value(TokenUsage::default()).unwrap());
    assert_eq!(
        tok_keys,
        [
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_creation_tokens",
            "total_tokens",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );

    let att_keys = keys(&serde_json::to_value(make_attempt(1, Outcome::Pass)).unwrap());
    assert_eq!(
        att_keys,
        [
            "attempt",
            "output",
            "duration_seconds",
            "outcome",
            "hook_failures",
            "usage",
            "transcript",
            "cheat_evidence",
            "activated",
            "activation_passed",
            "builtin_activated",
            "assert_passed",
            "assert_evidence",
            "autorater_passed",
            "autorater_reasoning",
            "autorater_script",
            "judge_seconds",
            "tool_seconds",
            "retries",
            "passed",
            "cheated",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );

    let task_keys = keys(&serde_json::to_value(make_task("t1", "T", &[Outcome::Pass])).unwrap());
    assert_eq!(
        task_keys,
        [
            "task_id",
            "task_name",
            "attempts",
            "activation_expected",
            "expect",
            "prompt",
            "successes",
            "usable",
            "unusable",
            "score",
            "pass_at_k",
            "pass_hat_k",
            "activation_usable",
            "activation_successes",
            "activation_score",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );

    let usage_keys = keys(&serde_json::to_value(UsageTotals::default()).unwrap());
    assert_eq!(
        usage_keys,
        [
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_creation_tokens",
            "wall_seconds",
            "attempts",
            "tokens_reported",
            "usable_tokens_reported",
            "unusable_tokens",
            "unusable_wall_seconds",
            "unusable_attempts",
            "judge_seconds",
            "judged_attempts",
            "tool_seconds",
            "unusable_tool_seconds",
            "tool_timed_attempts",
            "usable_tool_timed_attempts",
            "tool_timed_wall_seconds",
            "retries",
            "retried_attempts",
            "total_tokens",
            "prompt_tokens",
            "usable_attempts",
            "usable_wall_seconds",
            "tokens_per_attempt",
            "wall_per_attempt",
            "judge_per_attempt",
            "usable_tool_seconds",
            "tool_per_attempt",
            "tool_share",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );

    let stats_keys = keys(
        &serde_json::to_value(SkillActivationStats {
            skill: "s".into(),
            total: 1,
            expected: 1,
            fired: 1,
            hits: 1,
        })
        .unwrap(),
    );
    assert_eq!(
        stats_keys,
        [
            "skill",
            "total",
            "expected",
            "fired",
            "hits",
            "recall",
            "precision",
            "opportunities",
            "unwanted",
            "unwanted_rate",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );

    let comp = RunComparison {
        a: make_meta(1),
        b: make_meta(1),
        a_label: None,
        b_label: None,
        a_skills: vec![],
        b_skills: vec![],
        matched: vec![],
        unmatched_a: vec![],
        unmatched_b: vec![],
        k_mismatch: false,
        spec_mismatch: false,
        neighbourhood_mismatch: false,
        mcp_mismatch: false,
        user_customizations_mismatch: false,
        cross_backend_user_customizations: false,
        judge_mismatch: false,
        unknown_model: false,
        skill_drift: vec![],
        warnings: vec![],
        a_usage: UsageTotals::default(),
        b_usage: UsageTotals::default(),
    };
    let comp_keys = keys(&serde_json::to_value(&comp).unwrap());
    assert_eq!(
        comp_keys,
        [
            "a",
            "b",
            "a_label",
            "b_label",
            "a_skills",
            "b_skills",
            "matched",
            "unmatched_a",
            "unmatched_b",
            "k_mismatch",
            "spec_mismatch",
            "neighbourhood_mismatch",
            "mcp_mismatch",
            "user_customizations_mismatch",
            "cross_backend_user_customizations",
            "judge_mismatch",
            "unknown_model",
            "skill_drift",
            "warnings",
            "a_usage",
            "b_usage",
            "a_matched_avg",
            "b_matched_avg",
            "aggregate_delta",
            "a_matched_activation_avg",
            "b_matched_activation_avg",
            "aggregate_activation_delta",
            "regressions",
            "has_regression",
            "activation_regressions",
            "has_activation_regression",
            "unmeasured",
            "token_delta",
            "wall_delta",
            "tool_delta",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );
}
