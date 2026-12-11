//! Unit tests for failure diagnosis (`commands::diagnosis`) and engine resolution (`commands::engine`).

use caliper_cli::commands::diagnosis::{
    diagnose, format_diagnosis, render_diagnosis_to, CliError, CommandError, ExitCode,
};
use caliper_cli::commands::engine::{
    check_assert_python_with, check_judge_cli_with, resolve_engine, Engine,
};
use caliper_cli::reporter::RenderOptions;
use caliper_core::{parse_spec_str, AggregateScore, RunMeta, RunResults, SpecError};
use caliper_domain::{IncomparableRunsError, SpendingCapReached};
use caliper_harness::{HarnessError, Judge, RunAborted};
use caliper_runtime::{AblationError, SkillResolutionError, UnreadableRun, UnusableResultsRoot};
use chrono::Utc;
use std::path::PathBuf;

fn sample_results() -> RunResults {
    RunResults {
        run: RunMeta {
            spec: "demo".to_string(),
            timestamp: Utc::now(),
            k: 1,
            backend: "claude-code".to_string(),
            model: None,
            effort: None,
            effort_source: None,
            era: None,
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
        },
        skill_snapshots: Vec::new(),
        task_results: Vec::new(),
        aggregate: AggregateScore {
            avg_score: 0.0,
            scored_tasks: 0,
            per_task: Vec::new(),
            avg_activation_score: None,
            activation_tasks: 0,
            activation_asserted: 0,
            activation_per_skill: Vec::new(),
        },
    }
}

// ---------------------------------------------------------------------------
// Diagnosis tests (parity with tests/test_diagnosis.py)
// ---------------------------------------------------------------------------

#[test]
fn exit_codes_match_contract() {
    assert_eq!(ExitCode::Ok.code(), 0);
    assert_eq!(ExitCode::BadInput.code(), 1);
    assert_eq!(ExitCode::CannotRun.code(), 2);
    assert_eq!(ExitCode::BarNotMet.code(), 3);
    assert_eq!(ExitCode::Interrupted.code(), 130);
}

#[test]
fn bad_input_and_cannot_run_command_errors() {
    let bad = diagnose(&CommandError::bad_input("File not found: x").into());
    assert_eq!(bad.code, ExitCode::BadInput);
    assert_eq!(bad.body, "File not found: x");
    assert_eq!(bad.title, None);

    let cant = diagnose(&CommandError::cannot_run("The flag is retired").into());
    assert_eq!(cant.code, ExitCode::CannotRun);
    assert_eq!(cant.body, "The flag is retired");
}

#[test]
fn skill_resolution_and_ablation_errors_are_bad_input_with_distinct_titles() {
    let skill = diagnose(&SkillResolutionError::new("no such skill").into());
    assert_eq!(skill.code, ExitCode::BadInput);
    assert_eq!(skill.body, "no such skill");
    assert_eq!(skill.title.as_deref(), Some("Invalid skills"));

    let ablation = diagnose(&AblationError("ambiguous".to_string()).into());
    assert_eq!(ablation.code, ExitCode::BadInput);
    assert_eq!(ablation.body, "ambiguous");
    assert_eq!(ablation.title.as_deref(), Some("Invalid ablation"));

    // AblationError converted into SkillResolutionError retains its title too.
    let via_skill: SkillResolutionError = AblationError("ambiguous".to_string()).into();
    let diag = diagnose(&via_skill.into());
    assert_eq!(diag.code, ExitCode::BadInput);
    assert_eq!(diag.title.as_deref(), Some("Invalid ablation"));
}

#[test]
fn spec_and_runstore_and_compare_error_mappings() {
    let validation = diagnose(&SpecError::Validation("bad field".to_string()).into());
    assert_eq!(validation.code, ExitCode::BadInput);
    assert_eq!(validation.title.as_deref(), Some("Validation failed"));

    let unreadable_spec = diagnose(&SpecError::Unreadable("the spec is empty".to_string()).into());
    assert_eq!(unreadable_spec.code, ExitCode::BadInput);
    assert_eq!(unreadable_spec.body, "Invalid spec: the spec is empty");
    assert_eq!(unreadable_spec.title, None);

    let unreadable_run =
        diagnose(&UnreadableRun::new(PathBuf::from("demo/2026-01-01.json"), "not json").into());
    assert_eq!(unreadable_run.code, ExitCode::BadInput);
    assert_eq!(unreadable_run.title, None);
    assert!(unreadable_run
        .body
        .starts_with("Error parsing results: demo/2026-01-01.json: not json"));

    let incomparable = diagnose(&IncomparableRunsError("different eras".to_string()).into());
    assert_eq!(incomparable.code, ExitCode::BadInput);
    assert_eq!(incomparable.title.as_deref(), Some("Refusing to compare"));

    let unusable_root = diagnose(&UnusableResultsRoot(".caliper/results is a file".into()).into());
    assert_eq!(unusable_root.code, ExitCode::CannotRun);
    assert_eq!(unusable_root.title.as_deref(), Some("Cannot save runs"));
}

