//! Comprehensive tests for `caliper_cli::reporter` covering Python Caliper v0.26.0 parity.

use std::collections::HashMap;

use caliper_cli::reporter::{
    activation_cell, comparison_to_json, fmt_duration, fmt_marks, fmt_relative, fmt_score,
    fmt_tokens, fmt_tool_duration, format_banner, format_comparison, format_comparison_with,
    format_output, format_results, format_results_with, render_box_table, render_panel,
    report_to_json, Glyphs, ProgressReporter, RenderOptions, Style, StyledText, TableColumn,
    FAIL_GLYPH, OUTPUT_TRUNCATE_AT, PASS_GLYPH, RULE_GLYPH, SEP_GLYPH, SKIPPED_GLYPH,
    UNUSABLE_GLYPH, WARN_GLYPH,
};
use caliper_core::{
    AggregateScore, AttemptRecord, EffortSource, FileSnapshot, HookFailure, HookPhase, Outcome,
    OutcomeCounts, RunMeta, RunResults, SkillActivationStats, SkillSnapshot, TaskResult, TaskScore,
    TokenUsage, TranscriptTurn, ERA_INSTALL_AND_DISCOVER,
};
use caliper_domain::compare::diff_runs;
use chrono::{TimeZone, Utc};
use indexmap::IndexMap;

// ---------------------------------------------------------------------------
// Fixture builders
// ---------------------------------------------------------------------------

