//! End-to-end CLI subcommand tests (both via injectable seams and the compiled `caliper` binary).

use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use assert_cmd::Command;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use caliper_cli::commands::compare::{compare_with, CompareArgs};
use caliper_cli::commands::diagnosis::{CommandError, ExitCode};
use caliper_cli::commands::list::{list_with, ListArgs};
use caliper_cli::commands::login::{login_with, logout_with, Provider};
use caliper_cli::commands::report::{report_with, OutputFormat, ReportArgs};
use caliper_cli::commands::run::{
    is_interactive_with, run_with, RunArgs, RunServices, CODING_AGENT_MARKERS,
};
use caliper_cli::commands::telemetry::{telemetry_with, TelemetryCommand, TelemetryEnv};
use caliper_cli::commands::validate::{validate_with, ValidateArgs};
use caliper_cli::reporter::RenderOptions;
use caliper_cli::telemetry::{self, NOTICE};
use caliper_cli::{Cli, Commands};
use caliper_core::{
    AggregateScore, AttemptRecord, AttemptResult, HookFailure, HookPhase, Outcome, RunContext,
    RunMeta, RunResults, SkillSnapshot, TaskResult, TokenUsage, TranscriptTurn,
    ERA_INSTALL_AND_DISCOVER,
};
use caliper_harness::{AttemptEvent, HarnessBackend, HarnessError, RunAborted, RunError};
use caliper_runtime::{ChatGPTAccount, RunStore, RunStoreError, SkillFetcher, PLAN_SCOPE};
use chrono::{DateTime, TimeZone, Utc};
use clap::Parser;
use indexmap::IndexMap;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tiny_http::{Header, Method, Response, Server};
use url::{form_urlencoded, Url};

// ---------------------------------------------------------------------------
// Fixture helpers
// ---------------------------------------------------------------------------

fn caliper_bin() -> Command {
    let mut cmd = Command::cargo_bin("caliper").expect("compiled caliper binary");
    cmd.env("CALIPER_TELEMETRY_DISABLED", "1");
    cmd.env("NO_COLOR", "1");
    cmd
}