#[test]
fn harness_spending_cap_login_and_aborted_run_diagnoses() {
    let cfg = diagnose(&HarnessError::config("claude CLI not found").into());
    assert_eq!(cfg.code, ExitCode::CannotRun);
    assert_eq!(cfg.title.as_deref(), Some("Backend configuration error"));

    let login = HarnessError::login_required(
        "expired",
        "codex",
        Some(vec!["codex".into(), "login".into()]),
    );
    let login_diag = diagnose(&login.clone().into());
    assert_eq!(login_diag.code, ExitCode::CannotRun);
    assert_eq!(login_diag.title.as_deref(), Some("Not logged in"));

    let aborted_login = RunAborted {
        cause: login,
        results: sample_results(),
    };
    let aborted_login_diag = diagnose(&aborted_login.into());
    assert_eq!(aborted_login_diag.code, ExitCode::CannotRun);
    assert_eq!(
        aborted_login_diag.title.as_deref(),
        Some("Run stopped: Not logged in")
    );

    let cap = diagnose(&SpendingCapReached("out of credit".to_string()).into());
    assert_eq!(cap.code, ExitCode::CannotRun);
    assert_eq!(cap.title.as_deref(), Some("Spending cap reached"));

    let aborted_cap = RunAborted {
        cause: HarnessError::SpendingCap(SpendingCapReached("out of credit".to_string())),
        results: sample_results(),
    };
    let aborted_cap_diag = diagnose(&aborted_cap.into());
    assert_eq!(aborted_cap_diag.code, ExitCode::CannotRun);
    assert_eq!(
        aborted_cap_diag.title.as_deref(),
        Some("Run stopped: Spending cap reached")
    );
    assert_eq!(aborted_cap_diag.body, "out of credit");

    let aborted_cfg = RunAborted {
        cause: HarnessError::config("expired"),
        results: sample_results(),
    };
    assert_eq!(
        diagnose(&aborted_cfg.into()).title.as_deref(),
        Some("Run stopped: Backend configuration error")
    );

    let unexpected = diagnose(&CliError::Unexpected("boom".to_string()));
    assert_eq!(unexpected.code, ExitCode::CannotRun);
    assert_eq!(unexpected.title.as_deref(), Some("Unexpected error"));
}

#[test]
fn rendering_titled_panel_untitled_line_and_literal_markup() {
    let opts = RenderOptions::plain();

    let mut out = Vec::new();
    let code = render_diagnosis_to(
        &CommandError::bad_input_titled("body", "Validation failed").into(),
        &mut out,
        &opts,
    );
    assert_eq!(code, ExitCode::BadInput);
    let rendered = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = rendered.lines().collect();
    assert!(lines[0].contains("Validation failed"));
    assert!(lines[0].starts_with('╭'));
    assert!(lines[1].starts_with("│ body"));
    assert!(lines.last().unwrap().starts_with('╰'));

    let mut out2 = Vec::new();
    let code2 = render_diagnosis_to(
        &CommandError::bad_input("File not found: x").into(),
        &mut out2,
        &opts,
    );
    assert_eq!(code2, ExitCode::BadInput);
    assert_eq!(
        String::from_utf8(out2).unwrap(),
        "Error: File not found: x\n"
    );

    // Bodies with bracket markup stay literal in both titled and untitled renders.
    for title in [None, Some("Validation failed")] {
        let err = match title {
            Some(t) => {
                CommandError::bad_input_titled("unknown key bad[/broken] in [bold]x[/bold]", t)
            }
            None => CommandError::bad_input("unknown key bad[/broken] in [bold]x[/bold]"),
        };
        let d = diagnose(&err.into());
        let text = format_diagnosis(&d, &opts);
        assert!(text.contains("bad[/broken]"), "in:\n{text}");
        assert!(text.contains("[bold]x[/bold]"), "in:\n{text}");
    }
}

// ---------------------------------------------------------------------------
// Engine tests (parity with tests/test_engine.py)
// ---------------------------------------------------------------------------