fn make_attempt(
    attempt: usize,
    outcome: Outcome,
    duration_seconds: f64,
    output: &str,
) -> AttemptRecord {
    AttemptRecord {
        attempt,
        output: output.to_string(),
        duration_seconds,
        outcome,
        hook_failures: Vec::new(),
        usage: None,
        transcript: None,
        cheat_evidence: Vec::new(),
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

fn make_task(task_id: &str, passed: bool, output: &str) -> TaskResult {
    let att = make_attempt(
        1,
        if passed {
            Outcome::Pass
        } else {
            Outcome::TaskFail
        },
        5.0,
        output,
    );
    TaskResult {
        task_id: task_id.to_string(),
        task_name: format!("Task {task_id}"),
        attempts: vec![att],
        activation_expected: None,
        expect: None,
        prompt: None,
    }
}

fn make_meta(spec: &str, k: usize, backend: &str) -> RunMeta {
    RunMeta {
        spec: spec.to_string(),
        timestamp: Utc.with_ymd_and_hms(2026, 6, 21, 12, 0, 0).unwrap(),
        k,
        backend: backend.to_string(),
        model: None,
        effort: None,
        effort_source: None,
        era: Some(ERA_INSTALL_AND_DISCOVER.to_string()),
        ablated: Vec::new(),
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
        hook_failures: Vec::new(),
    }
}

fn make_results(tasks: Vec<TaskResult>, k: usize) -> RunResults {
    let aggregate = AggregateScore::from_task_results(&tasks, k, None);
    RunResults {
        run: make_meta("test-spec", k, "claude-code"),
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

fn make_skill_snapshot(
    name: &str,
    source_kind: &str,
    hash: &str,
    git_sha: Option<&str>,
) -> SkillSnapshot {
    let mut files = IndexMap::new();
    files.insert(
        "SKILL.md".to_string(),
        FileSnapshot {
            content: None,
            hash: hash.to_string(),
        },
    );
    SkillSnapshot {
        name: name.to_string(),
        path: format!("/fake/{name}/SKILL.md"),
        source_kind: source_kind.to_string(),
        git_repo: (source_kind == "git").then(|| "https://example.com/repo.git".to_string()),
        git_sha: git_sha.map(str::to_string),
        files,
    }
}

fn row_cells(out: &str, needle: &str) -> Vec<String> {
    let line = out
        .lines()
        .find(|ln| ln.contains(needle) && ln.contains('│'))
        .unwrap_or_else(|| panic!("row containing {needle:?} not found in:\n{out}"));
    let parts: Vec<&str> = line.split('│').collect();
    parts[1..parts.len() - 1]
        .iter()
        .map(|c| c.trim().to_string())
        .collect()
}

fn header_row(out: &str, key: &str) -> String {
    let parts: Vec<&str> = key.split_whitespace().collect();
    out.lines()
        .find(|ln| {
            let toks: Vec<&str> = ln.split_whitespace().collect();
            toks.len() >= parts.len()
                && toks[..parts.len()] == parts[..]
                && (key != "judge" || toks.get(1) != Some(&"cli"))
        })
        .unwrap_or_else(|| panic!("header row {key:?} not found in:\n{out}"))
        .to_string()
}

// ---------------------------------------------------------------------------
// Glyphs & Formatting helpers
// ---------------------------------------------------------------------------

#[test]
fn exported_glyph_constants_match_python_spec() {
    assert_eq!(PASS_GLYPH, "✓");
    assert_eq!(FAIL_GLYPH, "✗");
    assert_eq!(UNUSABLE_GLYPH, "⊘");
    assert_eq!(SKIPPED_GLYPH, "·");
    assert_eq!(WARN_GLYPH, "⚠");
    assert_eq!(RULE_GLYPH, "—");
    assert_eq!(SEP_GLYPH, "·");
    assert_eq!(Glyphs::ASCII.check, "+");
    assert_eq!(Glyphs::ASCII.cross, "x");
    assert_eq!(Glyphs::ASCII.unusable, "o");
    assert_eq!(Glyphs::ASCII.warn, "!");
    assert_eq!(Glyphs::ASCII.rule, "-");
    assert_eq!(Glyphs::ASCII.sep, "-");
    assert_eq!(Glyphs::ASCII.pending, ".");
    assert_eq!(Glyphs::ASCII.to, "->");
    assert_eq!(Glyphs::ASCII.down, "v");
    assert_eq!(Glyphs::ASCII.delta, "delta");
}

#[test]
fn token_duration_and_score_formatters() {
    assert_eq!(fmt_tokens(0.0), "0");
    assert_eq!(fmt_tokens(420.0), "420");
    assert_eq!(fmt_tokens(999.0), "999");
    assert_eq!(fmt_tokens(1_000.0), "1K");
    assert_eq!(fmt_tokens(1_200.0), "1K");
    assert_eq!(fmt_tokens(12_300.0), "12K");
    assert_eq!(fmt_tokens(1_500_000.0), "1.5M");
    assert_eq!(fmt_tokens(2_000_000.0), "2.0M");

    assert_eq!(fmt_duration(0.0), "0s");
    assert_eq!(fmt_duration(12.0), "12s");
    assert_eq!(fmt_duration(59.4), "59s");
    assert_eq!(fmt_duration(60.0), "1m 0s");
    assert_eq!(fmt_duration(188.0), "3m 8s");
    assert_eq!(fmt_duration(3660.0), "1h 1m");

    assert_eq!(fmt_tool_duration(0.04), "0.04s");
    assert_eq!(fmt_tool_duration(0.099), "0.10s");
    assert_eq!(fmt_tool_duration(0.1), "0.1s");
    assert_eq!(fmt_tool_duration(2.0), "2.0s");
    assert_eq!(fmt_tool_duration(59.94), "59.9s");
    assert_eq!(fmt_tool_duration(59.96), "1m 0s");
    assert_eq!(fmt_tool_duration(65.0), "1m 5s");

    let g = Glyphs::UNICODE;
    assert_eq!(fmt_score(None, false, &g), "—");
    assert_eq!(fmt_score(Some(1.0), false, &g), "100%");
    assert_eq!(fmt_score(Some(0.0), false, &g), "0%");
    assert_eq!(fmt_score(Some(0.75), false, &g), "75%");
    assert_eq!(fmt_score(Some(2.0 / 3.0), false, &g), "66.7%");
    assert_eq!(fmt_score(Some(0.2), true, &g), "+20 pp");
    assert_eq!(fmt_score(Some(-0.8), true, &g), "-80 pp");
    assert_eq!(fmt_score(Some(-1.0 / 3.0), true, &g), "-33.3 pp");
}

#[test]
fn relative_omits_signed_zero_percent_with_bankers_rounding() {
    let g = Glyphs::UNICODE;
    let cases = [
        (1000.0, 1000.0, "—", Style::Dim),
        (1000.0, 1002.0, "—", Style::Dim),
        (1000.0, 998.0, "—", Style::Dim),
        (10000.0, 10049.0, "—", Style::Dim),
        (10000.0, 9951.0, "—", Style::Dim),
        (200.0, 201.0, "—", Style::Dim), // +0.5% round-half-to-even -> 0
        (200.0, 199.0, "—", Style::Dim), // -0.5% round-half-to-even -> 0
        (10000.0, 10051.0, "+1%", Style::Red),
        (10000.0, 9949.0, "-1%", Style::Green),
    ];
    for (before, after, expected_plain, expected_style) in cases {
        let cell = fmt_relative(before, after, None, &g);
        assert_eq!(cell.plain_text(), expected_plain, "for {before} -> {after}");
        assert_eq!(cell.spans()[0].style, expected_style);
        assert_ne!(cell.plain_text(), "-0%");
        assert_ne!(cell.plain_text(), "+0%");
    }
    assert_eq!(
        fmt_relative(0.0, 500.0, Some(&fmt_tokens), &g).plain_text(),
        "+500"
    );
    assert_eq!(
        fmt_relative(0.0, 0.0, Some(&fmt_tokens), &g).plain_text(),
        "—"
    );
}

#[test]
fn format_output_empty_truncation_and_verbatim_markup() {
    assert_eq!(format_output("").plain_text(), "[no output]");
    assert_eq!(format_output("   \n  ").plain_text(), "[no output]");
    assert_eq!(format_output("hello world").plain_text(), "hello world");

    let exact = "y".repeat(OUTPUT_TRUNCATE_AT);
    assert_eq!(format_output(&exact).plain_text(), exact);

    let tail = format!("tail:{}", "x".repeat(OUTPUT_TRUNCATE_AT - 5));
    let long = format!("discarded-prefix:{}{tail}", "a".repeat(100));
    let rendered = format_output(&long).plain_text();
    assert!(rendered.contains("truncated"));
    assert_eq!(rendered.split_once('\n').unwrap().1, tail);
    assert!(!rendered.contains("discarded-prefix"));

    // 501 chars starting with markup-like closing tag.
    let tricky = format!("x[/dim]{}", "y".repeat(OUTPUT_TRUNCATE_AT - 6));
    let tricky_out = format_output(&tricky).plain_text();
    assert!(tricky_out.contains(&format!("[/dim]{}", "y".repeat(10))));
}

#[test]
fn marks_strip_and_tally_modes() {
    let g = Glyphs::UNICODE;
    let strip = fmt_marks(
        &[
            Some(Outcome::Pass),
            Some(Outcome::TaskFail),
            Some(Outcome::Pass),
        ],
        5,
        &g,
    );
    assert_eq!(strip.plain_text(), "✓ ✗ ✓ · ·");
    assert_eq!(strip.spans()[0].style, Style::DimGreen);

    let mut ten = vec![Some(Outcome::Pass); 6];
    ten.push(Some(Outcome::TaskFail));
    let tallies = fmt_marks(&ten, 10, &g);
    assert_eq!(tallies.plain_text(), "✓6 ✗1 ·3");
    assert_eq!(tallies.spans()[0].style, Style::Green);

    let probe = fmt_marks(&[Some(Outcome::NotChecked); 3], 3, &g);
    assert_eq!(probe.plain_text(), "— — —");
    assert!(probe
        .spans()
        .iter()
        .all(|s| !matches!(s.style, Style::Red | Style::BoldRed)));
}

// ---------------------------------------------------------------------------
// Banner & ProgressReporter
// ---------------------------------------------------------------------------

#[test]
fn banner_names_backend_model_and_effort() {
    let out = format_banner(
        "my-skill",
        3,
        "codex",
        Some("gpt-5.6-sol"),
        Some("high"),
        false,
    );
    assert!(out.contains("CALIPER"));
    assert!(out.contains("my-skill"));
    assert!(out.contains("k=3"));
    assert!(out.contains("codex · gpt-5.6-sol · high"));
}

#[test]
fn progress_reporter_handles_literal_names_slots_tallies_and_early_stop() {
    let tasks = vec!["[/]".to_string(), "[bold]loud[/bold]".to_string()];
    let mut prog = ProgressReporter::new(&tasks, 3, false, RenderOptions::plain());
    assert_eq!(prog.task_state("[/]").unwrap().total, 3);
    let snap = prog.render_snapshot();
    assert!(snap.contains("[/]"));
    assert!(snap.contains("[bold]loud[/bold]"));

    // Out-of-order slot placement via by_attempt.
    let mut slots = HashMap::new();
    slots.insert(2, Outcome::TaskFail);
    prog.update("[/]", None, false, Some(&slots));
    let st = prog.task_state("[/]").unwrap();
    assert_eq!(st.completed, 1);
    assert_eq!(st.marks.plain_text(), "· ✗ ·");

    // Early-stopped task marks completed=k while leaving unrun attempts as pending dots.
    prog.update(
        "[bold]loud[/bold]",
        Some(&OutcomeCounts::new(vec![Outcome::InfraError])),
        true,
        None,
    );
    let st2 = prog.task_state("[bold]loud[/bold]").unwrap();
    assert_eq!(st2.completed, 3);
    assert_eq!(st2.marks.plain_text(), "⊘ · ·");

    // Tallies above k=5.
    let mut big = ProgressReporter::new(&["t".to_string()], 10, false, RenderOptions::plain());
    let mut outs = vec![Outcome::Pass; 6];
    outs.push(Outcome::TaskFail);
    big.update("t", Some(&OutcomeCounts::new(outs)), false, None);
    assert_eq!(big.task_state("t").unwrap().marks.plain_text(), "✓6 ✗1 ·3");
}

// ---------------------------------------------------------------------------
// Single-run report rendering (`format_results`)
// ---------------------------------------------------------------------------

#[test]
fn default_vs_verbose_panels_and_judge_inputs() {
    let mut failing = make_task("task-002", false, "fail output");
    failing.expect = Some("writes the EXPECTED file".to_string());
    failing.attempts[0].assert_evidence = Some("file not found".to_string());
    failing.attempts[0].autorater_reasoning = Some("no file".to_string());
    failing.attempts[0].autorater_script = Some("assert open('SCRIPTED').read()".to_string());

    let passing = make_task("task-001", true, "pass output");
    let res = make_results(vec![passing, failing], 1);

    let default_out = format_results(&res, false, false);
    assert!(default_out.contains("fail output"));
    assert!(default_out.contains("file not found"));
    assert!(default_out.contains("no file"));
    assert!(!default_out.contains("pass output"));
    assert!(!default_out.contains("EXPECTED"));
    assert!(!default_out.contains("SCRIPTED"));

    let verbose_out = format_results(&res, true, false);
    assert!(verbose_out.contains("pass output"));
    assert!(verbose_out.contains("fail output"));
    assert!(verbose_out.contains("writes the EXPECTED file"));
    assert!(verbose_out.contains("assert open('SCRIPTED').read()"));
    assert!(verbose_out.contains("pass@k"));
    assert!(verbose_out.contains("pass^k"));
}

#[test]
fn header_effort_cli_and_judge_combinations() {
    let mut res = make_results(vec![make_task("task-001", true, "ok")], 1);
    res.run.model = Some("opus".to_string());
    res.run.effort = Some("high".to_string());
    res.run.effort_source = Some(EffortSource::Config);
    res.run.cli_version = Some("2.1.281 (Claude Code)".to_string());
    res.run.judge_backend = Some("pi".to_string());
    res.run.judge_model = None;
    res.run.judge_effort = Some("low".to_string());
    res.run.judge_cli_version = Some("1.5.0".to_string());
    res.task_results[0].attempts[0].judge_seconds = Some(1.5);

    let out = format_results(&res, false, false);
    assert!(header_row(&out, "engine").ends_with("claude-code · opus · high (your settings)"));
    assert_eq!(
        header_row(&out, "cli")
            .split_whitespace()
            .collect::<Vec<_>>(),
        vec!["cli", "2.1.281", "(Claude", "Code)"]
    );
    assert_eq!(
        header_row(&out, "judge")
            .split_whitespace()
            .collect::<Vec<_>>(),
        vec!["judge", "pi", "·", "default", "model", "·", "low"]
    );
    assert_eq!(
        header_row(&out, "judge cli")
            .split_whitespace()
            .collect::<Vec<_>>(),
        vec!["judge", "cli", "1.5.0"]
    );
    assert!(out.contains("judge time  2s · 1.5s per graded attempt  not in wall"));

    // Matching engine + judge collapses to "same as engine".
    res.run.judge_backend = Some("claude-code".to_string());
    res.run.judge_model = Some("opus".to_string());
    res.run.judge_effort = Some("high".to_string());
    res.run.judge_cli_version = res.run.cli_version.clone();
    let same_out = format_results(&res, false, false);
    assert!(header_row(&same_out, "judge").contains("same as engine"));
    assert!(!same_out.contains("judge cli"));
}

#[test]
fn aborted_vs_early_stopped_with_pass_and_unusable_notes() {
    let aborted_task = TaskResult {
        task_id: "t1".to_string(),
        task_name: "Aborted".to_string(),
        attempts: vec![{
            let mut a = make_attempt(1, Outcome::InfraError, 1.0, "");
            a.assert_evidence = Some("spending cap".to_string());
            a
        }],
        activation_expected: None,
        expect: None,
        prompt: None,
    };
    let mut res = make_results(vec![aborted_task], 3);
    res.aggregate = AggregateScore {
        avg_score: 0.0,
        scored_tasks: 0,
        per_task: vec![TaskScore {
            task_id: "t1".to_string(),
            task_name: "Aborted".to_string(),
            k: 3,
            successes: 0,
            score: None,
        }],
        avg_activation_score: None,
        activation_tasks: 0,
        activation_asserted: 0,
        activation_per_skill: Vec::new(),
    };
    let out = format_results(&res, false, false);
    assert!(out.contains("aborted"));
    assert!(out.contains("after 1 of 3 attempts"));
    assert!(out.contains("no usable attempts"));
    assert!(!out.contains("no execution checks"));
    assert!(out.contains("1 unusable  1 infra_error  excluded from the score · spent 1s"));

    // Early stopped with a usable pass is NOT marked aborted.
    let partial_pass = TaskResult {
        task_id: "t2".to_string(),
        task_name: "PartialPass".to_string(),
        attempts: vec![
            make_attempt(1, Outcome::Pass, 1.0, "ok"),
            make_attempt(2, Outcome::InfraError, 1.0, ""),
        ],
        activation_expected: None,
        expect: None,
        prompt: None,
    };
    let res2 = make_results(vec![partial_pass], 5);
    let out2 = format_results(&res2, true, false);
    assert!(!out2.contains("aborted"));
    assert!(row_cells(&out2, "PartialPass")[1].starts_with("100%"));
}

#[test]
fn activation_cells_scoreboards_probes_and_builtin_skills() {
    let t = TaskResult {
        task_id: "t1".to_string(),
        task_name: "t".to_string(),
        attempts: vec![
            {
                let mut a = make_attempt(1, Outcome::Pass, 1.0, "");
                a.activated = Some(vec!["mine".to_string()]);
                a.activation_passed = Some(true);
                a
            },
            {
                let mut a = make_attempt(2, Outcome::Pass, 1.0, "");
                a.activated = Some(vec![]);
                a.activation_passed = Some(false);
                a
            },
            {
                let mut a = make_attempt(3, Outcome::Pass, 1.0, "");
                a.activated = Some(vec!["mine".to_string()]);
                a.activation_passed = Some(true);
                a
            },
        ],
        activation_expected: Some(vec!["mine".to_string()]),
        expect: None,
        prompt: None,
    };
    let cell = activation_cell(&t, 3, &Glyphs::UNICODE);
    assert_eq!(
        cell.plain_text().split_whitespace().collect::<Vec<_>>(),
        vec!["66.7%", "✓", "✗", "✓"]
    );
    assert!(!cell.plain_text().contains("mine"));

    // Timeout activation cell makes no claim (dash + unusable marks).
    let timed_out_task = TaskResult {
        task_id: "to".to_string(),
        task_name: "to".to_string(),
        attempts: vec![
            {
                let mut a = make_attempt(1, Outcome::Timeout, 1.0, "");
                a.activated = Some(vec!["sleeper".to_string()]);
                a.activation_passed = Some(false);
                a.assert_evidence = Some("timeout".to_string());
                a
            },
            {
                let mut a = make_attempt(2, Outcome::Timeout, 1.0, "");
                a.activated = Some(vec![]);
                a.activation_passed = Some(false);
                a
            },
        ],
        activation_expected: Some(vec!["sleeper".to_string()]),
        expect: None,
        prompt: None,
    };
    assert_eq!(
        activation_cell(&timed_out_task, 2, &Glyphs::UNICODE)
            .plain_text()
            .split_whitespace()
            .collect::<Vec<_>>(),
        vec!["—", "⊘", "⊘"]
    );
    // A timed-out attempt without an activation verdict shows "activated so far" and "error".
    let timed_out_unscored = TaskResult {
        task_id: "to2".to_string(),
        task_name: "to2".to_string(),
        attempts: vec![{
            let mut a = make_attempt(1, Outcome::Timeout, 1.0, "");
            a.activated = Some(vec!["sleeper".to_string()]);
            a.assert_evidence = Some("timeout".to_string());
            a
        }],
        activation_expected: Some(vec!["sleeper".to_string()]),
        expect: None,
        prompt: None,
    };
    let to_out = format_results(&make_results(vec![timed_out_unscored], 1), false, false);
    assert!(to_out.contains("activated so far"));
    assert!(to_out.contains("sleeper"));
    assert!(to_out.contains("    error"));
    assert!(!to_out.contains("    assert"));

    // Trigger-only probe run with built-in skill activation.
    let probe = TaskResult {
        task_id: "probe".to_string(),
        task_name: "Probe".to_string(),
        attempts: vec![
            {
                let mut a = make_attempt(1, Outcome::NotChecked, 1.0, "");
                a.activated = Some(vec![]);
                a.activation_passed = Some(true);
                a.builtin_activated = Some(vec!["claude-api".to_string()]);
                a
            },
            {
                let mut a = make_attempt(2, Outcome::NotChecked, 1.0, "");
                a.activated = Some(vec![]);
                a.activation_passed = Some(true);
                a.builtin_activated = Some(vec![]);
                a
            },
        ],
        activation_expected: Some(vec![]),
        expect: None,
        prompt: None,
    };
    let probe_res = make_results(vec![probe], 2);
    let probe_out = format_results(&probe_res, false, false);
    assert!(probe_out.contains("trigger probes only"));
    assert!(probe_out.contains("no execution checks"));
    assert!(!probe_out.contains("success"));
    assert!(probe_out.contains("100%  2/2 ✓"));
    assert!(probe_out
        .contains("built-in skills  claude-api 1/2  ship with claude-code · shown, not scored"));

    // Per-skill activation table with worst-first sorting.
    let mut act_res = make_results(vec![t], 3);
    act_res.aggregate.avg_activation_score = Some(0.733);
    act_res.aggregate.activation_per_skill = vec![
        SkillActivationStats {
            skill: "good".to_string(),
            total: 6,
            expected: 2,
            fired: 2,
            hits: 2,
        },
        SkillActivationStats {
            skill: "mine".to_string(),
            total: 6,
            expected: 2,
            fired: 4,
            hits: 2,
        },
    ];
    let act_out = format_results(&act_res, false, false);
    assert!(act_out.contains("activation per skill · worst first"));
    let pos_mine = act_out.find("│ mine ").unwrap();
    let pos_good = act_out.find("│ good ").unwrap();
    assert!(pos_mine < pos_good, "worst skill must appear first");
}

#[test]
fn pooled_count_agrees_vs_disagrees_with_average() {
    let make_scored = |name: &str, outs: &[Outcome]| TaskResult {
        task_id: name.to_string(),
        task_name: name.to_string(),
        attempts: outs
            .iter()
            .enumerate()
            .map(|(i, &o)| make_attempt(i + 1, o, 1.0, ""))
            .collect(),
        activation_expected: None,
        expect: None,
        prompt: None,
    };

    let agree = make_results(
        vec![
            make_scored("a", &[Outcome::Pass, Outcome::Pass]),
            make_scored("b", &[Outcome::Pass, Outcome::TaskFail]),
        ],
        2,
    );
    let agree_out = format_results(&agree, false, false);
    assert_eq!(row_cells(&agree_out, "Overall")[1], "75%  3/4 ✓");

    let disagree = make_results(
        vec![
            make_scored("a", &[Outcome::Pass, Outcome::Timeout, Outcome::Timeout]),
            make_scored("b", &[Outcome::Pass, Outcome::TaskFail, Outcome::TaskFail]),
        ],
        3,
    );
    let dis_out = format_results(&disagree, false, false);
    assert_eq!(row_cells(&dis_out, "Overall")[1], "66.7%  avg of 2");
    assert!(!dis_out.contains("2/4"));
}

#[test]
fn tokens_tool_time_mcp_ablated_and_hooks() {
    let att1 = {
        let mut a = make_attempt(1, Outcome::Pass, 20.0, "ok");
        a.usage = Some(TokenUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(0),
            cache_read_tokens: None,
            cache_creation_tokens: None,
        });
        a.tool_seconds = Some(8.0);
        a.transcript = Some(vec![
            TranscriptTurn {
                role: "tool_use".to_string(),
                content: String::new(),
                tool_name: Some("bash".to_string()),
                tool_input: None,
                tool_output: None,
                duration_seconds: Some(6.0),
            },
            TranscriptTurn {
                role: "tool_use".to_string(),
                content: String::new(),
                tool_name: Some("mcp__weather__forecast".to_string()),
                tool_input: None,
                tool_output: None,
                duration_seconds: Some(2.0),
            },
        ]);
        a
    };
    let att2 = {
        let mut a = make_attempt(2, Outcome::Timeout, 20.0, "");
        a.tool_seconds = Some(12.0);
        a.transcript = Some(vec![TranscriptTurn {
            role: "tool_use".to_string(),
            content: String::new(),
            tool_name: Some("bash".to_string()),
            tool_input: None,
            tool_output: None,
            duration_seconds: Some(12.0),
        }]);
        a
    };
    let att3 = {
        let mut a = make_attempt(3, Outcome::TaskFail, 15.0, "");
        a.retries = 2;
        a.transcript = Some(vec![TranscriptTurn {
            role: "tool_use".to_string(),
            content: String::new(),
            tool_name: Some("mcp__weather__forecast".to_string()),
            tool_input: None,
            tool_output: None,
            duration_seconds: None,
        }]);
        a
    };
    let task = TaskResult {
        task_id: "t1".to_string(),
        task_name: "alpha".to_string(),
        attempts: vec![att1, att2, att3],
        activation_expected: None,
        expect: None,
        prompt: None,
    };
    let mut res = make_results(vec![task], 3);
    res.run.mcp_servers = Some(vec!["weather".to_string()]);
    res.run.hook_failures = vec![HookFailure {
        task_id: "t1".to_string(),
        attempt: 4,
        phase: HookPhase::Cleanup,
        exit_code: 9,
        output: "database teardown failed".to_string(),
    }];

    let quiet = format_results(&res, false, false);
    assert!(quiet.contains("tokens  1.0M in / 0 out"));
    assert!(quiet.contains("tool time  20s · 8.0s per attempt · 50% of wall  part of wall"));
    assert!(quiet.contains("throttled  2 retries across 1 attempt  wall excludes the waiting"));
    assert!(quiet.contains("cleanup hook exited 9  alpha · attempt 4  database teardown failed"));
    assert!(quiet.contains("MCP servers  tool calls, from transcripts"));
    assert!(quiet.contains("weather"));
    assert!(quiet.contains("20.0s (12.0s tools)"));
    assert!(!quiet.contains("per-call sums"));

    let verbose = format_results(&res, true, false);
    assert!(verbose.contains("Tools  per-call sums, from transcripts · slowest first"));
    assert_eq!(
        row_cells(&verbose, "bash"),
        vec!["bash", "2", "18.0s", "9.0s"]
    );
    assert_eq!(
        row_cells(&verbose, "mcp__weather__forecast"),
        vec!["mcp__weather__forecast", "1/2", "2.0s", "2.0s"]
    );
    assert!(verbose.contains("20.0s (8.0s tools)"));
    let att3_line = verbose.lines().find(|ln| ln.contains("attempt 3")).unwrap();
    assert!(!att3_line.contains("tools)"));

    // report_to_json includes usage_totals and transcript durations.
    let json_str = report_to_json(&res);
    let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
    let u = &parsed["usage_totals"];
    assert_eq!(u["tool_seconds"], 20.0);
    assert_eq!(u["usable_tool_seconds"], 8.0);
    assert_eq!(u["unusable_tool_seconds"], 12.0);
    assert_eq!(u["tool_timed_attempts"], 2);
    assert_eq!(u["usable_tool_timed_attempts"], 1);
    assert_eq!(u["tool_timed_wall_seconds"], 40.0);
    assert_eq!(u["tool_per_attempt"], 8.0);
    assert_eq!(u["tool_share"], 0.5);
}

#[test]
fn ablated_skills_and_server_ablation_and_cheat_with_cleanup_hook() {
    // Skill ablation shows observed-only table + dormant 0/1 + removed.
    let mut a = make_attempt(1, Outcome::Pass, 3.0, "done");
    a.activated = Some(vec!["keeper".to_string()]);
    let mut res = make_results(
        vec![TaskResult {
            task_id: "t1".to_string(),
            task_name: "alpha".to_string(),
            attempts: vec![a],
            activation_expected: Some(vec!["keeper".to_string()]),
            expect: None,
            prompt: None,
        }],
        1,
    );
    res.run.ablated = vec!["subject".to_string()];
    res.skill_snapshots = vec![
        make_skill_snapshot("keeper", "path", "h1", None),
        make_skill_snapshot("dormant", "path", "h2", None),
    ];
    let out = format_results(&res, false, false);
    assert!(out.contains("without subject"));
    assert!(out.contains("observed, not scored"));
    assert!(out.contains("observed only"));
    assert!(out.contains("keeper"));
    assert!(out.contains("1/1"));
    assert!(out.contains("dormant"));
    assert!(out.contains("0/1"));
    assert!(out.contains("removed"));

    // Server ablation keeps activation column & verdicts.
    let mut srv_att = make_attempt(1, Outcome::Pass, 3.0, "done");
    srv_att.activated = Some(vec!["keeper".to_string()]);
    srv_att.activation_passed = Some(true);
    let mut srv_res = make_results(
        vec![TaskResult {
            task_id: "t1".to_string(),
            task_name: "alpha".to_string(),
            attempts: vec![srv_att],
            activation_expected: Some(vec!["keeper".to_string()]),
            expect: None,
            prompt: None,
        }],
        1,
    );
    srv_res.run.ablated = vec!["mcp:weather".to_string()];
    let srv_out = format_results(&srv_res, false, false);
    assert!(srv_out.contains("without mcp:weather"));
    assert!(!srv_out.contains("observed, not scored"));
    assert_eq!(row_cells(&srv_out, "alpha")[2], "100%  ✓");
    assert_eq!(row_cells(&srv_out, "Overall")[2], "100%  1/1 ✓");

    // Cheat remains visible alongside a cleanup hook failure.
    let mut cheat_att = make_attempt(1, Outcome::Cheat, 0.1, "");
    cheat_att.cheat_evidence = vec!["read secret.txt".to_string()];
    let hf = HookFailure {
        task_id: "t1".to_string(),
        attempt: 1,
        phase: HookPhase::Cleanup,
        exit_code: 9,
        output: String::new(),
    };
    cheat_att.hook_failures = vec![hf.clone()];
    let mut cheat_res = make_results(
        vec![TaskResult {
            task_id: "t1".to_string(),
            task_name: "Cheat".to_string(),
            attempts: vec![cheat_att],
            activation_expected: None,
            expect: None,
            prompt: None,
        }],
        1,
    );
    cheat_res.run.hook_failures = vec![hf];
    let cheat_out = format_results(&cheat_res, false, false);
    assert!(cheat_out.contains("cleanup hook exited 9"));
    assert!(cheat_out.contains("output in the task's panel"));
    assert!(cheat_out.contains("1 cheat  Cheat"));
    assert!(cheat_out
        .lines()
        .find(|ln| ln.contains("Cheat") && ln.contains('│'))
        .unwrap()
        .contains('⚠'));
}

// ---------------------------------------------------------------------------
// Comparison rendering (`format_comparison`) & JSON (`comparison_to_json`)
// ---------------------------------------------------------------------------

#[test]
fn comparison_table_usage_regressions_drift_activation_and_json() {
    let make_side =
        |passes: usize, toks: u64, dur: f64, act_pass: bool, path_hash: &str, git_sha: &str| {
            let atts: Vec<AttemptRecord> = (1..=4)
                .map(|n| {
                    let mut a = make_attempt(
                        n,
                        if n <= passes {
                            Outcome::Pass
                        } else {
                            Outcome::TaskFail
                        },
                        dur,
                        "ok",
                    );
                    a.usage = Some(TokenUsage {
                        input_tokens: Some(toks),
                        output_tokens: Some(0),
                        cache_read_tokens: None,
                        cache_creation_tokens: None,
                    });
                    a.activated = Some(if act_pass {
                        vec!["local-skill".to_string()]
                    } else {
                        vec![]
                    });
                    a.activation_passed = Some(act_pass);
                    a.tool_seconds = Some(dur / 2.0);
                    a
                })
                .collect();
            let mut r = make_results(
                vec![TaskResult {
                    task_id: "t1".to_string(),
                    task_name: "One".to_string(),
                    attempts: atts,
                    activation_expected: Some(vec!["local-skill".to_string()]),
                    expect: None,
                    prompt: None,
                }],
                4,
            );
            r.skill_snapshots = vec![
                make_skill_snapshot("local-skill", "path", path_hash, None),
                make_skill_snapshot("dep-skill", "git", git_sha, Some(git_sha)),
            ];
            r
        };

    let a = make_side(4, 1000, 10.0, true, "aaaaaaa", "1111111");
    let b = make_side(1, 600, 6.0, false, "bbbbbbb", "2222222");
    let comp = diff_runs(&a, &b).unwrap();

    let out = format_comparison(&comp, true, false);
    assert_eq!(
        row_cells(&out, "One"),
        vec!["One", "100%  ✓ ✓ ✓ ✓", "25%  ✓ ✗ ✗ ✗", "-75 pp"]
    );
    assert_eq!(
        row_cells(&out, "Tokens"),
        vec!["Tokens", "4K  1K each", "2K  600 each", "-40%"]
    );
    assert_eq!(
        row_cells(&out, "Wall"),
        vec!["Wall", "40s  10.0s each", "24s  6.0s each", "-40%"]
    );
    assert_eq!(
        row_cells(&out, "Tools"),
        vec!["Tools", "20s  5.0s each", "12s  3.0s each", "-40%"]
    );
    assert!(out.contains("Secondary metrics"));
    assert!(out.contains("Activation  per task · a separate scoreboard from success"));
    assert!(out.contains("1 regression  One"));
    assert!(out.contains("1 activation regression  One"));
    let path_drift = comp
        .skill_drift
        .iter()
        .find(|d| d.name == "local-skill")
        .unwrap();
    assert!(out.contains(&format!(
        "local-skill edited  {} → {}  path source · the change under test",
        path_drift.a_ref, path_drift.b_ref
    )));
    assert!(out.contains("dep-skill changed between runs"));

    // JSON parity includes all computed fields.
    let json_str = comparison_to_json(&comp);
    let v: serde_json::Value = serde_json::from_str(&json_str).unwrap();
    assert_eq!(v["a_matched_avg"], 1.0);
    assert_eq!(v["b_matched_avg"], 0.25);
    assert_eq!(v["aggregate_delta"], -0.75);
    assert_eq!(v["has_regression"], true);
    assert_eq!(v["regressions"], serde_json::json!(["One"]));
    assert_eq!(v["has_activation_regression"], true);
    assert_eq!(v["token_delta"], -1600);
    assert_eq!(v["wall_delta"], -16.0);
    assert_eq!(v["tool_delta"], -8.0);
}

#[test]
fn comparison_judge_header_ablation_labels_and_unchanged_activation() {
    let make_judge_run = |jb: &str, jm: Option<&str>, jv: Option<&str>, graded: bool| {
        let mut r = make_results(vec![make_task("t1", true, "ok")], 1);
        r.run.judge_backend = Some(jb.to_string());
        r.run.judge_model = jm.map(str::to_string);
        r.run.judge_cli_version = jv.map(str::to_string);
        if graded {
            r.task_results[0].attempts[0].judge_seconds = Some(1.2);
        }
        r
    };

    // Neither judged -> no judge row.
    let c_none = diff_runs(
        &make_judge_run("pi", None, Some("1.4.0"), false),
        &make_judge_run("claude-code", Some("opus"), None, false),
    )
    .unwrap();
    let out_none = format_comparison(&c_none, false, false);
    assert!(!out_none
        .lines()
        .any(|ln| ln.trim_start().starts_with("judge")));

    // One side judged -> "none" on unjudged side, never "unknown".
    let c_one = diff_runs(
        &make_judge_run("pi", None, None, false),
        &make_judge_run("claude-code", Some("opus"), Some("2.1.0"), true),
    )
    .unwrap();
    let out_one = format_comparison(&c_one, false, false);
    assert_eq!(
        header_row(&out_one, "judge")
            .split_whitespace()
            .collect::<Vec<_>>(),
        vec!["judge", "none", "claude-code", "·", "opus"]
    );
    assert_eq!(
        header_row(&out_one, "judge cli")
            .split_whitespace()
            .collect::<Vec<_>>(),
        vec!["judge", "cli", "none", "2.1.0"]
    );
    assert!(!header_row(&out_one, "judge cli").contains("unknown"));

    // Both judged with different judges -> warns "judges differ" and shows "unknown".
    let c_both = diff_runs(
        &make_judge_run("pi", None, None, true),
        &make_judge_run("claude-code", Some("opus"), Some("2.1.0"), true),
    )
    .unwrap();
    let out_both = format_comparison(&c_both, false, false);
    assert!(out_both.contains("judges differ"));
    assert_eq!(
        header_row(&out_both, "judge cli")
            .split_whitespace()
            .collect::<Vec<_>>(),
        vec!["judge", "cli", "unknown", "2.1.0"]
    );

    // Ablation labels + unchanged activation collapses to single heading.
    let mut full = make_results(vec![make_task("t1", true, "ok")], 1);
    full.task_results[0].activation_expected = Some(vec!["mine".to_string()]);
    full.task_results[0].attempts[0].activated = Some(vec!["mine".to_string()]);
    full.task_results[0].attempts[0].activation_passed = Some(true);
    full.skill_snapshots = vec![make_skill_snapshot("mine", "path", "h1", None)];
    full.run.mcp_servers = Some(vec![]);

    let mut bare = full.clone();
    bare.skill_snapshots = vec![];
    bare.run.ablated = vec!["mine".to_string()];

    let comp_abl = diff_runs(&bare, &full).unwrap();
    let out_abl = format_comparison(&comp_abl, false, false);
    assert!(out_abl.contains("without any skills or servers"));
    assert!(out_abl.contains("with mine"));
    assert!(out_abl.contains("100% on both sides · unchanged on 1 task"));
}

#[test]
fn color_mode_ascii_fallback_and_reusable_table_panel_helpers() {
    let res = make_results(vec![make_task("t1", false, "boom")], 1);

    let plain = format_results(&res, false, false);
    assert!(!plain.contains('\x1b'));

    let colored = format_results(&res, false, true);
    assert!(colored.contains('\x1b'));

    let ascii = format_results_with(
        &res,
        false,
        &RenderOptions {
            color: false,
            unicode: false,
            width: 100,
        },
    );
    assert!(ascii.contains("+--"));
    assert!(ascii.contains("0%  x"));
    assert!(!ascii.contains('╭'));
    assert!(!ascii.contains('✓'));

    // Reusable box table & panel helpers for list/validate/diagnosis commands.
    let table = render_box_table(
        &[TableColumn::left("Spec"), TableColumn::right("Runs")],
        &[vec![StyledText::plain("demo"), StyledText::plain("3")]],
        &[],
        &RenderOptions::plain(),
    );
    assert!(table.contains("╭"));
    assert_eq!(row_cells(&table, "demo"), vec!["demo", "3"]);

    let panel = render_panel(
        &StyledText::plain("Spec body details"),
        Some(&StyledText::styled(" ✓ Spec is valid ", Style::BoldGreen)),
        Style::Green,
        &RenderOptions::plain(),
    );
    assert!(panel.contains("✓ Spec is valid"));
    assert!(panel.contains("Spec body details"));

    // ASCII comparison fallback uses "delta" and "->".
    let a = make_results(vec![make_task("t1", true, "ok")], 1);
    let mut b = make_results(vec![make_task("t1", false, "no")], 1);
    b.run.spec = "other-spec".to_string();
    let comp = diff_runs(&a, &b).unwrap();
    let ascii_cmp = format_comparison_with(
        &comp,
        false,
        &RenderOptions {
            color: false,
            unicode: false,
            width: 100,
        },
    );
    assert!(ascii_cmp.contains("test-spec -> other-spec"));
    assert!(ascii_cmp.contains("delta"));
}

#[test]
fn interrupted_user_customizations_dormant_skills_zero_tasks_and_panel_details() {
    // Zero-task run says "no usable attempts", not "no execution checks".
    let empty = make_results(vec![], 1);
    let empty_out = format_results(&empty, false, false);
    assert!(row_cells(&empty_out, "Overall")[1].contains("no usable attempts"));
    assert!(!empty_out.contains("no execution checks"));

    // Setup variants + interrupted status + dormant skills + user MCP server.
    let mut probe = TaskResult {
        task_id: "probe".to_string(),
        task_name: "Probe".to_string(),
        attempts: vec![
            {
                let mut a = make_attempt(1, Outcome::NotChecked, 1.0, "see [bold]x[/] and [/dim]");
                a.activated = Some(vec!["other".to_string()]);
                a.activation_passed = Some(false);
                a.transcript = Some(vec![TranscriptTurn {
                    role: "tool_use".to_string(),
                    content: String::new(),
                    tool_name: Some("mcp__user_srv__ping".to_string()),
                    tool_input: None,
                    tool_output: None,
                    duration_seconds: Some(0.05),
                }]);
                a
            },
            {
                let mut a = make_attempt(2, Outcome::NotChecked, 1.0, "");
                a.activated = Some(vec!["wanted".to_string()]);
                a.activation_passed = Some(true);
                a
            },
        ],
        activation_expected: Some(vec!["wanted".to_string()]),
        expect: None,
        prompt: None,
    };
    let mut res = make_results(vec![probe.clone()], 4);
    res.run.interrupted = true;
    res.run.user_customizations = true;
    res.run.loaded_user_customizations =
        Some(vec!["mcp:user_srv".to_string(), "my-plugin".to_string()]);
    res.aggregate.activation_per_skill = vec![
        SkillActivationStats {
            skill: "wanted".to_string(),
            total: 2,
            expected: 2,
            fired: 1,
            hits: 1,
        },
        SkillActivationStats {
            skill: "sleepy".to_string(),
            total: 2,
            expected: 0,
            fired: 0,
            hits: 0,
        },
    ];
    let out = format_results(&res, false, false);
    assert!(out.contains("interrupted  2 of 4 attempts ran · scored over those"));
    assert!(out.contains("with user customizations  mcp:user_srv, my-plugin"));
    assert!(out.contains("never wanted, never fired  sleepy  no probe exercises them"));
    assert!(out.contains("user_srv  user"));
    assert!(out.contains("✗ attempt 1"));
    assert!(out.contains("✓ attempt 2"));
    assert!(out.contains("see [bold]x[/] and [/dim]"));

    // Setup variants: None -> "not listed by this backend", Some([]) -> "none found".
    res.run.loaded_user_customizations = None;
    assert!(format_results(&res, false, false).contains("not listed by this backend"));
    res.run.loaded_user_customizations = Some(vec![]);
    assert!(format_results(&res, false, false).contains("none found"));

    // Long output inside panel preserves all 500 tail chars even when folded.
    let tail = format!("{}TAIL", "z".repeat(OUTPUT_TRUNCATE_AT - 4));
    probe.attempts[0].output = format!("DISCARDED{}{tail}", "a".repeat(200));
    let long_out = format_results(&make_results(vec![probe], 2), false, false);
    assert!(long_out.contains("truncated"));
    assert!(!long_out.contains("DISCARDED"));
    assert!(long_out.contains("TAIL"));
    assert_eq!(
        long_out
            .split_once("truncated")
            .unwrap()
            .1
            .chars()
            .filter(|&c| c == 'z')
            .count(),
        OUTPUT_TRUNCATE_AT - 4
    );
}

#[test]
fn comparison_unmatched_unmeasured_probes_and_shortened_warnings() {
    let mut a = make_results(
        vec![
            make_task("only-a", true, "ok"),
            TaskResult {
                task_id: "unm".to_string(),
                task_name: "Unmeasured".to_string(),
                attempts: vec![make_attempt(1, Outcome::Timeout, 5.0, "")],
                activation_expected: None,
                expect: None,
                prompt: None,
            },
            TaskResult {
                task_id: "pr".to_string(),
                task_name: "ProbeTask".to_string(),
                attempts: vec![make_attempt(1, Outcome::NotChecked, 1.0, "")],
                activation_expected: None,
                expect: None,
                prompt: None,
            },
        ],
        1,
    );
    a.run.interrupted = true;
    a.run.user_customizations = true;
    a.run.loaded_user_customizations = Some(vec!["p1".to_string()]);
    a.run.mcp_servers = Some(vec!["srv-a".to_string()]);
    a.skill_snapshots = vec![make_skill_snapshot("skill-a", "path", "h1", None)];

    let mut b = make_results(
        vec![
            make_task("only-b", true, "ok"),
            make_task("unm", true, "ok"),
            TaskResult {
                task_id: "pr".to_string(),
                task_name: "ProbeTask".to_string(),
                attempts: vec![make_attempt(1, Outcome::NotChecked, 1.0, "")],
                activation_expected: None,
                expect: None,
                prompt: None,
            },
        ],
        1,
    );
    b.task_results[1].task_name = "Unmeasured".to_string();
    b.run.spec = "spec-b".to_string();
    b.run.user_customizations = true;
    b.run.loaded_user_customizations = Some(vec!["p2".to_string()]);
    b.run.mcp_servers = Some(vec!["srv-b".to_string()]);
    b.skill_snapshots = vec![make_skill_snapshot("skill-b", "path", "h2", None)];

    let comp = diff_runs(&a, &b).unwrap();
    let out = format_comparison(&comp, false, false);
    assert!(out.contains("interrupted"));
    assert!(out.contains("no task measured on both sides"));
    assert!(out.contains("probe"));
    assert!(out.contains("1 unmeasured  Unmeasured  excluded from the success average"));
    assert!(out.contains("unmatched  only in A: Task only-a   only in B: Task only-b"));
    assert!(out.contains("specs differ"));
    assert!(out.contains("skills differ"));
    assert!(out.contains("MCP servers differ"));
    assert!(out.contains("setups differ"));
}

#[test]
fn comparison_unknown_model_flags_header_and_warning() {
    let mk = |backend: &str, model: Option<&str>| {
        let mut r = make_results(vec![make_task("t1", true, "ok")], 1);
        r.run.backend = backend.to_string();
        r.run.model = model.map(str::to_string);
        r
    };

    // Both unknown -> header shows "unknown model" on both sides (never "same") and warns.
    let comp_both = diff_runs(&mk("antigravity", None), &mk("antigravity", None)).unwrap();
    assert!(comp_both.unknown_model);
    let out_both = format_comparison(&comp_both, false, false);
    let eng_both = header_row(&out_both, "engine");
    assert_eq!(eng_both.matches("unknown model").count(), 2, "{eng_both}");
    assert!(!eng_both.contains("same"), "{eng_both}");
    assert!(out_both.contains("A and B did not record a model"));
    assert!(out_both.contains("the two runs may have used different models"));
    let json_both: serde_json::Value =
        serde_json::from_str(&comparison_to_json(&comp_both)).unwrap();
    assert_eq!(json_both["unknown_model"], true);

    // One unknown -> shows unknown model beside concrete model and warns.
    let comp_one = diff_runs(
        &mk("antigravity", None),
        &mk("antigravity", Some("gemini-4-neon-high")),
    )
    .unwrap();
    let out_one = format_comparison(&comp_one, false, false);
    let eng_one = header_row(&out_one, "engine");
    assert!(eng_one.contains("antigravity · unknown model"), "{eng_one}");
    assert!(
        eng_one.contains("antigravity · gemini-4-neon-high"),
        "{eng_one}"
    );
    assert!(out_one.contains("A did not record a model"));

    // Both known -> collapses to "same", no unknown-model warning.
    let comp_known = diff_runs(
        &mk("antigravity", Some("gemini-4-neon-high")),
        &mk("antigravity", Some("gemini-4-neon-high")),
    )
    .unwrap();
    assert!(!comp_known.unknown_model);
    let out_known = format_comparison(&comp_known, false, false);
    let eng_known = header_row(&out_known, "engine");
    assert!(
        eng_known.contains("antigravity · gemini-4-neon-high"),
        "{eng_known}"
    );
    assert!(eng_known.contains("same"), "{eng_known}");
    assert!(!out_known.contains("did not record a model"));
    let json_known: serde_json::Value =
        serde_json::from_str(&comparison_to_json(&comp_known)).unwrap();
    assert_eq!(json_known["unknown_model"], false);
}