fn make_attempt(attempt: usize, outcome: Outcome, dur: f64, output: &str) -> AttemptRecord {
    AttemptRecord {
        attempt,
        output: output.to_string(),
        duration_seconds: dur,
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

fn make_run_results(
    spec: &str,
    ts: DateTime<Utc>,
    k: usize,
    ablated: Vec<String>,
    skills: Vec<&str>,
    attempt: Option<AttemptRecord>,
    expected: Option<Vec<String>>,
) -> RunResults {
    let att = attempt.unwrap_or_else(|| make_attempt(1, Outcome::Pass, 1.0, "done"));
    let tasks = vec![TaskResult {
        task_id: "task-001".to_string(),
        task_name: "alpha".to_string(),
        attempts: vec![att],
        activation_expected: expected,
        expect: None,
        prompt: None,
    }];
    let agg = AggregateScore::from_task_results(&tasks, k, None);
    RunResults {
        run: RunMeta {
            spec: spec.to_string(),
            timestamp: ts,
            k,
            backend: "claude-code".to_string(),
            model: None,
            effort: None,
            effort_source: None,
            era: Some(ERA_INSTALL_AND_DISCOVER.to_string()),
            ablated,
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
        skill_snapshots: skills
            .into_iter()
            .map(|n| SkillSnapshot {
                name: n.to_string(),
                path: format!("/x/{n}/SKILL.md"),
                source_kind: "path".to_string(),
                git_repo: None,
                git_sha: None,
                files: IndexMap::new(),
            })
            .collect(),
        task_results: tasks,
        aggregate: agg,
    }
}

fn write_saved_run(root: &Path, spec: &str, stem: &str, res: &RunResults) -> PathBuf {
    let out_dir = root.join(".caliper").join("results").join(spec);
    fs::create_dir_all(&out_dir).unwrap();
    let path = out_dir.join(format!("{stem}.json"));
    fs::write(&path, serde_json::to_string_pretty(res).unwrap()).unwrap();
    path
}

fn default_run_args(spec_file: PathBuf) -> RunArgs {
    RunArgs {
        spec_file,
        k: 3,
        workers: 4,
        timeout: 120,
        fail_fast: 0,
        ablate: Vec::new(),
        output: None,
        verbose: false,
        model: None,
        judge_model: None,
        user_customizations_on: false,
        no_user_customizations: false,
    }
}

struct StubHarness {
    name: &'static str,
    supports_mcp: bool,
}

impl HarnessBackend for StubHarness {
    fn name(&self) -> &str {
        self.name
    }

    fn supports_mcp(&self) -> bool {
        self.supports_mcp
    }

    fn run(&self, _ctx: &RunContext) -> Result<AttemptResult, HarnessError> {
        Ok(AttemptResult::new(Vec::new(), "ok", 0, 0.1))
    }
}

// ---------------------------------------------------------------------------
// 1. Top-level CLI parsing & exit-code parity (compiled binary)
// ---------------------------------------------------------------------------

#[test]
fn binary_exit_codes_for_help_no_args_and_parse_errors() {
    // Bare `caliper` and `caliper telemetry` print help with Click's NoArgsIsHelpError exit 2.
    let bare = caliper_bin().output().unwrap();
    assert_eq!(bare.status.code(), Some(2));
    let bare_text = format!(
        "{}{}",
        String::from_utf8_lossy(&bare.stdout),
        String::from_utf8_lossy(&bare.stderr)
    );
    assert!(bare_text.contains("Usage:"));

    let bare_tel = caliper_bin().arg("telemetry").output().unwrap();
    assert_eq!(bare_tel.status.code(), Some(2));
    let tel_text = format!(
        "{}{}",
        String::from_utf8_lossy(&bare_tel.stdout),
        String::from_utf8_lossy(&bare_tel.stderr)
    );
    assert!(tel_text.contains("Usage:"));

    // --help and --version exit 0.
    let help = caliper_bin().arg("--help").output().unwrap();
    assert_eq!(help.status.code(), Some(0));
    let help_out = String::from_utf8_lossy(&help.stdout);
    for cmd in [
        "run",
        "report",
        "compare",
        "list",
        "validate",
        "login",
        "logout",
        "telemetry",
    ] {
        assert!(
            help_out.contains(cmd),
            "missing subcommand {cmd} in:\n{help_out}"
        );
    }

    let run_help = caliper_bin().args(["run", "--help"]).output().unwrap();
    assert_eq!(run_help.status.code(), Some(0));
    let run_help_out = String::from_utf8_lossy(&run_help.stdout);
    for flag in [
        "--k",
        "--workers",
        "--timeout",
        "--fail-fast",
        "--ablate",
        "--output",
        "--verbose",
        "--model",
        "--judge-model",
        "--user-customizations",
        "--no-user-customizations",
    ] {
        assert!(
            run_help_out.contains(flag),
            "missing flag {flag} in:\n{run_help_out}"
        );
    }

    let ver = caliper_bin().arg("--version").output().unwrap();
    assert_eq!(ver.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ver.stdout).contains(env!("CARGO_PKG_VERSION")));

    // ALL parse/usage errors MUST exit 1 (BadInput), NEVER clap's default 2!
    let bad_invocations: &[&[&str]] = &[
        &["update-cli", "--check"],
        &["--bogus"],
        &["run"],
        &["run", "sample.eval.yaml", "--baseline"],
        &["run", "sample.eval.yaml", "--fail-fast", "-1"],
        &["report"],
        &["report", "demo", "--format", "xml"],
        &["compare", "a", "b", "-f", "yaml"],
        &["list", "demo", "--format", "bogus"],
        &["login", "bogus"],
        &["validate", "--unknown"],
    ];
    for args in bad_invocations {
        let res = caliper_bin().args(*args).output().unwrap();
        assert_eq!(
            res.status.code(),
            Some(1),
            "expected exit 1 for {args:?}, got {:?}, stderr: {}",
            res.status.code(),
            String::from_utf8_lossy(&res.stderr)
        );
    }
}

#[test]
fn user_customizations_tristate_flag_last_wins() {
    let parse_uc = |extra: &[&str]| -> Option<bool> {
        let mut argv = vec!["caliper", "run", "demo.eval.yaml"];
        argv.extend_from_slice(extra);
        let cli = Cli::try_parse_from(argv).unwrap();
        match cli.command {
            Commands::Run(args) => args.user_customizations(),
            _ => unreachable!(),
        }
    };

    assert_eq!(parse_uc(&[]), None);
    assert_eq!(parse_uc(&["--user-customizations"]), Some(true));
    assert_eq!(parse_uc(&["--no-user-customizations"]), Some(false));
    assert_eq!(
        parse_uc(&["--user-customizations", "--no-user-customizations"]),
        Some(false)
    );
    assert_eq!(
        parse_uc(&["--no-user-customizations", "--user-customizations"]),
        Some(true)
    );
}

// ---------------------------------------------------------------------------
// 2. `caliper validate` tests
// ---------------------------------------------------------------------------

#[test]
fn validate_valid_specs_explicit_user_customizations_and_notes() {
    let tmp = tempfile::tempdir().unwrap();
    let task_yaml = "tasks:\n  - name: t\n    prompt: p\n    assert: assert True\n";

    // Bare agent spec.
    let bare = tmp.path().join("bare.eval.yaml");
    fs::write(&bare, task_yaml).unwrap();
    let out = caliper_bin()
        .args(["validate", bare.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Spec is valid"));
    assert!(stdout.contains("(bare agent — no skills)"));
    assert!(!stdout.contains("user_customizations"));

    // Explicit user_customizations: true and false.
    for (val, expected) in [
        ("true", "user_customizations: true"),
        ("false", "user_customizations: false"),
    ] {
        let p = tmp.path().join(format!("uc-{val}.eval.yaml"));
        fs::write(&p, format!("user_customizations: {val}\n{task_yaml}")).unwrap();
        let res = caliper_bin()
            .args(["validate", p.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(0));
        let s = String::from_utf8_lossy(&res.stdout);
        assert!(s.contains(expected), "missing {expected} in:\n{s}");
    }

    // Local skill + activates + undeclared /slash in history.
    let skill_dir = tmp.path().join("my-skill");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: my-skill\ndescription: test\n---\nBody.\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("hist.yaml"),
        "- user: /ghost do stuff\n- assistant: ok\n",
    )
    .unwrap();
    let with_skill = tmp.path().join("with-skill.eval.yaml");
    fs::write(
        &with_skill,
        "skills:\n  - ./my-skill/SKILL.md\ntasks:\n  - name: One\n    prompt: p\n    activates: [my-skill]\n    history: ./hist.yaml\n",
    )
    .unwrap();
    let mut buf = Vec::new();
    let code = validate_with(
        &ValidateArgs {
            spec_file: with_skill,
        },
        None,
        &mut buf,
        &RenderOptions::plain(),
    );
    assert_eq!(code, ExitCode::Ok);
    let text = String::from_utf8(buf).unwrap();
    assert!(text.contains("✓ Spec is valid"));
    assert!(text.contains("my-skill"));
    assert!(text.contains("(1 asserting activates:)"));
    assert!(text.contains("note"));
    assert!(text.contains("/ghost"));
}

#[test]
fn validate_uncached_git_source_stands_down_on_activates_and_never_says_bare_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let spec = tmp.path().join("git-demo.eval.yaml");
    fs::write(
        &spec,
        "skills:\n  - repo: https://example.com/org/repo.git\n    ref: main\ntasks:\n  - name: t\n    prompt: p\n    activates: [tdd]\n",
    )
    .unwrap();

    let fetcher = SkillFetcher::with_cache_dir(tmp.path().join("empty-cache")).offline(true);
    let mut buf = Vec::new();
    let code = validate_with(
        &ValidateArgs { spec_file: spec },
        Some(fetcher),
        &mut buf,
        &RenderOptions::plain(),
    );
    assert_eq!(code, ExitCode::Ok);
    let text = String::from_utf8(buf).unwrap();
    assert!(text.contains("1 git source not cached"), "in:\n{text}");
    assert!(!text.contains("bare agent"), "in:\n{text}");
    assert!(text.contains("activates: names not checked"), "in:\n{text}");
}

#[test]
fn validate_broken_and_unreadable_specs_exit_one() {
    let tmp = tempfile::tempdir().unwrap();

    // Missing file.
    let missing = caliper_bin()
        .args([
            "validate",
            tmp.path().join("missing.eval.yaml").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stdout).starts_with("Error: File not found:"));

    // Unreadable specs: duplicate key, empty, removed judge key, non-UTF8, directory path.
    let unreadable_cases: &[(&str, &[u8], &str)] = &[
        (
            "dup.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    assert: assert False\n    assert: assert True\n",
            "duplicate key 'assert'",
        ),
        ("empty.eval.yaml", b"", "the spec is empty"),
        (
            "legacy.eval.yaml",
            b"skills:\n  - ./SKILL.md\njudge:\n  backend: codex\ntasks:\n  - {name: t, prompt: p, assert: assert True}\n",
            "--judge-model",
        ),
        ("badbytes.eval.yaml", b"\xff\xfe\x00\x00", "Invalid spec:"),
    ];
    for (fname, bytes, needle) in unreadable_cases {
        let p = tmp.path().join(fname);
        fs::write(&p, bytes).unwrap();
        let res = caliper_bin()
            .args(["validate", p.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(1), "case {fname}");
        let s = String::from_utf8_lossy(&res.stdout);
        assert!(
            s.starts_with("Error: Invalid spec: "),
            "case {fname} got:\n{s}"
        );
        assert!(s.contains(needle), "case {fname} missing {needle} in:\n{s}");
    }

    let dir_spec = tmp.path().join("dir.eval.yaml");
    fs::create_dir(&dir_spec).unwrap();
    let dir_res = caliper_bin()
        .args(["validate", dir_spec.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(dir_res.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&dir_res.stdout).starts_with("Error: Invalid spec: "));

    // Validation failures -> titled "Validation failed" panel, exit 1.
    let validation_cases: &[(&str, &str, &str)] = &[
        (
            "bad-regex.eval.yaml",
            "sandbox:\n  forbidden_files: ['[unclosed']\ntasks:\n  - {name: t, prompt: p, assert: assert True}\n",
            "forbidden_files",
        ),
        (
            "missing-assert.eval.yaml",
            "tasks:\n  - name: t\n    prompt: p\n    assert: ./nope.py\n",
            "nope.py",
        ),
        (
            "markup-key.eval.yaml",
            "tasks:\n  - name: t\n    prompt: p\n    expect: ok\n    a[/b]: x\n",
            "a[/b]",
        ),
        (
            "blank-expect.eval.yaml",
            "tasks:\n  - name: t\n    prompt: p\n    expect: '   '\n",
            "`expect:` is blank",
        ),
        (
            "missing-skill.eval.yaml",
            "skills:\n  - ./missing/SKILL.md\ntasks:\n  - {name: t, prompt: p, assert: assert True}\n",
            "Validation failed",
        ),
    ];
    for (fname, content, needle) in validation_cases {
        let p = tmp.path().join(fname);
        fs::write(&p, content).unwrap();
        let res = caliper_bin()
            .args(["validate", p.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(1), "case {fname}");
        let s = String::from_utf8_lossy(&res.stdout);
        assert!(s.contains("Validation failed"), "case {fname} got:\n{s}");
        assert!(s.contains(needle), "case {fname} missing {needle} in:\n{s}");
        assert!(!s.contains("Spec is valid"));
    }
}

// ---------------------------------------------------------------------------
// 3. `caliper list`, `caliper report`, and `caliper compare` tests
// ---------------------------------------------------------------------------

#[test]
fn list_table_json_legends_unreadable_and_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let store = RunStore::new(tmp.path());

    // Empty store.
    let mut empty_out = Vec::new();
    let code = list_with(
        &ListArgs {
            spec: None,
            format: OutputFormat::Table,
        },
        &store,
        &mut empty_out,
        &RenderOptions::plain(),
    );
    assert_eq!(code, ExitCode::Ok);
    let empty_s = String::from_utf8(empty_out).unwrap();
    assert!(empty_s.contains("No evaluation results under"));
    assert!(empty_s.contains("caliper run"));

    // JSON without a spec -> exit 1.
    let mut no_spec_json = Vec::new();
    let code = list_with(
        &ListArgs {
            spec: None,
            format: OutputFormat::Json,
        },
        &store,
        &mut no_spec_json,
        &RenderOptions::plain(),
    );
    assert_eq!(code, ExitCode::BadInput);
    assert!(String::from_utf8(no_spec_json)
        .unwrap()
        .contains("caliper list <spec> --format json"));

    // Populate runs for "demo": control arm (ablated), interrupted full run, unmeasured probe, and corrupt JSON.
    let ts1 = Utc.with_ymd_and_hms(2026, 8, 4, 10, 0, 0).unwrap();
    let ts2 = Utc.with_ymd_and_hms(2026, 8, 4, 10, 30, 0).unwrap();
    let ts3 = Utc.with_ymd_and_hms(2026, 8, 4, 11, 0, 0).unwrap();

    let mut r1 = make_run_results("demo", ts1, 3, vec!["my-skill".into()], vec![], None, None);
    r1.aggregate.avg_score = 0.75;
    let p1 = write_saved_run(tmp.path(), "demo", "2026-08-04T10-00-00Z", &r1);

    let mut r2 = make_run_results("demo", ts2, 3, vec![], vec!["my-skill"], None, None);
    r2.run.interrupted = true;
    r2.aggregate.avg_score = 0.5;
    write_saved_run(tmp.path(), "demo", "2026-08-04T10-30-00Z", &r2);

    let mut r3 = make_run_results(
        "demo",
        ts3,
        3,
        vec![],
        vec!["my-skill"],
        Some(make_attempt(1, Outcome::NotChecked, 1.0, "")),
        None,
    );
    r3.aggregate.scored_tasks = 0;
    write_saved_run(tmp.path(), "demo", "2026-08-04T11-00-00Z", &r3);

    let bad_path = tmp
        .path()
        .join(".caliper/results/demo/2026-08-04T11-30-00Z.json");
    fs::write(&bad_path, "not json at all").unwrap();

    // JSON listing preserves unreadable row with error and null fields, no stdout warnings!
    let json_res = caliper_bin()
        .current_dir(tmp.path())
        .args(["list", "demo", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(json_res.status.code(), Some(0));
    let items: Vec<Value> = serde_json::from_slice(&json_res.stdout).unwrap();
    assert_eq!(items.len(), 4);

    assert_eq!(items[0]["run"], "2026-08-04T10-00-00Z");
    assert_eq!(
        items[0]["path"],
        fs::canonicalize(&p1).unwrap().to_string_lossy().as_ref()
    );
    assert_eq!(items[0]["k"], 3);
    assert_eq!(items[0]["tasks"], 1);
    assert_eq!(items[0]["score"], 0.75);
    assert_eq!(items[0]["ablated"], json!(["my-skill"]));
    assert_eq!(items[0]["interrupted"], false);
    assert!(items[0].get("error").is_none());

    assert_eq!(items[1]["interrupted"], true);

    assert!(items[2]["score"].is_null());
    assert!(items[2].get("error").is_none());

    assert_eq!(items[3]["run"], "2026-08-04T11-30-00Z");
    assert!(items[3]["k"].is_null());
    assert!(items[3]["tasks"].is_null());
    assert!(items[3]["score"].is_null());
    assert!(items[3]["ablated"].is_null());
    assert!(items[3]["interrupted"].is_null());
    assert!(items[3]["error"].is_string());

    // Table listing shows warning for unreadable run, ablated column, and both legends!
    let tbl_res = caliper_bin()
        .current_dir(tmp.path())
        .args(["list", "demo"])
        .output()
        .unwrap();
    assert_eq!(tbl_res.status.code(), Some(0));
    let tbl_out = String::from_utf8_lossy(&tbl_res.stdout);
    assert!(tbl_out.contains("Skipping unreadable run:"));
    assert!(tbl_out.contains("my-skill"));
    assert!(tbl_out.contains("⊘ stopped early"));
    assert!(tbl_out.contains("— no execution checks"));

    // All-specs summary table works too.
    let all_res = caliper_bin()
        .current_dir(tmp.path())
        .args(["list"])
        .output()
        .unwrap();
    assert_eq!(all_res.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&all_res.stdout).contains("demo"));

    // Cleared spec directory -> empty JSON array and table note.
    fs::create_dir_all(tmp.path().join(".caliper/results/cleared")).unwrap();
    let cleared_json = caliper_bin()
        .current_dir(tmp.path())
        .args(["list", "cleared", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(cleared_json.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&cleared_json.stdout).unwrap(),
        json!([])
    );

    let cleared_tbl = caliper_bin()
        .current_dir(tmp.path())
        .args(["list", "cleared"])
        .output()
        .unwrap();
    assert_eq!(cleared_tbl.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&cleared_tbl.stdout).contains("No runs for cleared."));

    // Unknown spec -> exit 1.
    let nope = caliper_bin()
        .current_dir(tmp.path())
        .args(["list", "nope", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(nope.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&nope.stdout).contains("nope"));
}

#[test]
fn report_named_run_verbose_json_and_unusable_root() {
    let tmp = tempfile::tempdir().unwrap();
    let ts1 = Utc.with_ymd_and_hms(2026, 8, 4, 10, 0, 0).unwrap();
    let ts2 = Utc.with_ymd_and_hms(2026, 8, 4, 10, 30, 0).unwrap();

    let mut att1 = make_attempt(1, Outcome::Pass, 20.0, "first output");
    att1.tool_seconds = Some(8.0);
    att1.transcript = Some(vec![TranscriptTurn {
        role: "tool_use".into(),
        content: String::new(),
        tool_name: Some("bash".into()),
        tool_input: None,
        tool_output: None,
        duration_seconds: Some(6.0),
    }]);
    let r1 = make_run_results("demo", ts1, 1, vec![], vec!["mine"], Some(att1), None);
    let r2 = make_run_results(
        "demo",
        ts2,
        1,
        vec![],
        vec!["mine"],
        Some(make_attempt(1, Outcome::Pass, 1.0, "second output")),
        None,
    );
    write_saved_run(tmp.path(), "demo", "2026-08-04T10-00-00Z", &r1);
    write_saved_run(tmp.path(), "demo", "2026-08-04T10-30-00Z", &r2);

    // Quiet named run hides pass output; verbose shows it; latest -v shows second output.
    let quiet = caliper_bin()
        .current_dir(tmp.path())
        .args(["report", "demo", "--run", "2026-08-04T10-00-00Z"])
        .output()
        .unwrap();
    assert_eq!(quiet.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&quiet.stdout).contains("first output"));

    let verbose = caliper_bin()
        .current_dir(tmp.path())
        .args([
            "report",
            "demo",
            "--run",
            "2026-08-04T10-00-00Z",
            "--verbose",
        ])
        .output()
        .unwrap();
    assert_eq!(verbose.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&verbose.stdout).contains("first output"));

    let latest = caliper_bin()
        .current_dir(tmp.path())
        .args(["report", "demo", "-v"])
        .output()
        .unwrap();
    assert_eq!(latest.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&latest.stdout).contains("second output"));

    // JSON report includes usage_totals with tool time fields.
    let json_out = caliper_bin()
        .current_dir(tmp.path())
        .args([
            "report",
            "demo",
            "--run",
            "2026-08-04T10-00-00Z",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["usage_totals"]["attempts"], 1);
    assert_eq!(parsed["usage_totals"]["tool_seconds"], 8.0);
    assert_eq!(parsed["usage_totals"]["tool_timed_attempts"], 1);

    // Unusable results root (.caliper/results is a regular file) -> exit 2 for both list and report.
    let bad_root = tempfile::tempdir().unwrap();
    fs::create_dir(bad_root.path().join(".caliper")).unwrap();
    fs::write(bad_root.path().join(".caliper/results"), "").unwrap();
    for argv in [&["list"][..], &["report", "sample"][..]] {
        let res = caliper_bin()
            .current_dir(bad_root.path())
            .args(argv)
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(2), "for {argv:?}");
        assert!(String::from_utf8_lossy(&res.stdout).contains("Cannot save runs"));
    }

    // Report with explicit store via seam on unreadable JSON -> exit 1.
    let bad_json = tmp.path().join("broken.json");
    fs::write(&bad_json, "not json").unwrap();
    let mut buf = Vec::new();
    let code = report_with(
        &ReportArgs {
            spec_or_file: bad_json.to_string_lossy().into_owned(),
            run: None,
            format: OutputFormat::Table,
            verbose: false,
        },
        &RunStore::new(tmp.path()),
        &mut buf,
        &RenderOptions::plain(),
    );
    assert_eq!(code, ExitCode::BadInput);
    assert!(String::from_utf8(buf)
        .unwrap()
        .contains("Error parsing results:"));
}

#[test]
fn compare_self_diff_ablation_json_verbose_tools_and_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let ts_a = Utc.with_ymd_and_hms(2026, 8, 4, 10, 0, 0).unwrap();
    let ts_b = Utc.with_ymd_and_hms(2026, 8, 4, 10, 30, 0).unwrap();

    let mut att_a = make_attempt(1, Outcome::Pass, 4.0, "");
    att_a.usage = Some(TokenUsage {
        input_tokens: Some(1000),
        output_tokens: None,
        cache_read_tokens: None,
        cache_creation_tokens: None,
    });
    att_a.activated = Some(vec!["my-skill".into()]);
    att_a.activation_passed = Some(true);
    att_a.judge_seconds = Some(2.0);
    att_a.tool_seconds = Some(4.0);

    let mut att_b = make_attempt(1, Outcome::TaskFail, 4.0, "");
    att_b.usage = Some(TokenUsage {
        input_tokens: Some(1000),
        output_tokens: None,
        cache_read_tokens: None,
        cache_creation_tokens: None,
    });
    att_b.activated = Some(vec![]);
    att_b.activation_passed = Some(false);
    att_b.judge_seconds = Some(2.0);
    att_b.tool_seconds = Some(10.0);

    let ablated = make_run_results(
        "demo",
        ts_a,
        1,
        vec!["my-skill".into()],
        vec!["keeper"],
        Some(att_a),
        Some(vec!["my-skill".into()]),
    );
    let full = make_run_results(
        "demo",
        ts_b,
        1,
        vec![],
        vec!["keeper", "my-skill"],
        Some(att_b),
        Some(vec!["my-skill".into()]),
    );
    let p_a = write_saved_run(tmp.path(), "demo", "2026-08-04T10-00-00Z", &ablated);
    let p_b = write_saved_run(tmp.path(), "demo", "2026-08-04T10-30-00Z", &full);

    // Self-diff via bare name twice -> exit 1 "Refusing to compare".
    let self1 = caliper_bin()
        .current_dir(tmp.path())
        .args(["compare", "demo", "demo"])
        .output()
        .unwrap();
    assert_eq!(self1.status.code(), Some(1));
    let s1 = String::from_utf8_lossy(&self1.stdout);
    assert!(s1.contains("Refusing to compare"));
    assert!(s1.contains("same run"));
    assert!(s1.contains("2026-08-04T10-30-00Z"));

    // Self-diff via path + bare name -> exit 1.
    let self2 = caliper_bin()
        .current_dir(tmp.path())
        .args(["compare", p_b.to_str().unwrap(), "demo"])
        .output()
        .unwrap();
    assert_eq!(self2.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&self2.stdout).contains("same run"));

    // Ablation pair addressed by path vs bare name -> exit 0, shows labels & Tools row.
    let ok = caliper_bin()
        .current_dir(tmp.path())
        .args(["compare", p_a.to_str().unwrap(), "demo"])
        .output()
        .unwrap();
    assert_eq!(ok.status.code(), Some(0));
    let ok_s = String::from_utf8_lossy(&ok.stdout);
    assert!(ok_s.contains("without my-skill"));
    assert!(ok_s.contains("with my-skill"));
    assert!(ok_s.contains("Tools"));
    assert!(!ok_s.contains("pass@k"));

    // Verbose adds pass@k / pass^k.
    let verb = caliper_bin()
        .current_dir(tmp.path())
        .args([
            "compare",
            p_a.to_str().unwrap(),
            p_b.to_str().unwrap(),
            "--verbose",
        ])
        .output()
        .unwrap();
    assert_eq!(verb.status.code(), Some(0));
    let v_s = String::from_utf8_lossy(&verb.stdout);
    assert!(v_s.contains("pass@k"));
    assert!(v_s.contains("pass^k"));

    // JSON carries all computed comparison fields.
    let json_res = caliper_bin()
        .current_dir(tmp.path())
        .args([
            "compare",
            p_a.to_str().unwrap(),
            p_b.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(json_res.status.code(), Some(0));
    let data: Value = serde_json::from_slice(&json_res.stdout).unwrap();
    assert_eq!(data["a_usage"]["tokens_per_attempt"], 1000);
    assert_eq!(data["b_usage"]["tokens_per_attempt"], 1000);
    assert_eq!(data["a_usage"]["wall_per_attempt"], 4.0);
    assert_eq!(data["a_usage"]["judge_per_attempt"], 2.0);
    assert_eq!(data["tool_delta"], 6.0);
    assert_eq!(data["regressions"], json!(["alpha"]));
    assert_eq!(data["activation_regressions"], json!(["alpha"]));
    assert_eq!(data["has_regression"], true);
    assert_eq!(data["aggregate_delta"], -1.0);

    // Unreadable side -> exit 1.
    let corrupt = tmp.path().join("corrupt.json");
    fs::write(&corrupt, "not json").unwrap();
    let mut buf = Vec::new();
    let code = compare_with(
        &CompareArgs {
            a: p_a.to_string_lossy().into_owned(),
            b: corrupt.to_string_lossy().into_owned(),
            format: OutputFormat::Table,
            verbose: false,
        },
        &RunStore::new(tmp.path()),
        &mut buf,
        &RenderOptions::plain(),
    );
    assert_eq!(code, ExitCode::BadInput);
    assert!(String::from_utf8(buf).unwrap().contains("parsing results"));
}

// ---------------------------------------------------------------------------
// 4. `caliper telemetry` subcommand & first-run notice tests
// ---------------------------------------------------------------------------

#[test]
fn telemetry_status_enable_disable_and_error_handling() {
    let dir = tempfile::tempdir().unwrap();
    let base_env = TelemetryEnv {
        config_dir: dir.path().to_path_buf(),
        forced_off: false,
        in_ci: false,
        destination: Some(("us.i.posthog.com".into(), "phc_test".into())),
    };

    // Initial status: none yet.
    let mut buf = Vec::new();
    assert_eq!(
        telemetry_with(
            TelemetryCommand::Status,
            &base_env,
            &mut buf,
            &RenderOptions::plain()
        ),
        ExitCode::Ok
    );
    let s = String::from_utf8(buf).unwrap();
    assert!(s.contains("Saved preference: none yet"));
    assert!(s.contains("one-time notice"));

    // CI status without preference.
    let mut ci_env = base_env.clone();
    ci_env.in_ci = true;
    let mut ci_buf = Vec::new();
    telemetry_with(
        TelemetryCommand::Status,
        &ci_env,
        &mut ci_buf,
        &RenderOptions::plain(),
    );
    assert!(String::from_utf8(ci_buf)
        .unwrap()
        .contains("disabled in CI"));

    // Enable -> saves {"enabled": true} and prints status with destination.
    let mut en_buf = Vec::new();
    assert_eq!(
        telemetry_with(
            TelemetryCommand::Enable,
            &base_env,
            &mut en_buf,
            &RenderOptions::plain()
        ),
        ExitCode::Ok
    );
    let en_s = String::from_utf8(en_buf).unwrap();
    assert!(en_s.contains("Enabled anonymous CLI usage metrics sent to PostHog."));
    assert!(en_s.contains("Collection enabled. Destination: https://us.i.posthog.com"));
    assert_eq!(telemetry::preference_in(dir.path()), Some(true));

    // Forced-off overrides saved preference in status.
    let mut off_env = base_env.clone();
    off_env.forced_off = true;
    let mut off_buf = Vec::new();
    telemetry_with(
        TelemetryCommand::Status,
        &off_env,
        &mut off_buf,
        &RenderOptions::plain(),
    );
    let off_s = String::from_utf8(off_buf).unwrap();
    assert!(off_s.contains("Saved preference: enabled"));
    assert!(off_s.contains("Collection disabled by CALIPER_TELEMETRY_DISABLED or DO_NOT_TRACK."));

    // Invalid destination -> Collection inactive.
    let mut bad_dest = base_env.clone();
    bad_dest.destination = None;
    let mut bd_buf = Vec::new();
    telemetry_with(
        TelemetryCommand::Status,
        &bad_dest,
        &mut bd_buf,
        &RenderOptions::plain(),
    );
    assert!(String::from_utf8(bd_buf)
        .unwrap()
        .contains("Collection inactive: no valid PostHog project is configured."));

    // Disable -> saves {"enabled": false}.
    let mut dis_buf = Vec::new();
    assert_eq!(
        telemetry_with(
            TelemetryCommand::Disable,
            &base_env,
            &mut dis_buf,
            &RenderOptions::plain()
        ),
        ExitCode::Ok
    );
    assert_eq!(String::from_utf8(dis_buf).unwrap(), "Telemetry disabled.\n");
    assert_eq!(telemetry::preference_in(dir.path()), Some(false));

    let mut dis_stat = Vec::new();
    telemetry_with(
        TelemetryCommand::Status,
        &base_env,
        &mut dis_stat,
        &RenderOptions::plain(),
    );
    assert!(String::from_utf8(dis_stat)
        .unwrap()
        .contains("Collection disabled. Re-enable with: caliper telemetry enable"));

    // Unwritable config dir -> exit 2 with env-var workaround.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro = tempfile::tempdir().unwrap();
        fs::set_permissions(ro.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let ro_env = TelemetryEnv {
            config_dir: ro.path().to_path_buf(),
            ..base_env.clone()
        };
        let mut ro_buf = Vec::new();
        let code = telemetry_with(
            TelemetryCommand::Enable,
            &ro_env,
            &mut ro_buf,
            &RenderOptions::plain(),
        );
        fs::set_permissions(ro.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(code, ExitCode::CannotRun);
        assert!(String::from_utf8(ro_buf)
            .unwrap()
            .contains("Cannot save telemetry preference"));
    }
}

#[test]
fn binary_first_product_command_prints_notice_once_and_telemetry_cmd_never_does() {
    let cfg = tempfile::tempdir().unwrap();
    let base_cmd = || {
        let mut cmd = Command::cargo_bin("caliper").unwrap();
        cmd.env("XDG_CONFIG_HOME", cfg.path());
        cmd.env("APPDATA", cfg.path());
        cmd.env_remove("CALIPER_TELEMETRY_DISABLED");
        cmd.env_remove("DO_NOT_TRACK");
        cmd.env_remove("CI");
        // Fail closed on network so test never contacts PostHog.
        cmd.env("CALIPER_TELEMETRY_PROJECT_TOKEN", "");
        cmd.env("NO_COLOR", "1");
        cmd
    };

    // `caliper telemetry status` does not trigger first-run notice or write telemetry.json.
    let st = base_cmd().args(["telemetry", "status"]).output().unwrap();
    assert_eq!(st.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&st.stderr).contains(NOTICE));
    assert!(!cfg.path().join("caliper/telemetry.json").exists());

    // First product command (`validate`) prints NOTICE to stderr and saves preference.
    let first = base_cmd()
        .args(["validate", "missing.eval.yaml"])
        .output()
        .unwrap();
    assert_eq!(first.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&first.stderr).contains(NOTICE));
    assert!(cfg.path().join("caliper/telemetry.json").exists());

    // Second product command does NOT print NOTICE again.
    let second = base_cmd()
        .args(["validate", "missing.eval.yaml"])
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&second.stderr).contains(NOTICE));
}

// ---------------------------------------------------------------------------
// 5. `caliper login` / `caliper logout` tests against local FakeAuth server
// ---------------------------------------------------------------------------

struct FakeAuthServer {
    origin: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeAuthServer {
    fn start(deny: bool) -> Self {
        let server = Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let origin_srv = origin.clone();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        let codes: Arc<Mutex<HashMap<String, HashMap<String, String>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let handle = thread::spawn(move || {
            let full_scope =
                format!("openid profile email offline_access resource.invoke {PLAN_SCOPE}");
            while !stop.load(Ordering::SeqCst) {
                let Ok(Some(mut req)) = server.recv_timeout(Duration::from_millis(30)) else {
                    continue;
                };
                let parsed = Url::parse(&format!("http://127.0.0.1{}", req.url())).unwrap();
                match (req.method(), parsed.path()) {
                    (&Method::Get, "/api/accounts/authorize") => {
                        let params: HashMap<String, String> = parsed
                            .query_pairs()
                            .map(|(k, v)| (k.into_owned(), v.into_owned()))
                            .collect();
                        let redirect_uri = params["redirect_uri"].clone();
                        let state = params["state"].clone();
                        let mut q = form_urlencoded::Serializer::new(String::new());
                        if deny {
                            q.append_pair("error", "access_denied")
                                .append_pair("state", &state);
                        } else {
                            let code = "code-1".to_string();
                            codes.lock().unwrap().insert(code.clone(), params.clone());
                            q.append_pair("code", &code)
                                .append_pair("state", &state)
                                .append_pair("scope", &full_scope);
                            if params.get("client_id").map(String::as_str)
                                == Some("dynamic_agent_client")
                            {
                                q.append_pair("client_id", "client-issued-1");
                            }
                        }
                        let loc = format!("{redirect_uri}?{}", q.finish());
                        let hdr = Header::from_bytes(&b"Location"[..], loc.as_bytes()).unwrap();
                        let _ = req.respond(Response::empty(302).with_header(hdr));
                    }
                    (&Method::Post, "/api/accounts/oauth/token") => {
                        let mut body = String::new();
                        let _ = req.as_reader().read_to_string(&mut body);
                        let form: HashMap<String, String> = form_urlencoded::parse(body.as_bytes())
                            .map(|(k, v)| (k.into_owned(), v.into_owned()))
                            .collect();
                        let saved = codes.lock().unwrap().remove(&form["code"]).unwrap();
                        let challenge = URL_SAFE_NO_PAD
                            .encode(Sha256::digest(form["code_verifier"].as_bytes()));
                        assert_eq!(challenge, saved["code_challenge"]);
                        let exp = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap()
                            .as_secs()
                            + 3600;
                        let hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#);
                        let claims = json!({
                            "iss": origin_srv,
                            "aud": "client-issued-1",
                            "sub": "user-1",
                            "email": "you@example.com",
                            "nonce": saved["nonce"],
                            "exp": exp,
                        });
                        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
                        let id_token = format!("{hdr}.{payload}.sig");
                        let resp_json = json!({
                            "access_token": "access-1",
                            "refresh_token": "refresh-1",
                            "id_token": id_token,
                            "token_type": "Bearer",
                            "expires_in": 3600,
                            "scope": full_scope,
                        })
                        .to_string();
                        let ct = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                            .unwrap();
                        let _ = req.respond(
                            Response::from_string(resp_json)
                                .with_status_code(200)
                                .with_header(ct),
                        );
                    }
                    (&Method::Get, "/.well-known/openid-configuration") => {
                        let body =
                            json!({ "revocation_endpoint": format!("{origin_srv}/oauth/revoke") })
                                .to_string();
                        let ct = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                            .unwrap();
                        let _ = req.respond(
                            Response::from_string(body)
                                .with_status_code(200)
                                .with_header(ct),
                        );
                    }
                    (&Method::Post, "/oauth/revoke") => {
                        let _ = req.respond(Response::empty(200));
                    }
                    _ => {
                        let _ = req.respond(Response::empty(404));
                    }
                }
            }
        });

        Self {
            origin,
            shutdown,
            handle: Some(handle),
        }
    }

    fn close(mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for FakeAuthServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn login_and_logout_chatgpt_flow_and_decline() {
    let fake = FakeAuthServer::start(false);
    let home = tempfile::tempdir().unwrap();
    let acct = ChatGPTAccount::new(home.path())
        .with_auth_origin(&fake.origin)
        .with_callback_port(0)
        .with_retry_delays(vec![Duration::ZERO]);

    let follow = |url: &str| {
        let _ = ureq::get(url).call();
    };

    let mut out = Vec::new();
    let code = login_with(
        Provider::Chatgpt,
        &acct,
        follow,
        &mut out,
        &RenderOptions::plain(),
    );
    assert_eq!(code, ExitCode::Ok);
    let s = String::from_utf8(out).unwrap();
    assert!(s.contains("Opening your browser to sign in with ChatGPT."));
    assert!(s.contains("Signed in as you@example.com. Codex runs now use your ChatGPT plan."));
    assert!(acct.signed_in());

    let mut out2 = Vec::new();
    let code2 = logout_with(Provider::Chatgpt, &acct, &mut out2, &RenderOptions::plain());
    assert_eq!(code2, ExitCode::Ok);
    assert!(String::from_utf8(out2)
        .unwrap()
        .contains("Signed out of ChatGPT. Codex runs use your Codex CLI login again."));
    assert!(!acct.signed_in());

    // Logging out when already signed out.
    let mut out3 = Vec::new();
    let code3 = logout_with(Provider::Chatgpt, &acct, &mut out3, &RenderOptions::plain());
    assert_eq!(code3, ExitCode::Ok);
    assert_eq!(
        String::from_utf8(out3).unwrap(),
        "Not signed in to ChatGPT.\n"
    );

    // Sign in again, close server, then offline logout still removes local login with caveat.
    let mut out4 = Vec::new();
    assert_eq!(
        login_with(
            Provider::Chatgpt,
            &acct,
            follow,
            &mut out4,
            &RenderOptions::plain()
        ),
        ExitCode::Ok
    );
    fake.close();
    let mut out5 = Vec::new();
    assert_eq!(
        logout_with(Provider::Chatgpt, &acct, &mut out5, &RenderOptions::plain()),
        ExitCode::Ok
    );
    assert!(String::from_utf8(out5)
        .unwrap()
        .contains("OpenAI did not confirm it revoked the session"));
    assert!(!acct.signed_in());

    // Declined login exits 2.
    let denied = FakeAuthServer::start(true);
    let home2 = tempfile::tempdir().unwrap();
    let acct2 = ChatGPTAccount::new(home2.path())
        .with_auth_origin(&denied.origin)
        .with_callback_port(0);
    let mut err_out = Vec::new();
    let code_err = login_with(
        Provider::Chatgpt,
        &acct2,
        follow,
        &mut err_out,
        &RenderOptions::plain(),
    );
    assert_eq!(code_err, ExitCode::CannotRun);
    assert!(String::from_utf8(err_out)
        .unwrap()
        .contains("access_denied"));
}

// ---------------------------------------------------------------------------
// 6. `caliper run` tests (validation, forwarding, notices, saving, exit codes, login recovery)
// ---------------------------------------------------------------------------

#[test]
fn run_rejects_bad_numeric_flags_missing_spec_unknown_backend_and_unusable_root() {
    let tmp = tempfile::tempdir().unwrap();
    let spec = tmp.path().join("sample.eval.yaml");
    fs::write(
        &spec,
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n",
    )
    .unwrap();

    // Bad numeric flags via real binary.
    for (flag, val) in [
        ("--k", "0"),
        ("--k", "-1"),
        ("--workers", "0"),
        ("--timeout", "0"),
        ("--timeout", "-5"),
    ] {
        let res = caliper_bin()
            .args(["run", spec.to_str().unwrap(), flag, val])
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(1), "for {flag} {val}");
        assert!(
            String::from_utf8_lossy(&res.stdout).contains(&format!("{flag} must be at least 1")),
            "for {flag} {val}: {}",
            String::from_utf8_lossy(&res.stdout)
        );
    }

    // Missing spec -> exit 1.
    let missing = caliper_bin()
        .args(["run", tmp.path().join("nope.eval.yaml").to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stdout).contains("File not found"));

    // Unknown backend -> exit 2 before any attempt.
    for (flag, target) in [("--model", "foo:bar"), ("--judge-model", "bogus:x")] {
        let res = caliper_bin()
            .args(["run", spec.to_str().unwrap(), flag, target])
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(2));
        let s = String::from_utf8_lossy(&res.stdout);
        assert!(s.contains("Unknown backend"));
        assert!(s.contains(flag));
        assert!(s.contains("claude-code"));
        assert!(s.contains("codex"));
    }

    // Unusable results root -> exit 2 before any attempt.
    let bad = tempfile::tempdir().unwrap();
    fs::create_dir(bad.path().join(".caliper")).unwrap();
    fs::write(bad.path().join(".caliper/results"), "").unwrap();
    let res = caliper_bin()
        .current_dir(bad.path())
        .args(["run", spec.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(res.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&res.stdout).contains("Cannot save runs"));
}

#[test]
fn run_forwards_all_options_and_saves_to_store_and_output_path() {
    let tmp = tempfile::tempdir().unwrap();
    let spec_dir = tmp.path().join("evals");
    fs::create_dir_all(&spec_dir).unwrap();
    let spec_file = spec_dir.join("sample.eval.yaml");
    fs::write(
        &spec_file,
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n",
    )
    .unwrap();

    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap_clone = Arc::clone(&captured);

    let mut args = default_run_args(spec_file.clone());
    args.k = 3;
    args.workers = 2;
    args.timeout = 30;
    args.fail_fast = 2;
    args.ablate = vec!["grilling".into(), "docs".into()];
    args.model = Some("codex:gpt-5-codex@high".into());
    args.judge_model = Some("pi:claude-sonnet-4-6@low".into());
    args.verbose = true;
    let out_path = tmp.path().join("nested/dir/out.json");
    args.output = Some(out_path.clone());

    let ts = Utc.with_ymd_and_hms(2026, 7, 3, 12, 30, 0).unwrap();
    let finished = make_run_results(
        "sample",
        ts,
        3,
        vec!["grilling".into(), "docs".into()],
        vec![],
        Some(make_attempt(1, Outcome::Pass, 0.5, "passed output text")),
        None,
    );
    let expected_json = finished.clone();

    let mut services = RunServices::for_test(RunStore::new(tmp.path()));
    services.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "codex",
            supports_mcp: true,
        }))
    }));
    services.runner = Some(Box::new(move |inv| {
        let mut log = cap_clone.lock().unwrap();
        log.push(format!(
            "k={} w={} t={} ff={} ablate={:?} uc={:?} eng={}:{:?}@{:?} judge={}:{:?}@{:?}",
            inv.k,
            inv.workers,
            inv.timeout,
            inv.fail_fast_unusable,
            inv.ablate,
            inv.user_customizations,
            inv.engine.backend,
            inv.engine.model,
            inv.engine.effort,
            inv.engine.judge_backend,
            inv.engine.judge_model,
            inv.engine.judge_effort,
        ));
        (inv.on_attempt_done)(AttemptEvent {
            task_id: inv.spec.tasks[0].id.clone(),
            attempt: 1,
            outcome: Outcome::Cheat,
        });
        (inv.on_attempt_done)(AttemptEvent {
            task_id: inv.spec.tasks[0].id.clone(),
            attempt: 2,
            outcome: Outcome::Pass,
        });
        Ok(finished)
    }));

    let mut out = Vec::new();
    let mut stdin = Cursor::new(Vec::<u8>::new());
    let code = run_with(&args, services, &mut stdin, &mut out);
    assert_eq!(code, ExitCode::Ok);

    let summary = &captured.lock().unwrap()[0];
    assert_eq!(
        summary,
        "k=3 w=2 t=30 ff=2 ablate=[\"grilling\", \"docs\"] uc=None eng=codex:Some(\"gpt-5-codex\")@Some(\"high\") judge=pi:Some(\"claude-sonnet-4-6\")@Some(\"low\")"
    );

    // Output file created with parent dirs and matches RunResults.
    let reloaded: RunResults =
        serde_json::from_str(&fs::read_to_string(&out_path).unwrap()).unwrap();
    assert_eq!(reloaded.run.spec, expected_json.run.spec);

    // Saved at store root, NOT beside spec in evals/.
    assert!(!spec_dir.join(".caliper").exists());
    assert!(RunStore::new(tmp.path()).resolve("sample", None).is_some());

    let stdout = String::from_utf8(out).unwrap();
    assert!(stdout.contains("passed output text")); // verbose=true
    assert!(stdout.contains("Results saved to"));
    assert!(stdout.contains("without asking")); // default user_customizations notice
    assert!(!stdout.contains('⚠')); // default is quiet, no warning glyph
}