#[test]
fn judge_follows_skill_backend_unless_named() {
    let cases = [
        (
            None,
            None,
            Engine {
                backend: "claude-code".into(),
                model: None,
                judge_backend: "claude-code".into(),
                judge_model: None,
                judge_named: false,
                effort: None,
                judge_effort: None,
            },
        ),
        (
            Some("codex:gpt-5-codex"),
            None,
            Engine {
                backend: "codex".into(),
                model: Some("gpt-5-codex".into()),
                judge_backend: "codex".into(),
                judge_model: None,
                judge_named: false,
                effort: None,
                judge_effort: None,
            },
        ),
        (
            Some("codex"),
            Some("pi:m"),
            Engine {
                backend: "codex".into(),
                model: None,
                judge_backend: "pi".into(),
                judge_model: Some("m".into()),
                judge_named: true,
                effort: None,
                judge_effort: None,
            },
        ),
        (
            Some("codex"),
            Some("opus"),
            Engine {
                backend: "codex".into(),
                model: None,
                judge_backend: "claude-code".into(),
                judge_model: Some("opus".into()),
                judge_named: true,
                effort: None,
                judge_effort: None,
            },
        ),
        (
            Some("opus"),
            None,
            Engine {
                backend: "claude-code".into(),
                model: Some("opus".into()),
                judge_backend: "claude-code".into(),
                judge_model: None,
                judge_named: false,
                effort: None,
                judge_effort: None,
            },
        ),
        (
            Some("claude"),
            None,
            Engine {
                backend: "claude-code".into(),
                model: None,
                judge_backend: "claude-code".into(),
                judge_model: None,
                judge_named: false,
                effort: None,
                judge_effort: None,
            },
        ),
    ];

    for (model, judge_model, expected) in cases {
        assert_eq!(resolve_engine(model, judge_model).unwrap(), expected);
    }
}

#[test]
fn unknown_backend_names_flag_and_known_backends() {
    for (model, judge_model, flag) in [
        (Some("foo:bar"), None, "--model"),
        (None, Some("bogus:x"), "--judge-model"),
    ] {
        let err = resolve_engine(model, judge_model).unwrap_err();
        assert_eq!(err.code, ExitCode::CannotRun);
        assert_eq!(err.title.as_deref(), Some("Unknown backend"));
        assert!(err.body.contains(&format!("in {flag}")));
        assert!(err
            .body
            .contains("Known backends: antigravity, claude-code, codex, hermes, opencode, pi."));
    }
}

#[test]
fn effort_resolution_and_validation() {
    let eng = resolve_engine(
        Some("codex:gpt-5.6-sol@high"),
        Some("claude-code:sonnet@low"),
    )
    .unwrap();
    assert_eq!(eng.effort.as_deref(), Some("high"));
    assert_eq!(eng.judge_effort.as_deref(), Some("low"));

    let followed = resolve_engine(Some("codex@high"), None).unwrap();
    assert_eq!(followed.judge_backend, "codex");
    assert_eq!(followed.judge_effort, None);

    // Refused effort levels.
    let refused = [
        (Some("claude-code@ultra"), None, "--model", "claude-code"),
        (Some("claude-code@turbo"), None, "--model", "claude-code"),
        (None, Some("pi:sonnet@ultra"), "--judge-model", "pi"),
        (Some("opencode@bogus"), None, "--model", "opencode"),
        (
            Some("opencode:openai/gpt-5.6-terra-fast@ultra"),
            None,
            "--model",
            "opencode",
        ),
        (None, Some("opencode@bogus"), "--judge-model", "opencode"),
        (
            None,
            Some("opencode:openai/gpt-5.6-terra-fast@ultra"),
            "--judge-model",
            "opencode",
        ),
    ];
    for (model, judge_model, flag, backend) in refused {
        let err = resolve_engine(model, judge_model).unwrap_err();
        assert_eq!(err.code, ExitCode::CannotRun);
        assert_eq!(err.title.as_deref(), Some("Unknown effort"));
        assert!(err.body.contains(&format!("{backend} has no effort level")));
        assert!(err.body.contains(&format!("(in {flag})")));
        assert!(err
            .body
            .contains(&format!("Pass {flag} {backend}[:<model>]@<level>")));
    }

    // Accepted efforts.
    assert_eq!(
        resolve_engine(Some("hermes@ultra"), None)
            .unwrap()
            .effort
            .as_deref(),
        Some("ultra")
    );
    for level in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
        assert_eq!(
            resolve_engine(Some(&format!("opencode@{level}")), None)
                .unwrap()
                .effort
                .as_deref(),
            Some(level)
        );
        assert_eq!(
            resolve_engine(Some(&format!("opencode:openai/gpt-6-luna@{level}")), None)
                .unwrap()
                .effort
                .as_deref(),
            Some(level)
        );
    }
    assert_eq!(
        resolve_engine(Some("codex@turbo"), None)
            .unwrap()
            .effort
            .as_deref(),
        Some("turbo")
    );
}