#[test]
fn run_user_customizations_notices_cover_flag_spec_and_isolated() {
    let tmp = tempfile::tempdir().unwrap();
    let ts = Utc.with_ymd_and_hms(2026, 7, 3, 0, 0, 0).unwrap();

    let cases = [
        ("", false, false, Some("without asking"), Some("⚠")),
        ("", true, false, Some("⚠ --user-customizations"), None),
        ("", false, true, None, Some("without asking")),
        (
            "user_customizations: true\n",
            false,
            false,
            Some("(spec)"),
            None,
        ),
    ];

    for (idx, (prefix, on, off, shown, hidden)) in cases.into_iter().enumerate() {
        let spec = tmp.path().join(format!("s{idx}.eval.yaml"));
        fs::write(
            &spec,
            format!("{prefix}tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"),
        )
        .unwrap();
        let mut args = default_run_args(spec);
        args.user_customizations_on = on;
        args.no_user_customizations = off;

        let finished = make_run_results(&format!("s{idx}"), ts, 1, vec![], vec![], None, None);
        let mut services = RunServices::for_test(RunStore::new(tmp.path()));
        services.harness_factory = Some(Box::new(|_| {
            Ok(Box::new(StubHarness {
                name: "stub",
                supports_mcp: true,
            }))
        }));
        services.runner = Some(Box::new(move |_| Ok(finished)));

        let mut out = Vec::new();
        let mut stdin = Cursor::new(Vec::<u8>::new());
        let code = run_with(&args, services, &mut stdin, &mut out);
        assert_eq!(code, ExitCode::Ok);
        let text = String::from_utf8(out).unwrap();
        if let Some(needle) = shown {
            assert!(
                text.contains(needle),
                "case {idx} missing {needle} in:\n{text}"
            );
        }
        if let Some(needle) = hidden {
            assert!(
                !text.contains(needle),
                "case {idx} unexpectedly had {needle} in:\n{text}"
            );
        }
    }
}

#[test]
fn run_exit_codes_for_noise_probes_hooks_interrupted_save_fallback_and_judge_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let spec = tmp.path().join("sample.eval.yaml");
    fs::write(
        &spec,
        "tasks:\n  - name: One\n    prompt: Do it\n    expect: it worked\n",
    )
    .unwrap();
    let ts = Utc.with_ymd_and_hms(2026, 7, 3, 12, 0, 0).unwrap();

    // 1. All-noise attempts -> exit 2 naming counts.
    let mut noise = make_run_results("sample", ts, 3, vec![], vec![], None, None);
    noise.task_results[0].attempts = vec![
        make_attempt(1, Outcome::InfraError, 0.1, ""),
        make_attempt(2, Outcome::InfraError, 0.1, ""),
        make_attempt(3, Outcome::Timeout, 0.1, ""),
    ];
    let mut s1 = RunServices::for_test(RunStore::new(tmp.path()));
    s1.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "claude-code",
            supports_mcp: false,
        }))
    }));
    s1.runner = Some(Box::new(move |_| Ok(noise)));
    let mut out1 = Vec::new();
    let code1 = run_with(
        &default_run_args(spec.clone()),
        s1,
        &mut Cursor::new(vec![]),
        &mut out1,
    );
    assert_eq!(code1, ExitCode::CannotRun);
    let t1 = String::from_utf8(out1).unwrap();
    assert!(t1.contains("2 infra_error"));
    assert!(t1.contains("1 timeout"));

    // 2. All-not_checked trigger probe -> exit 0.
    let mut probe = make_run_results("sample", ts, 2, vec![], vec![], None, None);
    probe.task_results[0].attempts = vec![
        make_attempt(1, Outcome::NotChecked, 0.1, ""),
        make_attempt(2, Outcome::NotChecked, 0.1, ""),
    ];
    let mut s2 = RunServices::for_test(RunStore::new(tmp.path()));
    s2.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "claude-code",
            supports_mcp: false,
        }))
    }));
    s2.runner = Some(Box::new(move |_| Ok(probe)));
    let mut out2 = Vec::new();
    assert_eq!(
        run_with(
            &default_run_args(spec.clone()),
            s2,
            &mut Cursor::new(vec![]),
            &mut out2
        ),
        ExitCode::Ok
    );

    // 3. Cleanup hook failure on passing attempt -> saves results and exits 2.
    let mut hooked = make_run_results("sample", ts, 1, vec![], vec![], None, None);
    let hf = HookFailure {
        task_id: "task-001".into(),
        attempt: 1,
        phase: HookPhase::Cleanup,
        exit_code: 9,
        output: "cleanup broke".into(),
    };
    hooked.run.hook_failures = vec![hf.clone()];
    hooked.task_results[0].attempts[0].hook_failures = vec![hf];
    let mut s3 = RunServices::for_test(RunStore::new(tmp.path()));
    s3.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "claude-code",
            supports_mcp: false,
        }))
    }));
    s3.runner = Some(Box::new(move |_| Ok(hooked)));
    let mut out3 = Vec::new();
    assert_eq!(
        run_with(
            &default_run_args(spec.clone()),
            s3,
            &mut Cursor::new(vec![]),
            &mut out3
        ),
        ExitCode::CannotRun
    );
    assert!(String::from_utf8(out3)
        .unwrap()
        .contains("Results saved to"));

    // 4. Interrupted run + unwritable --output dir -> warns on --output, saves to store, exits 130!
    let mut inter = make_run_results("sample", ts, 3, vec![], vec![], None, None);
    inter.run.interrupted = true;
    let existing_dir = tmp.path().join("already-a-dir");
    fs::create_dir(&existing_dir).unwrap();
    let mut args4 = default_run_args(spec.clone());
    args4.output = Some(existing_dir);
    let mut s4 = RunServices::for_test(RunStore::new(tmp.path()));
    s4.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "claude-code",
            supports_mcp: false,
        }))
    }));
    s4.runner = Some(Box::new(move |_| Ok(inter)));
    let mut out4 = Vec::new();
    assert_eq!(
        run_with(&args4, s4, &mut Cursor::new(vec![]), &mut out4),
        ExitCode::Interrupted
    );
    let t4 = String::from_utf8(out4).unwrap();
    assert!(t4.contains("Could not write --output"));
    assert!(t4.contains("Results saved to"));

    // 5. Store save failure -> writes temp fallback file, shows "Run not saved" panel, exits 2!
    let finished5 = make_run_results("sample", ts, 1, vec![], vec![], None, None);
    let mut s5 = RunServices::for_test(RunStore::new(tmp.path()));
    s5.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "claude-code",
            supports_mcp: false,
        }))
    }));
    s5.save_override = Some(Box::new(|_, _| {
        Err(RunStoreError::Io(std::io::Error::other(
            "No space left on device",
        )))
    }));
    s5.runner = Some(Box::new(move |_| Ok(finished5)));
    let mut out5 = Vec::new();
    assert_eq!(
        run_with(
            &default_run_args(spec.clone()),
            s5,
            &mut Cursor::new(vec![]),
            &mut out5
        ),
        ExitCode::CannotRun
    );
    let t5 = String::from_utf8(out5).unwrap();
    assert!(t5.contains("Run not saved"));
    assert!(t5.contains("It was written to "));
    // Clean up temp fallback file mentioned in output.
    if let Some(after) = t5.split("It was written to ").nth(1) {
        if let Some(path_str) = after.split(" instead.").next() {
            let p = Path::new(path_str.trim());
            assert!(p.is_file(), "fallback file should exist at {}", p.display());
            let _ = fs::remove_file(p);
        }
    }

    // 6. Missing judge CLI inside before_attempts -> refuses with exit 2 and "No judge" panel!
    let mut args6 = default_run_args(spec.clone());
    args6.model = Some("codex".into());
    args6.judge_model = Some("pi".into());
    let mut s6 = RunServices::for_test(RunStore::new(tmp.path()));
    s6.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "codex",
            supports_mcp: false,
        }))
    }));
    s6.check_judge_cli = Some(Box::new(|eng, sp| {
        caliper_cli::commands::engine::check_judge_cli_with(eng, sp, |_, _| true)
    }));
    s6.runner = Some(Box::new(|inv| {
        let _ = (inv.before_attempts)();
        Err(RunError::InvalidInput(
            "should be superseded by before_err".into(),
        ))
    }));
    let mut out6 = Vec::new();
    assert_eq!(
        run_with(&args6, s6, &mut Cursor::new(vec![]), &mut out6),
        ExitCode::CannotRun
    );
    let t6 = String::from_utf8(out6).unwrap();
    assert!(t6.contains("No judge"));
    assert!(t6.contains("--judge-model pi"));

    // 7. Missing Python 3 for an `assert:` spec inside before_attempts -> exit 2 + "No Python" panel!
    let assert_spec = tmp.path().join("assert_only.eval.yaml");
    fs::write(
        &assert_spec,
        "tasks:\n  - name: Check\n    prompt: Go\n    assert: assert True\n",
    )
    .unwrap();
    let mut args7 = default_run_args(assert_spec);
    args7.model = Some("codex".into());
    let mut s7 = RunServices::for_test(RunStore::new(tmp.path()));
    s7.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "codex",
            supports_mcp: false,
        }))
    }));
    s7.check_assert_python = Some(Box::new(|sp| {
        caliper_cli::commands::engine::check_assert_python_with(sp, || {
            Err("`python3` not found on PATH".into())
        })
    }));
    s7.runner = Some(Box::new(|inv| {
        let _ = (inv.before_attempts)();
        Err(RunError::InvalidInput(
            "should be superseded by before_err".into(),
        ))
    }));
    let mut out7 = Vec::new();
    assert_eq!(
        run_with(&args7, s7, &mut Cursor::new(vec![]), &mut out7),
        ExitCode::CannotRun
    );
    let t7 = String::from_utf8(out7).unwrap();
    assert!(t7.contains("No Python"), "got:\n{t7}");
    assert!(t7.contains("Python 3"), "got:\n{t7}");
}