#[test]
fn pi_effort_as_model_suffix_refused_while_non_effort_colon_kept() {
    for (model, judge_model, flag) in [
        (Some("pi:sonnet:high"), None, "--model"),
        (Some("codex"), Some("pi:anthropic/x:low"), "--judge-model"),
    ] {
        let err = resolve_engine(model, judge_model).unwrap_err();
        assert_eq!(err.code, ExitCode::CannotRun);
        assert_eq!(err.title.as_deref(), Some("Effort as a model suffix"));
        assert!(err.body.contains('@'));
        assert!(err.body.contains(flag));
    }

    assert_eq!(
        resolve_engine(Some("pi:openrouter/x:free"), None)
            .unwrap()
            .model
            .as_deref(),
        Some("openrouter/x:free")
    );
}

#[test]
fn check_judge_cli_messages_match_python_word_for_word() {
    let expect_spec = parse_spec_str(
        "tasks:\n  - {name: t, prompt: p, expect: it worked}\n",
        None,
    )
    .unwrap();
    let assert_spec = parse_spec_str(
        "tasks:\n  - {name: t, prompt: p, assert: 'assert True'}\n",
        None,
    )
    .unwrap();

    // Missing named judge points back to model backend.
    let err1 = check_judge_cli_with(
        &resolve_engine(Some("codex"), Some("pi")).unwrap(),
        &expect_spec,
        |_, _| true,
    )
    .unwrap_err();
    assert_eq!(err1.title.as_deref(), Some("No judge"));
    assert_eq!(
        err1.body,
        "--judge-model pi asks pi to grade the `expect:` checks, but the pi CLI isn't installed.\n\nInstall and sign in to the pi CLI, or remove --judge-model and codex (your --model) will grade too."
    );

    // Missing named judge matching model backend offers another backend.
    let err2 = check_judge_cli_with(
        &resolve_engine(Some("pi"), Some("pi")).unwrap(),
        &expect_spec,
        |_, _| true,
    )
    .unwrap_err();
    assert_eq!(
        err2.body,
        "--judge-model pi asks pi to grade the `expect:` checks, but the pi CLI isn't installed.\n\nInstall and sign in to the pi CLI, or point --judge-model at an installed backend."
    );

    // Missing default judge points at --model.
    let err3 = check_judge_cli_with(
        &resolve_engine(Some("pi"), None).unwrap(),
        &expect_spec,
        |_, _| true,
    )
    .unwrap_err();
    assert_eq!(
        err3.body,
        "The pi CLI isn't installed. It would run the agent (--model) and, with no --judge-model, grade the `expect:` checks too.\n\nInstall and sign in to the pi CLI, or pick an installed one with --model."
    );

    // Assert-only spec never needs the judge CLI.
    assert!(check_judge_cli_with(
        &resolve_engine(Some("codex"), Some("pi")).unwrap(),
        &assert_spec,
        |_, _| true,
    )
    .is_ok());

    // Installed judge CLI passes.
    assert!(check_judge_cli_with(
        &resolve_engine(Some("codex"), Some("pi")).unwrap(),
        &expect_spec,
        |_, _| false,
    )
    .is_ok());
}

#[test]
fn engine_builds_named_harness_and_judge_with_efforts() {
    let eng = resolve_engine(Some("codex:gpt-5-codex@high"), Some("pi:m@low")).unwrap();
    let harness = eng.harness().unwrap();
    let judge = eng.judge();
    assert_eq!(harness.name(), "codex");
    assert_eq!(harness.model(), Some("gpt-5-codex"));
    assert_eq!(harness.effort(), Some("high"));
    assert_eq!(judge.backend(), "pi");
    assert_eq!(judge.model(), Some("m"));
    assert_eq!(judge.effort(), Some("low"));
}

#[test]
fn check_assert_python_refuses_missing_or_stub_python_only_for_assert_specs() {
    let expect_spec = parse_spec_str(
        "tasks:\n  - {name: t, prompt: p, expect: it worked}\n",
        None,
    )
    .unwrap();
    let assert_spec = parse_spec_str(
        "tasks:\n  - {name: t, prompt: p, assert: 'assert True'}\n",
        None,
    )
    .unwrap();

    // Expect-only specs never probe Python at startup.
    assert!(check_assert_python_with(&expect_spec, || {
        panic!("probe must not run for expect-only spec");
    })
    .is_ok());

    // Assert specs pass when Python 3 is available.
    assert!(check_assert_python_with(&assert_spec, || Ok("python3".to_string())).is_ok());

    // Assert specs fail fast with ExitCode::CannotRun and "No Python" panel when unavailable.
    let err = check_assert_python_with(&assert_spec, || {
        Err("`python3` not found on PATH".to_string())
    })
    .unwrap_err();
    assert_eq!(err.code, ExitCode::CannotRun);
    assert_eq!(err.title.as_deref(), Some("No Python"));
    assert!(err.body.contains("Python 3"));
    assert!(err.body.contains("`python3` not found on PATH"));
}