#[test]
fn run_interactive_login_recovery_and_terminal_gate() {
    // Terminal interactivity gate checks CI, coding agent markers, TTY, and foreground pgrp.
    assert!(is_interactive_with(|_| false, true, true, Some(true)));
    assert!(!is_interactive_with(|_| false, true, true, Some(false)));
    assert!(!is_interactive_with(|_| false, false, true, Some(true)));
    assert!(!is_interactive_with(|k| k == "CI", true, true, Some(true)));
    for &marker in CODING_AGENT_MARKERS {
        assert!(
            !is_interactive_with(|k| k == marker, true, true, Some(true)),
            "marker {marker} must disable interactive prompt"
        );
    }

    let tmp = tempfile::tempdir().unwrap();
    let spec = tmp.path().join("sample.eval.yaml");
    fs::write(
        &spec,
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n",
    )
    .unwrap();
    let ts = Utc.with_ymd_and_hms(2026, 7, 3, 12, 0, 0).unwrap();

    let login_err = || {
        HarnessError::login_required(
            "Run `claude auth login`.",
            "claude-code",
            Some(vec!["claude".into(), "auth".into(), "login".into()]),
        )
    };

    // Case A: Non-interactive never prompts and exits 2.
    let mut s_non = RunServices::for_test(RunStore::new(tmp.path()));
    s_non.interactive_login = Some(false);
    s_non.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "claude-code",
            supports_mcp: false,
        }))
    }));
    s_non.runner = Some(Box::new(move |_| {
        Err(RunError::Environment(
            caliper_harness::EnvironmentError::Harness(login_err()),
        ))
    }));
    let mut out_non = Vec::new();
    assert_eq!(
        run_with(
            &default_run_args(spec.clone()),
            s_non,
            &mut Cursor::new(b"y\n".to_vec()),
            &mut out_non,
        ),
        ExitCode::CannotRun
    );
    let t_non = String::from_utf8(out_non).unwrap();
    assert!(t_non.contains("Not logged in"));
    assert!(!t_non.contains("Log in to"));

    // Case B: Interactive "y\n" on RunAborted saves partial FIRST, runs login, and re-execs!
    let store_b = tempfile::tempdir().unwrap();
    let logins = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let reruns = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let logins_c = Arc::clone(&logins);
    let reruns_c = Arc::clone(&reruns);
    let partial = make_run_results("sample", ts, 1, vec![], vec![], None, None);

    let mut s_yes = RunServices::for_test(RunStore::new(store_b.path()));
    s_yes.interactive_login = Some(true);
    s_yes.argv = vec!["caliper".into(), "run".into(), "sample.eval.yaml".into()];
    s_yes.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "claude-code",
            supports_mcp: false,
        }))
    }));
    s_yes.runner = Some(Box::new(move |_| {
        Err(RunError::Aborted(Box::new(RunAborted {
            cause: login_err(),
            results: partial,
        })))
    }));
    s_yes.login_exec = Some(Box::new(move |cmd| {
        logins_c.lock().unwrap().push(cmd.to_vec());
        Ok(0)
    }));
    s_yes.reexec = Some(Box::new(move |argv| {
        reruns_c.lock().unwrap().push(argv.to_vec());
        ExitCode::Ok
    }));
    let mut out_yes = Vec::new();
    let code_yes = run_with(
        &default_run_args(spec.clone()),
        s_yes,
        &mut Cursor::new(b"y\n".to_vec()),
        &mut out_yes,
    );
    assert_eq!(code_yes, ExitCode::Ok);
    let t_yes = String::from_utf8(out_yes).unwrap();
    assert!(t_yes.contains("Results saved to"));
    assert!(t_yes.contains("Log in to claude-code now with `claude auth login`?"));
    assert!(t_yes.contains("Logged in. Rerunning the eval."));
    assert!(RunStore::new(store_b.path())
        .resolve("sample", None)
        .is_some());
    assert_eq!(
        *logins.lock().unwrap(),
        vec![vec!["claude", "auth", "login"]]
    );
    assert_eq!(
        *reruns.lock().unwrap(),
        vec![vec!["caliper", "run", "sample.eval.yaml"]]
    );

    // Case C: Interactive "n\n" and EOF ("") exit 2 without running login.
    for answer in ["n\n", ""] {
        let called = Arc::new(AtomicBool::new(false));
        let called_c = Arc::clone(&called);
        let mut s_no = RunServices::for_test(RunStore::new(tmp.path()));
        s_no.interactive_login = Some(true);
        s_no.harness_factory = Some(Box::new(|_| {
            Ok(Box::new(StubHarness {
                name: "claude-code",
                supports_mcp: false,
            }))
        }));
        s_no.runner = Some(Box::new(move |_| {
            Err(RunError::Environment(
                caliper_harness::EnvironmentError::Harness(login_err()),
            ))
        }));
        s_no.login_exec = Some(Box::new(move |_| {
            called_c.store(true, Ordering::SeqCst);
            Ok(0)
        }));
        let mut out_no = Vec::new();
        assert_eq!(
            run_with(
                &default_run_args(spec.clone()),
                s_no,
                &mut Cursor::new(answer.as_bytes().to_vec()),
                &mut out_no,
            ),
            ExitCode::CannotRun
        );
        assert!(!called.load(Ordering::SeqCst));
    }

    // Case D: Login exits non-zero -> reports failure, no reexec, exits 2.
    let mut s_fail = RunServices::for_test(RunStore::new(tmp.path()));
    s_fail.interactive_login = Some(true);
    s_fail.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "claude-code",
            supports_mcp: false,
        }))
    }));
    s_fail.runner = Some(Box::new(move |_| {
        Err(RunError::Environment(
            caliper_harness::EnvironmentError::Harness(login_err()),
        ))
    }));
    s_fail.login_exec = Some(Box::new(|_| Ok(1)));
    let mut out_fail = Vec::new();
    assert_eq!(
        run_with(
            &default_run_args(spec.clone()),
            s_fail,
            &mut Cursor::new(b"y\n".to_vec()),
            &mut out_fail,
        ),
        ExitCode::CannotRun
    );
    assert!(String::from_utf8(out_fail)
        .unwrap()
        .contains("`claude auth login` did not complete the login."));

    // Case E: Login binary missing (io::Error) -> reports Could not run, exits 2.
    let mut s_miss = RunServices::for_test(RunStore::new(tmp.path()));
    s_miss.interactive_login = Some(true);
    s_miss.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "claude-code",
            supports_mcp: false,
        }))
    }));
    s_miss.runner = Some(Box::new(move |_| {
        Err(RunError::Environment(
            caliper_harness::EnvironmentError::Harness(login_err()),
        ))
    }));
    s_miss.login_exec = Some(Box::new(|_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No such file or directory",
        ))
    }));
    let mut out_miss = Vec::new();
    assert_eq!(
        run_with(
            &default_run_args(spec.clone()),
            s_miss,
            &mut Cursor::new(b"y\n".to_vec()),
            &mut out_miss,
        ),
        ExitCode::CannotRun
    );
    assert!(String::from_utf8(out_miss)
        .unwrap()
        .contains("Could not run `claude auth login`"));

    // Case F: LoginRequired with command=None (pi) never prompts.
    let mut s_pi = RunServices::for_test(RunStore::new(tmp.path()));
    s_pi.interactive_login = Some(true);
    s_pi.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "pi",
            supports_mcp: false,
        }))
    }));
    s_pi.runner = Some(Box::new(move |_| {
        Err(RunError::Environment(
            caliper_harness::EnvironmentError::Harness(HarnessError::login_required(
                "Run `pi`, then `/login`.",
                "pi",
                None,
            )),
        ))
    }));
    let mut out_pi = Vec::new();
    assert_eq!(
        run_with(
            &default_run_args(spec),
            s_pi,
            &mut Cursor::new(b"y\n".to_vec()),
            &mut out_pi,
        ),
        ExitCode::CannotRun
    );
    assert!(!String::from_utf8(out_pi).unwrap().contains("Log in to"));
}

#[test]
fn telemetry_backend_resolution_matches_allowlist() {
    use caliper_cli::cli::telemetry_backend_for_run;

    assert_eq!(
        telemetry_backend_for_run(Some("codex")).as_deref(),
        Some("codex")
    );
    assert_eq!(
        telemetry_backend_for_run(Some("pi:secret")).as_deref(),
        Some("pi")
    );
    assert_eq!(
        telemetry_backend_for_run(Some("hermes:secret")).as_deref(),
        Some("hermes")
    );
    assert_eq!(
        telemetry_backend_for_run(Some("claude:secret")).as_deref(),
        Some("claude-code")
    );
    assert_eq!(
        telemetry_backend_for_run(Some("secret-model")).as_deref(),
        Some("claude-code")
    );
    assert_eq!(
        telemetry_backend_for_run(Some("customer-backend:secret")),
        None
    );
}

#[test]
fn command_error_builder_helpers_preserve_fields() {
    let err = CommandError::cannot_run("plain").with_title("Custom");
    assert_eq!(err.code, ExitCode::CannotRun);
    assert_eq!(err.body, "plain");
    assert_eq!(err.title.as_deref(), Some("Custom"));
}

#[test]
fn run_end_to_end_through_real_harness_runner_and_before_attempts_judge_check() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join(".git")).unwrap();
    let spec_dir = tmp.path().join("evals");
    fs::create_dir_all(&spec_dir).unwrap();

    // 1. Real `caliper_harness::run` executing an `assert:` spec with StubHarness.
    let assert_spec = spec_dir.join("sample.eval.yaml");
    fs::write(
        &assert_spec,
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n",
    )
    .unwrap();
    let mut args = default_run_args(assert_spec);
    args.k = 2;
    args.workers = 1;
    let mut services = RunServices::for_test(RunStore::discover(Some(&spec_dir)));
    services.harness_factory = Some(Box::new(|_| {
        Ok(Box::new(StubHarness {
            name: "stub",
            supports_mcp: false,
        }))
    }));
    let mut out = Vec::new();
    let code = run_with(&args, services, &mut Cursor::new(vec![]), &mut out);
    assert_eq!(
        code,
        ExitCode::Ok,
        "out:\n{}",
        String::from_utf8_lossy(&out)
    );
    assert!(!spec_dir.join(".caliper").exists());

    // Report from project root finds the run filed from evals/.
    let rep = caliper_bin()
        .current_dir(tmp.path())
        .args(["report", "sample", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(rep.status.code(), Some(0));
    let rep_json: Value = serde_json::from_slice(&rep.stdout).unwrap();
    assert_eq!(rep_json["run"]["spec"], "sample");
    assert_eq!(
        rep_json["task_results"][0]["attempts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 2. Real `caliper_harness::run` aborts before any attempt when judge CLI is missing on `expect:`.
    let expect_spec = spec_dir.join("expect.eval.yaml");
    fs::write(
        &expect_spec,
        "tasks:\n  - name: One\n    prompt: Do it\n    expect: it worked\n",
    )
    .unwrap();
    let mut args2 = default_run_args(expect_spec);
    args2.k = 1;
    args2.model = Some("codex".into());
    args2.judge_model = Some("pi".into());
    let ran_attempt = Arc::new(AtomicBool::new(false));
    let ran_attempt_c = Arc::clone(&ran_attempt);

    struct NeverRunHarness(Arc<AtomicBool>);
    impl HarnessBackend for NeverRunHarness {
        fn name(&self) -> &str {
            "codex"
        }
        fn run(&self, _ctx: &RunContext) -> Result<AttemptResult, HarnessError> {
            self.0.store(true, Ordering::SeqCst);
            Ok(AttemptResult::new(Vec::new(), "ok", 0, 0.1))
        }
    }

    let mut services2 = RunServices::for_test(RunStore::new(tmp.path()));
    services2.harness_factory = Some(Box::new(move |_| {
        Ok(Box::new(NeverRunHarness(ran_attempt_c)))
    }));
    services2.check_judge_cli = Some(Box::new(|eng, sp| {
        caliper_cli::commands::engine::check_judge_cli_with(eng, sp, |_, _| true)
    }));
    let mut out2 = Vec::new();
    let code2 = run_with(&args2, services2, &mut Cursor::new(vec![]), &mut out2);
    assert_eq!(code2, ExitCode::CannotRun);
    assert!(
        !ran_attempt.load(Ordering::SeqCst),
        "must not run any attempt"
    );
    let text2 = String::from_utf8(out2).unwrap();
    assert!(text2.contains("No judge"));
    assert!(text2.contains("--judge-model pi"));
}
