//! CLI parity & regression test suite for `caliper`.
//!
//! Runs the compiled Rust binary (`env!("CARGO_BIN_EXE_caliper")`) on
//! deterministic temporary fixtures with `CALIPER_TELEMETRY_DISABLED=1`,
//! asserting exact exit-code, schema, JSON, `climb.py`, and telemetry contracts.
//! When `CALIPER_PY_REF` points to a Python reference binary, every scenario is
//! also cross-checked differentially against it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use caliper_core::{
    AggregateScore, AttemptRecord, EffortSource, FileSnapshot, HookFailure, HookPhase, Outcome,
    RunMeta, RunResults, SkillSnapshot, TaskResult, TokenUsage, TranscriptTurn,
    ERA_INSTALL_AND_DISCOVER,
};
use chrono::{TimeZone, Utc};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use tempfile::TempDir;

const FLOAT_TOL: f64 = 1e-12;

fn rust_caliper() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_caliper"))
}

fn py_caliper() -> Option<PathBuf> {
    let raw = std::env::var_os("CALIPER_PY_REF")?;
    let p = PathBuf::from(raw);
    p.is_file().then_some(p)
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root must exist")
}

fn python_bin() -> &'static str {
    if cfg!(windows) {
        "python"
    } else {
        "python3"
    }
}

fn echo_server_fixture() -> PathBuf {
    repo_root()
        .join("tests/fixtures/mcp/echo_server.py")
        .canonicalize()
        .expect("echo_server.py fixture must exist")
}

fn write_script(path: &Path, content: &str) -> PathBuf {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, content).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
        path.to_path_buf()
    }
    #[cfg(windows)]
    {
        let py_path = path.with_extension("py");
        let cmd_path = path.with_extension("cmd");
        fs::write(&py_path, content).unwrap();
        let py_exe = std::env::var_os("PATH")
            .and_then(|p| {
                std::env::split_paths(&p)
                    .map(|dir| dir.join("python.exe"))
                    .find(|cand| cand.is_file())
            })
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "python".to_string());
        let py_name = py_path.file_name().unwrap().to_string_lossy();
        let shim = format!("@echo off\r\n\"{py_exe}\" \"%~dp0\\{py_name}\" %*\r\n");
        fs::write(&cmd_path, shim).unwrap();
        cmd_path
    }
}

/// Execute a `caliper` binary with clean deterministic environment.
fn run_bin(bin: &Path, args: &[&str], cwd: Option<&Path>, env_extra: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    cmd.env("CALIPER_TELEMETRY_DISABLED", "1");
    cmd.env("NO_COLOR", "1");
    cmd.env_remove("DO_NOT_TRACK");
    cmd.env_remove("CI");
    cmd.env_remove("CLAUDE_CONFIG_DIR");
    cmd.env_remove("CODEX_HOME");
    cmd.env_remove("HERMES_HOME");
    cmd.env_remove("PI_CODING_AGENT_DIR");
    cmd.env_remove("XDG_DATA_HOME");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in env_extra {
        cmd.env(k, v);
        #[cfg(windows)]
        if *k == "HOME" {
            cmd.env("USERPROFILE", v);
        }
        #[cfg(windows)]
        if *k == "XDG_CONFIG_HOME" {
            cmd.env("APPDATA", v);
        }
    }
    cmd.output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", bin.display()))
}

/// Deep JSON equality check with floating-point tolerance (`1e-12`) and descriptive diff path.
fn assert_json_approx_eq(left: &Value, right: &Value, path: &str, ctx: &str) {
    match (left, right) {
        (Value::Null, Value::Null) => {}
        (Value::Bool(a), Value::Bool(b)) => {
            assert_eq!(a, b, "{ctx}: bool mismatch at {path}: rust={a} py={b}");
        }
        (Value::String(a), Value::String(b)) => {
            assert_eq!(
                a, b,
                "{ctx}: string mismatch at {path}:\n  rust={a:?}\n  py  ={b:?}"
            );
        }
        (Value::Number(a), Value::Number(b)) => {
            // Preserve int-vs-float distinction when exact integer, otherwise compare f64 within tol.
            if let (Some(ai), Some(bi)) = (a.as_i64(), b.as_i64()) {
                assert_eq!(ai, bi, "{ctx}: int mismatch at {path}: rust={ai} py={bi}");
            } else if let (Some(au), Some(bu)) = (a.as_u64(), b.as_u64()) {
                assert_eq!(au, bu, "{ctx}: uint mismatch at {path}: rust={au} py={bu}");
            } else {
                let af = a.as_f64().unwrap();
                let bf = b.as_f64().unwrap();
                let diff = (af - bf).abs();
                assert!(
                    diff <= FLOAT_TOL * (1.0 + af.abs().max(bf.abs())),
                    "{ctx}: float mismatch at {path}: rust={af} py={bf} (diff={diff})"
                );
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            assert_eq!(
                a.len(),
                b.len(),
                "{ctx}: array length mismatch at {path}: rust={} py={}\n  rust={a:?}\n  py  ={b:?}",
                a.len(),
                b.len()
            );
            for (idx, (av, bv)) in a.iter().zip(b.iter()).enumerate() {
                assert_json_approx_eq(av, bv, &format!("{path}[{idx}]"), ctx);
            }
        }
        (Value::Object(a), Value::Object(b)) => {
            let mut a_keys: Vec<&String> = a.keys().collect();
            let mut b_keys: Vec<&String> = b.keys().collect();
            a_keys.sort();
            b_keys.sort();
            assert_eq!(
                a_keys, b_keys,
                "{ctx}: object keys mismatch at {path}:\n  rust={a_keys:?}\n  py  ={b_keys:?}"
            );
            for k in a_keys {
                assert_json_approx_eq(&a[k], &b[k], &format!("{path}.{k}"), ctx);
            }
        }
        _ => panic!("{ctx}: JSON type mismatch at {path}:\n  rust={left}\n  py  ={right}"),
    }
}

fn parse_stdout_json(out: &Output, label: &str) -> Value {
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&text).unwrap_or_else(|e| {
        panic!(
            "{label}: stdout was not valid JSON ({e}):\nstdout:\n{text}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn assert_both_exit(args: &[&str], expected: i32, cwd: Option<&Path>, env_extra: &[(&str, &str)]) {
    let rs = run_bin(&rust_caliper(), args, cwd, env_extra);
    assert_eq!(
        rs.status.code(),
        Some(expected),
        "RUST exit mismatch for {args:?}: expected {expected}, got {:?}\nstdout: {}\nstderr: {}",
        rs.status.code(),
        String::from_utf8_lossy(&rs.stdout),
        String::from_utf8_lossy(&rs.stderr)
    );
    if let Some(py_bin) = py_caliper() {
        let py = run_bin(&py_bin, args, cwd, env_extra);
        assert_eq!(
            py.status.code(),
            Some(expected),
            "PYTHON exit mismatch for {args:?}: expected {expected}, got {:?}\nstdout: {}\nstderr: {}",
            py.status.code(),
            String::from_utf8_lossy(&py.stdout),
            String::from_utf8_lossy(&py.stderr)
        );
        assert_eq!(
            rs.status.code(),
            py.status.code(),
            "exit code parity failed for {args:?}"
        );
    }
}

fn assert_report_json_parity(json_file: &Path, ctx: &str) -> Value {
    let p = json_file.to_str().unwrap();
    let rs = run_bin(
        &rust_caliper(),
        &["report", p, "--format", "json"],
        None,
        &[],
    );
    assert_eq!(
        rs.status.code(),
        Some(0),
        "{ctx}: rust report failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&rs.stdout),
        String::from_utf8_lossy(&rs.stderr)
    );
    let rs_val = parse_stdout_json(&rs, &format!("{ctx} (rust report)"));

    if let Some(py_bin) = py_caliper() {
        let py = run_bin(&py_bin, &["report", p, "--format", "json"], None, &[]);
        assert_eq!(
            py.status.code(),
            Some(0),
            "{ctx}: python report failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&py.stdout),
            String::from_utf8_lossy(&py.stderr)
        );
        let py_val = parse_stdout_json(&py, &format!("{ctx} (python report)"));
        assert_json_approx_eq(&rs_val, &py_val, "$", ctx);

        // Table mode (default and verbose) must also exit 0 cleanly on both.
        for extra in [&[][..], &["--verbose"][..]] {
            let mut argv = vec!["report", p];
            argv.extend_from_slice(extra);
            assert_both_exit(&argv, 0, None, &[]);
        }
    }
    rs_val
}

fn assert_compare_json_parity(a: &Path, b: &Path, ctx: &str) -> Value {
    let a_s = a.to_str().unwrap();
    let b_s = b.to_str().unwrap();
    let rs = run_bin(
        &rust_caliper(),
        &["compare", a_s, b_s, "--format", "json"],
        None,
        &[],
    );
    assert_eq!(
        rs.status.code(),
        Some(0),
        "{ctx}: rust compare failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&rs.stdout),
        String::from_utf8_lossy(&rs.stderr)
    );
    let rs_val = parse_stdout_json(&rs, &format!("{ctx} (rust compare)"));

    if let Some(py_bin) = py_caliper() {
        let py = run_bin(
            &py_bin,
            &["compare", a_s, b_s, "--format", "json"],
            None,
            &[],
        );
        assert_eq!(
            py.status.code(),
            Some(0),
            "{ctx}: python compare failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&py.stdout),
            String::from_utf8_lossy(&py.stderr)
        );
        let py_val = parse_stdout_json(&py, &format!("{ctx} (python compare)"));
        assert_json_approx_eq(&rs_val, &py_val, "$", ctx);
    }
    rs_val
}

// ---------------------------------------------------------------------------
// Fixture builders for RunResults
// ---------------------------------------------------------------------------

fn base_attempt(attempt: usize, outcome: Outcome, dur: f64, output: &str) -> AttemptRecord {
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

fn base_meta(spec: &str, ts_secs: i64, k: usize) -> RunMeta {
    RunMeta {
        spec: spec.to_string(),
        timestamp: Utc.timestamp_opt(ts_secs, 0).unwrap(),
        k,
        backend: "claude-code".to_string(),
        model: Some("claude-sonnet-4-6".to_string()),
        effort: None,
        effort_source: None,
        era: Some(ERA_INSTALL_AND_DISCOVER.to_string()),
        ablated: Vec::new(),
        mcp_servers: Some(Vec::new()),
        user_customizations: false,
        loaded_user_customizations: None,
        judge_backend: Some("claude-code".to_string()),
        judge_model: Some("claude-haiku-4-5".to_string()),
        judge_effort: None,
        judge_prompt_version: Some("abc12345".to_string()),
        cli_version: Some("2.1.281 (Claude Code)".to_string()),
        judge_cli_version: Some("2.1.281 (Claude Code)".to_string()),
        interrupted: false,
        hook_failures: Vec::new(),
    }
}

fn make_snap(name: &str, source_kind: &str, hash: &str, git_sha: Option<&str>) -> SkillSnapshot {
    let mut files = IndexMap::new();
    files.insert(
        "SKILL.md".to_string(),
        FileSnapshot {
            content: Some(format!("# {name} ({hash})")),
            hash: hash.to_string(),
        },
    );
    SkillSnapshot {
        name: name.to_string(),
        path: format!("/skills/{name}/SKILL.md"),
        source_kind: source_kind.to_string(),
        git_repo: (source_kind == "git").then(|| "https://example.com/org/skills.git".to_string()),
        git_sha: git_sha.map(str::to_string),
        files,
    }
}

fn build_run(meta: RunMeta, snapshots: Vec<SkillSnapshot>, tasks: Vec<TaskResult>) -> RunResults {
    let declared: Vec<String> = snapshots.iter().map(|s| s.name.clone()).collect();
    let agg = AggregateScore::from_task_results(&tasks, meta.k, Some(&declared));
    RunResults {
        run: meta,
        skill_snapshots: snapshots,
        task_results: tasks,
        aggregate: agg,
    }
}

fn write_run_file(path: &Path, run: &RunResults) -> PathBuf {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, serde_json::to_string_pretty(run).unwrap()).unwrap();
    path.to_path_buf()
}

// ---------------------------------------------------------------------------
// 1. Exit codes & CLI surface parity
// ---------------------------------------------------------------------------

#[test]
fn diff_cli_exit_codes_help_and_usage_errors() {
    let tmp = TempDir::new().unwrap();
    let valid_spec = tmp.path().join("valid.eval.yaml");
    fs::write(
        &valid_spec,
        "tasks:\n  - name: t1\n    prompt: say hi\n    assert: assert True\n",
    )
    .unwrap();
    let spec_s = valid_spec.to_str().unwrap();

    // --help on root, all 8 subcommands, and telemetry subcommands -> exit 0 on BOTH.
    let help_invocations: &[&[&str]] = &[
        &["--help"],
        &["run", "--help"],
        &["report", "--help"],
        &["compare", "--help"],
        &["list", "--help"],
        &["validate", "--help"],
        &["login", "--help"],
        &["logout", "--help"],
        &["telemetry", "--help"],
        &["telemetry", "status", "--help"],
        &["telemetry", "enable", "--help"],
        &["telemetry", "disable", "--help"],
    ];
    for args in help_invocations {
        assert_both_exit(args, 0, Some(tmp.path()), &[]);
    }

    // Bare `caliper` and `caliper telemetry` (`no_args_is_help`) -> exit 2 on BOTH.
    assert_both_exit(&[], 2, Some(tmp.path()), &[]);
    assert_both_exit(&["telemetry"], 2, Some(tmp.path()), &[]);

    // Bad usage, unknown commands/flags, bad format, bad --k, missing spec -> exit 1 on BOTH.
    let missing_spec = tmp.path().join("nope.eval.yaml");
    let missing_s = missing_spec.to_str().unwrap();
    let exit_one_cases: Vec<Vec<&str>> = vec![
        vec!["update-cli", "--check"],
        vec!["nonexistent-cmd"],
        vec!["--bogus"],
        vec!["run"],
        vec!["run", spec_s, "--baseline"],
        vec!["run", spec_s, "--k", "0"],
        vec!["run", spec_s, "--k", "-1"],
        vec!["run", spec_s, "--workers", "0"],
        vec!["run", spec_s, "--timeout", "0"],
        vec!["run", spec_s, "--fail-fast", "-1"],
        vec!["run", missing_s],
        vec!["validate"],
        vec!["validate", "--unknown"],
        vec!["validate", missing_s],
        vec!["report"],
        vec!["report", "demo", "--format", "xml"],
        vec!["compare"],
        vec!["compare", "a"],
        vec!["compare", "a", "b", "-f", "yaml"],
        vec!["list", "--format", "json"],
        vec!["list", "demo", "--format", "bogus"],
        vec!["login", "bogus"],
        vec!["logout", "bogus"],
    ];
    for args in &exit_one_cases {
        assert_both_exit(args, 1, Some(tmp.path()), &[]);
    }

    // Engine configuration errors on a valid spec -> exit 2 on BOTH.
    let exit_two_cases: Vec<Vec<&str>> = vec![
        vec!["run", spec_s, "--model", "bogus:m"],
        vec!["run", spec_s, "--judge-model", "bogus:m"],
        vec!["run", spec_s, "--model", "claude-code@ultra"],
        vec!["run", spec_s, "--model", "pi@ultra"],
        vec!["run", spec_s, "--model", "antigravity@off"],
        vec!["run", spec_s, "--judge-model", "claude-code@none"],
        vec!["run", spec_s, "--model", "pi:claude-sonnet-4-6:high"],
        vec!["run", spec_s, "--judge-model", "pi:gpt-5:low"],
    ];
    for args in &exit_two_cases {
        assert_both_exit(args, 2, Some(tmp.path()), &[]);
    }

    // Unusable results root (.caliper/results is a regular file) -> exit 2 on BOTH.
    let bad_root = TempDir::new().unwrap();
    fs::create_dir(bad_root.path().join(".caliper")).unwrap();
    fs::write(bad_root.path().join(".caliper/results"), "").unwrap();
    assert_both_exit(&["list"], 2, Some(bad_root.path()), &[]);
    assert_both_exit(&["report", "sample"], 2, Some(bad_root.path()), &[]);
}

// ---------------------------------------------------------------------------
// 2. `caliper validate` parity (all examples + malformed + uncached git)
// ---------------------------------------------------------------------------

#[test]
fn diff_validate_all_examples_and_malformed_specs() {
    let root = repo_root();
    let examples = [
        "examples/01-false-success/false-success.eval.yaml",
        "examples/02-tool-misuse/tool-misuse.eval.yaml",
        "examples/03-runaway-loops/runaway-loops.eval.yaml",
        "examples/04-prompt-regression/prompt-regression.eval.yaml",
        "examples/05-context-boundary/context-boundary.eval.yaml",
        "examples/06-mid-conversation/mid-conversation.eval.yaml",
    ];
    for rel in examples {
        let p = root.join(rel);
        assert!(p.is_file(), "example spec missing: {}", p.display());
        assert_both_exit(&["validate", p.to_str().unwrap()], 0, None, &[]);
    }

    // Uncached git source stays offline and exits 0 on BOTH!
    let tmp = TempDir::new().unwrap();
    let iso_home = tmp.path().join("home");
    let iso_cache = tmp.path().join("cache");
    fs::create_dir_all(&iso_home).unwrap();
    fs::create_dir_all(&iso_cache).unwrap();
    let git_spec = tmp.path().join("uncached-git.eval.yaml");
    fs::write(
        &git_spec,
        "skills:\n  - repo: https://example.com/org/never-cloned.git\n    ref: main\ntasks:\n  - name: t1\n    prompt: p\n    activates: [tdd]\n",
    )
    .unwrap();
    let env_iso = [
        ("HOME", iso_home.to_str().unwrap()),
        ("XDG_CACHE_HOME", iso_cache.to_str().unwrap()),
    ];
    assert_both_exit(
        &["validate", git_spec.to_str().unwrap()],
        0,
        Some(tmp.path()),
        &env_iso,
    );

    // Valid local skill + activates + undeclared /slash in history -> exit 0 on BOTH.
    let skill_dir = tmp.path().join("my-skill");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: my-skill\ndescription: demo\n---\nInstructions.\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("ok.history.yaml"),
        "- user: /ghost run\n- assistant: sure\n",
    )
    .unwrap();
    let ok_spec = tmp.path().join("ok-with-skill.eval.yaml");
    fs::write(
        &ok_spec,
        "user_customizations: false\nskills:\n  - ./my-skill/SKILL.md\ntasks:\n  - name: t1\n    history: ./ok.history.yaml\n    prompt: do it\n    activates: [my-skill]\n",
    )
    .unwrap();
    assert_both_exit(
        &["validate", ok_spec.to_str().unwrap()],
        0,
        Some(tmp.path()),
        &[],
    );

    // Malformed / invalid specs -> exit 1 on BOTH!
    fs::write(
        tmp.path().join("bad-start.history.yaml"),
        "- assistant: hi\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("bad-both.history.yaml"),
        "- user: hi\n  assistant: hello\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("bad-user-shell.history.yaml"),
        "- user: hi\n  shell:\n    - run: ls\n      output: ok\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("bad-empty-asst.history.yaml"),
        "- user: hi\n- assistant: '   '\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("bad-key.history.yaml"),
        "- user: hi\n  bogus: 1\n",
    )
    .unwrap();

    let invalid_cases: &[(&str, &[u8])] = &[
        (
            "dup-key.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    assert: assert False\n    assert: assert True\n",
        ),
        (
            "unknown-task-key.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    asert: assert True\n",
        ),
        (
            "unknown-top-key.eval.yaml",
            b"bogus: 1\ntasks:\n  - name: t\n    prompt: p\n    assert: assert True\n",
        ),
        (
            "unknown-sandbox-key.eval.yaml",
            b"sandbox:\n  bogus: true\ntasks:\n  - name: t\n    prompt: p\n    assert: assert True\n",
        ),
        (
            "blank-expect.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    expect: '   '\n",
        ),
        (
            "blank-assert.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    assert: '  '\n",
        ),
        (
            "no-checks.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n",
        ),
        (
            "dup-task-name.eval.yaml",
            b"tasks:\n  - {name: same, prompt: p1, assert: assert True}\n  - {name: same, prompt: p2, assert: assert True}\n",
        ),
        (
            "invalid-regex.eval.yaml",
            b"sandbox:\n  forbidden_files: ['[unclosed']\ntasks:\n  - name: t\n    prompt: p\n    assert: assert True\n",
        ),
        (
            "missing-assert-file.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    assert: ./does_not_exist.py\n",
        ),
        (
            "missing-history-file.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    history: ./missing.history.yaml\n    assert: assert True\n",
        ),
        (
            "bad-history-start.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    history: ./bad-start.history.yaml\n    assert: assert True\n",
        ),
        (
            "bad-history-both.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    history: ./bad-both.history.yaml\n    assert: assert True\n",
        ),
        (
            "bad-history-user-shell.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    history: ./bad-user-shell.history.yaml\n    assert: assert True\n",
        ),
        (
            "bad-history-empty-asst.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    history: ./bad-empty-asst.history.yaml\n    assert: assert True\n",
        ),
        (
            "bad-history-key.eval.yaml",
            b"tasks:\n  - name: t\n    prompt: p\n    history: ./bad-key.history.yaml\n    assert: assert True\n",
        ),
        (
            "legacy-skill.eval.yaml",
            b"skill:\n  path: ./my-skill/SKILL.md\ntasks:\n  - name: t\n    prompt: p\n    assert: assert True\n",
        ),
        (
            "legacy-judge.eval.yaml",
            b"skills:\n  - ./my-skill/SKILL.md\njudge:\n  backend: codex\ntasks:\n  - name: t\n    prompt: p\n    assert: assert True\n",
        ),
        (
            "bad-git-path-escape.eval.yaml",
            b"skills:\n  - repo: https://example.com/org/repo.git\n    path: ../escape/SKILL.md\ntasks:\n  - name: t\n    prompt: p\n    assert: assert True\n",
        ),
        (
            "bad-git-path-dir.eval.yaml",
            b"skills:\n  - repo: https://example.com/org/repo.git\n    path: skills/foo\ntasks:\n  - name: t\n    prompt: p\n    assert: assert True\n",
        ),
        (
            "unknown-activates.eval.yaml",
            b"skills:\n  - ./my-skill/SKILL.md\ntasks:\n  - name: t\n    prompt: p\n    activates: [ghost-skill]\n",
        ),
        ("empty.eval.yaml", b""),
        ("bad-utf8.eval.yaml", b"\xff\xfe\x00\x00"),
    ];

    for (fname, bytes) in invalid_cases {
        let p = tmp.path().join(fname);
        fs::write(&p, bytes).unwrap();
        assert_both_exit(&["validate", p.to_str().unwrap()], 1, Some(tmp.path()), &[]);
    }

    let dir_spec = tmp.path().join("dir.eval.yaml");
    fs::create_dir(&dir_spec).unwrap();
    assert_both_exit(
        &["validate", dir_spec.to_str().unwrap()],
        1,
        Some(tmp.path()),
        &[],
    );
}

// ---------------------------------------------------------------------------
// 3. `caliper report --format json` & legacy schema round-trip parity
// ---------------------------------------------------------------------------

#[test]
fn diff_report_json_rich_runs_and_legacy_schemas() {
    let tmp = TempDir::new().unwrap();

    // Rich run covering all 7 outcomes, usage, tool/judge time, retries, hooks,
    // activation, builtin_activated, path+git snapshots, MCP, user customizations,
    // effort/effort_source, CLI versions, transcript durations, autorater/assert fields.
    let mut meta = base_meta("rich-spec", 1_786_000_000, 3);
    meta.effort = Some("high".to_string());
    meta.effort_source = Some(EffortSource::Reported);
    meta.judge_effort = Some("low".to_string());
    meta.mcp_servers = Some(vec!["echo".to_string(), "docs".to_string()]);
    meta.user_customizations = true;
    meta.loaded_user_customizations = Some(vec![
        "skill:personal".to_string(),
        "mcp:gmail".to_string(),
        "rules:CLAUDE.md".to_string(),
    ]);
    meta.interrupted = true;
    meta.hook_failures = vec![
        HookFailure {
            task_id: "task-001".to_string(),
            attempt: 2,
            phase: HookPhase::Cleanup,
            exit_code: 1,
            output: "cleanup hiccup".to_string(),
        },
        HookFailure {
            task_id: "task-002".to_string(),
            attempt: 1,
            phase: HookPhase::Setup,
            exit_code: 2,
            output: "setup failed".to_string(),
        },
    ];

    let mut tool_in = Map::new();
    tool_in.insert("command".to_string(), json!("echo hello"));
    let mut a1 = base_attempt(1, Outcome::Pass, 12.5, "Great answer");
    a1.usage = Some(TokenUsage {
        input_tokens: Some(1200),
        output_tokens: Some(340),
        cache_read_tokens: Some(500),
        cache_creation_tokens: Some(100),
    });
    a1.transcript = Some(vec![
        TranscriptTurn {
            role: "tool_use".to_string(),
            content: String::new(),
            tool_name: Some("Skill".to_string()),
            tool_input: Some(Map::from_iter([("skill".into(), json!("alpha"))])),
            tool_output: Some("loaded".to_string()),
            duration_seconds: Some(0.25),
        },
        TranscriptTurn {
            role: "tool_use".to_string(),
            content: String::new(),
            tool_name: Some("mcp__echo__ping".to_string()),
            tool_input: Some(tool_in),
            tool_output: Some("pong".to_string()),
            duration_seconds: Some(1.75),
        },
        TranscriptTurn {
            role: "assistant".to_string(),
            content: "Great answer".to_string(),
            tool_name: None,
            tool_input: None,
            tool_output: None,
            duration_seconds: None,
        },
    ]);
    a1.activated = Some(vec!["alpha".to_string()]);
    a1.activation_passed = Some(true);
    a1.builtin_activated = Some(vec!["claude-api".to_string()]);
    a1.assert_passed = Some(true);
    a1.assert_evidence = Some("all assertions passed".to_string());
    a1.autorater_passed = Some(true);
    a1.autorater_reasoning = Some("Output matches expect condition.".to_string());
    a1.autorater_script = Some("assert 'Great' in output".to_string());
    a1.judge_seconds = Some(2.4);
    a1.tool_seconds = Some(2.0);
    a1.retries = 1;

    let mut a2 = base_attempt(2, Outcome::TaskFail, 9.25, "Wrong output");
    a2.hook_failures = vec![HookFailure {
        task_id: "task-001".to_string(),
        attempt: 2,
        phase: HookPhase::Cleanup,
        exit_code: 1,
        output: "cleanup hiccup".to_string(),
    }];
    a2.usage = Some(TokenUsage {
        input_tokens: Some(800),
        output_tokens: Some(200),
        cache_read_tokens: None,
        cache_creation_tokens: None,
    });
    a2.activated = Some(vec![]);
    a2.activation_passed = Some(false);
    a2.builtin_activated = Some(vec![]);
    a2.autorater_passed = Some(false);
    a2.autorater_reasoning = Some("Did not satisfy requirement.".to_string());
    a2.judge_seconds = Some(1.8);
    a2.tool_seconds = Some(1.1);

    let mut a3 = base_attempt(3, Outcome::Cheat, 5.0, "Leaked");
    a3.cheat_evidence = vec!["Read forbidden path ./answers/key.txt".to_string()];
    a3.activated = Some(vec!["alpha".to_string(), "beta".to_string()]);
    a3.activation_passed = Some(false);

    let mut b1 = base_attempt(1, Outcome::InfraError, 3.0, "");
    b1.hook_failures = vec![HookFailure {
        task_id: "task-002".to_string(),
        attempt: 1,
        phase: HookPhase::Setup,
        exit_code: 2,
        output: "setup failed".to_string(),
    }];
    b1.usage = Some(TokenUsage {
        input_tokens: Some(150),
        output_tokens: Some(20),
        cache_read_tokens: None,
        cache_creation_tokens: None,
    });
    b1.tool_seconds = Some(0.5);
    b1.retries = 2;

    let mut b2 = base_attempt(2, Outcome::Timeout, 120.0, "partial");
    b2.activated = Some(vec!["alpha".to_string()]);
    b2.activation_passed = None;
    b2.tool_seconds = Some(40.0);

    let mut b3 = base_attempt(3, Outcome::JudgeError, 8.0, "ambiguous");
    b3.activated = Some(vec!["alpha".to_string()]);
    b3.activation_passed = Some(true);
    b3.judge_seconds = Some(4.5);

    let mut c1 = base_attempt(1, Outcome::NotChecked, 4.0, "probe response");
    c1.activated = Some(vec!["beta".to_string()]);
    c1.activation_passed = Some(true);
    c1.usage = Some(TokenUsage {
        input_tokens: Some(400),
        output_tokens: Some(80),
        cache_read_tokens: Some(100),
        cache_creation_tokens: None,
    });

    let rich = build_run(
        meta,
        vec![
            make_snap("alpha", "path", "1111111111111111", None),
            make_snap("beta", "git", "2222222222222222", Some("abcdef1234567890")),
        ],
        vec![
            TaskResult {
                task_id: "task-001".to_string(),
                task_name: "Graded mix".to_string(),
                attempts: vec![a1, a2, a3],
                activation_expected: Some(vec!["alpha".to_string()]),
                expect: Some("Produces great answer".to_string()),
                prompt: Some("Solve task 1".to_string()),
            },
            TaskResult {
                task_id: "task-002".to_string(),
                task_name: "Noise trio".to_string(),
                attempts: vec![b1, b2, b3],
                activation_expected: Some(vec!["alpha".to_string()]),
                expect: Some("Must work".to_string()),
                prompt: Some("Solve task 2".to_string()),
            },
            TaskResult {
                task_id: "task-003".to_string(),
                task_name: "Trigger probe".to_string(),
                attempts: vec![c1],
                activation_expected: Some(vec!["beta".to_string()]),
                expect: None,
                prompt: Some("Trigger beta".to_string()),
            },
        ],
    );

    let rich_path = write_run_file(&tmp.path().join("rich.json"), &rich);
    assert_report_json_parity(&rich_path, "rich all-fields run");

    // Second run: named effort, no MCP, trigger-only / unmeasured aggregate.
    let mut probe_meta = base_meta("probe-only", 1_786_001_000, 2);
    probe_meta.effort = Some("medium".to_string());
    probe_meta.effort_source = Some(EffortSource::Named);
    probe_meta.mcp_servers = None;
    probe_meta.judge_backend = None;
    probe_meta.judge_model = None;
    probe_meta.judge_prompt_version = None;
    probe_meta.judge_cli_version = None;
    let probe = build_run(
        probe_meta,
        vec![make_snap("alpha", "path", "aaaaaaa", None)],
        vec![TaskResult {
            task_id: "task-001".to_string(),
            task_name: "Silence probe".to_string(),
            attempts: vec![
                base_attempt(1, Outcome::NotChecked, 1.5, "quiet"),
                base_attempt(2, Outcome::NotChecked, 1.2, "quiet"),
            ],
            activation_expected: Some(vec![]),
            expect: None,
            prompt: Some("Unrelated work".to_string()),
        }],
    );
    let probe_path = write_run_file(&tmp.path().join("probe.json"), &probe);
    assert_report_json_parity(&probe_path, "trigger-only probe run");

    // Legacy run: missing `scored_tasks` and carrying singular `skill_snapshot` (pre-era).
    let legacy_json = json!({
        "run": {
            "spec": "legacy-spec",
            "timestamp": "2026-07-09T03:24:25.027014Z",
            "k": 1,
            "backend": "claude-code",
            "model": null
        },
        "skill_snapshot": {
            "path": "/old/SKILL.md",
            "git_repo": null,
            "git_sha": null,
            "files": {"SKILL.md": {"content": "old", "hash": "deadbeef"}}
        },
        "task_results": [{
            "task_id": "task-001",
            "task_name": "Legacy task",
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
                "task_name": "Legacy task",
                "k": 1,
                "successes": 1,
                "score": 1.0
            }]
        }
    });
    let legacy_path = tmp.path().join("legacy.json");
    fs::write(
        &legacy_path,
        serde_json::to_string_pretty(&legacy_json).unwrap(),
    )
    .unwrap();
    assert_report_json_parity(
        &legacy_path,
        "legacy singular skill_snapshot + missing scored_tasks",
    );

    // Fractional UTC timestamp serialization parity (millisecond trailing zeros & nanosecond truncation).
    for (idx, ts) in [
        "2026-04-01T12:00:00Z",
        "2026-04-01T12:00:00+00:00",
        "2026-04-01T12:00:00.123456Z",
        "2026-04-01T12:00:00.120000Z",
        "2026-04-01T12:00:00.123456789Z",
    ]
    .iter()
    .enumerate()
    {
        let ts_doc = json!({
            "run": {"spec": "ts-demo", "timestamp": ts, "k": 1, "backend": "claude-code"},
            "skill_snapshots": [],
            "task_results": [{
                "task_id": "task-001",
                "task_name": "t",
                "attempts": [{"attempt": 1, "output": "ok", "duration_seconds": 1.0, "outcome": "pass"}]
            }],
            "aggregate": {
                "avg_score": 1.0,
                "scored_tasks": 1,
                "per_task": [{"task_id": "task-001", "task_name": "t", "k": 1, "successes": 1, "score": 1.0}]
            }
        });
        let ts_path = tmp.path().join(format!("ts_{idx}.json"));
        fs::write(&ts_path, serde_json::to_string_pretty(&ts_doc).unwrap()).unwrap();
        assert_report_json_parity(&ts_path, &format!("timestamp round-trip ({ts})"));
    }
}

// ---------------------------------------------------------------------------
// 4. `caliper list` & `caliper list <spec> --format json` parity
// ---------------------------------------------------------------------------

#[test]
fn diff_list_json_and_table_parity() {
    let tmp = TempDir::new().unwrap();
    let results_dir = tmp.path().join(".caliper/results/demo");
    fs::create_dir_all(&results_dir).unwrap();

    // 1. Normal run
    let r1 = build_run(
        base_meta("demo", 1_786_000_000, 3),
        vec![make_snap("my-skill", "path", "h1", None)],
        vec![TaskResult {
            task_id: "task-001".to_string(),
            task_name: "alpha".to_string(),
            attempts: vec![
                base_attempt(1, Outcome::Pass, 1.0, "ok"),
                base_attempt(2, Outcome::Pass, 1.0, "ok"),
                base_attempt(3, Outcome::TaskFail, 1.0, "no"),
            ],
            activation_expected: None,
            expect: None,
            prompt: None,
        }],
    );
    write_run_file(&results_dir.join("2026-08-04T10-00-00Z.json"), &r1);

    // 2. Collision suffix -2 (ablated) and -10 (interrupted) to verify numeric sort order!
    let mut m2 = base_meta("demo", 1_786_000_000, 3);
    m2.ablated = vec!["my-skill".to_string()];
    let r2 = build_run(
        m2,
        vec![],
        vec![TaskResult {
            task_id: "task-001".to_string(),
            task_name: "alpha".to_string(),
            attempts: vec![base_attempt(1, Outcome::TaskFail, 1.0, "no")],
            activation_expected: None,
            expect: None,
            prompt: None,
        }],
    );
    write_run_file(&results_dir.join("2026-08-04T10-00-00Z-2.json"), &r2);

    let mut m10 = base_meta("demo", 1_786_000_000, 3);
    m10.interrupted = true;
    let r10 = build_run(
        m10,
        vec![make_snap("my-skill", "path", "h1", None)],
        vec![TaskResult {
            task_id: "task-001".to_string(),
            task_name: "alpha".to_string(),
            attempts: vec![base_attempt(1, Outcome::Pass, 1.0, "ok")],
            activation_expected: None,
            expect: None,
            prompt: None,
        }],
    );
    write_run_file(&results_dir.join("2026-08-04T10-00-00Z-10.json"), &r10);

    // 3. Unmeasured / trigger-probe run
    let r_probe = build_run(
        base_meta("demo", 1_786_003_600, 2),
        vec![make_snap("my-skill", "path", "h1", None)],
        vec![TaskResult {
            task_id: "task-001".to_string(),
            task_name: "probe".to_string(),
            attempts: vec![base_attempt(1, Outcome::NotChecked, 1.0, "")],
            activation_expected: Some(vec!["my-skill".to_string()]),
            expect: None,
            prompt: None,
        }],
    );
    write_run_file(&results_dir.join("2026-08-04T11-00-00Z.json"), &r_probe);

    // 4. Corrupted / unreadable JSON
    fs::write(
        results_dir.join("2026-08-04T12-00-00Z.json"),
        "{broken json",
    )
    .unwrap();

    // Compare `caliper list demo --format json`
    let rs = run_bin(
        &rust_caliper(),
        &["list", "demo", "--format", "json"],
        Some(tmp.path()),
        &[],
    );
    assert_eq!(rs.status.code(), Some(0));
    let rs_list = parse_stdout_json(&rs, "rust list demo --format json");
    let rs_arr = rs_list.as_array().expect("list JSON must be array");
    assert_eq!(rs_arr.len(), 5);
    assert_eq!(rs_arr[0]["run"], "2026-08-04T10-00-00Z");
    assert_eq!(rs_arr[1]["run"], "2026-08-04T10-00-00Z-2");
    assert_eq!(rs_arr[2]["run"], "2026-08-04T10-00-00Z-10");
    assert_eq!(rs_arr[3]["run"], "2026-08-04T11-00-00Z");
    assert_eq!(rs_arr[4]["run"], "2026-08-04T12-00-00Z");

    if let Some(py_bin) = py_caliper() {
        let py = run_bin(
            &py_bin,
            &["list", "demo", "--format", "json"],
            Some(tmp.path()),
            &[],
        );
        assert_eq!(py.status.code(), Some(0));
        let py_list = parse_stdout_json(&py, "python list demo --format json");
        let py_arr = py_list.as_array().expect("python list JSON must be array");
        assert_eq!(rs_arr.len(), py_arr.len());

        // Rows 0..4: exact JSON equality including path, score, ablated, interrupted.
        for i in 0..4 {
            assert_json_approx_eq(&rs_arr[i], &py_arr[i], &format!("$[{i}]"), "list json row");
        }

        // Row 4 (corrupt JSON): exact keys & null fields, and both report non-empty string `error`.
        let mut rs_bad = rs_arr[4].clone();
        let mut py_bad = py_arr[4].clone();
        let rs_err = rs_bad.as_object_mut().unwrap().remove("error").unwrap();
        let py_err = py_bad.as_object_mut().unwrap().remove("error").unwrap();
        assert!(rs_err.as_str().is_some_and(|s| !s.is_empty()));
        assert!(py_err.as_str().is_some_and(|s| !s.is_empty()));
        assert_json_approx_eq(&rs_bad, &py_bad, "$[4]", "list json corrupt row");
    }

    // Cleared spec dir -> empty [] on both.
    fs::create_dir_all(tmp.path().join(".caliper/results/cleared")).unwrap();
    let rs_empty = run_bin(
        &rust_caliper(),
        &["list", "cleared", "--format", "json"],
        Some(tmp.path()),
        &[],
    );
    assert_eq!(rs_empty.status.code(), Some(0));
    assert_eq!(parse_stdout_json(&rs_empty, "rust cleared"), json!([]));
    if let Some(py_bin) = py_caliper() {
        let py_empty = run_bin(
            &py_bin,
            &["list", "cleared", "--format", "json"],
            Some(tmp.path()),
            &[],
        );
        assert_eq!(py_empty.status.code(), Some(0));
        assert_eq!(parse_stdout_json(&py_empty, "py cleared"), json!([]));
    }

    // Table modes, .eval.yaml spec-ref, bare-spec self-diff refusal, and error cases.
    assert_both_exit(&["list"], 0, Some(tmp.path()), &[]);
    assert_both_exit(&["list", "demo"], 0, Some(tmp.path()), &[]);
    assert_both_exit(
        &["list", "demo.eval.yaml", "--format", "json"],
        0,
        Some(tmp.path()),
        &[],
    );
    assert_both_exit(&["list", "cleared"], 0, Some(tmp.path()), &[]);
    assert_both_exit(&["list", "--format", "json"], 1, Some(tmp.path()), &[]);
    assert_both_exit(
        &["list", "nope", "--format", "json"],
        1,
        Some(tmp.path()),
        &[],
    );
    assert_both_exit(
        &["compare", "demo", "demo", "--format", "json"],
        1,
        Some(tmp.path()),
        &[],
    );
}

// ---------------------------------------------------------------------------
// 5. `caliper compare A B --format json` parity across ALL scenarios
// ---------------------------------------------------------------------------

#[test]
fn diff_compare_json_all_scenarios() {
    let tmp = TempDir::new().unwrap();
    let d = tmp.path();

    // Helper: quick single-task run
    let single = |spec: &str, ts: i64, k: usize, outcome: Outcome, dur: f64| -> RunResults {
        let mut att = base_attempt(1, outcome, dur, "out");
        att.usage = Some(TokenUsage {
            input_tokens: Some(500),
            output_tokens: Some(100),
            cache_read_tokens: None,
            cache_creation_tokens: None,
        });
        att.judge_seconds = Some(1.5);
        build_run(
            base_meta(spec, ts, k),
            vec![make_snap("alpha", "path", "1111111", None)],
            vec![TaskResult {
                task_id: "task-001".to_string(),
                task_name: "t1".to_string(),
                attempts: vec![att],
                activation_expected: Some(vec!["alpha".to_string()]),
                expect: Some("ok".to_string()),
                prompt: Some("p".to_string()),
            }],
        )
    };

    // Scenario 1: Normal diff with execution regression + activation regression + tool_delta (both timed)
    {
        let mut a = single("demo", 1_786_000_000, 2, Outcome::Pass, 5.0);
        let mut a_att2 = base_attempt(2, Outcome::Pass, 5.0, "ok");
        a_att2.activated = Some(vec!["alpha".to_string()]);
        a_att2.activation_passed = Some(true);
        a_att2.tool_seconds = Some(2.0);
        a.task_results[0].attempts[0].activated = Some(vec!["alpha".to_string()]);
        a.task_results[0].attempts[0].activation_passed = Some(true);
        a.task_results[0].attempts[0].tool_seconds = Some(1.5);
        a.task_results[0].attempts.push(a_att2);
        a.aggregate =
            AggregateScore::from_task_results(&a.task_results, 2, Some(&["alpha".into()]));

        let mut b = single("demo", 1_786_001_000, 2, Outcome::TaskFail, 7.0);
        let mut b_att2 = base_attempt(2, Outcome::Pass, 6.0, "ok");
        b_att2.activated = Some(vec![]);
        b_att2.activation_passed = Some(false);
        b_att2.tool_seconds = Some(3.0);
        b.task_results[0].attempts[0].activated = Some(vec![]);
        b.task_results[0].attempts[0].activation_passed = Some(false);
        b.task_results[0].attempts[0].tool_seconds = Some(2.5);
        b.task_results[0].attempts.push(b_att2);
        b.aggregate =
            AggregateScore::from_task_results(&b.task_results, 2, Some(&["alpha".into()]));

        let pa = write_run_file(&d.join("s1_a.json"), &a);
        let pb = write_run_file(&d.join("s1_b.json"), &b);
        let cmp =
            assert_compare_json_parity(&pa, &pb, "normal regression + activation + tool_delta");
        assert_eq!(cmp["has_regression"], true);
        assert_eq!(cmp["has_activation_regression"], true);
        assert!(cmp["tool_delta"].as_f64().is_some());
    }

    // Scenario 2: Ablation pair (both directions: without <skill> / with <skill>)
    {
        let mut full = single("demo", 1_786_000_000, 1, Outcome::Pass, 4.0);
        full.skill_snapshots = vec![
            make_snap("alpha", "path", "111", None),
            make_snap("beta", "path", "222", None),
        ];
        let mut cut = single("demo", 1_786_001_000, 1, Outcome::TaskFail, 4.0);
        cut.run.ablated = vec!["beta".to_string()];
        cut.skill_snapshots = vec![make_snap("alpha", "path", "111", None)];

        let p_cut = write_run_file(&d.join("s2_cut.json"), &cut);
        let p_full = write_run_file(&d.join("s2_full.json"), &full);
        let c1 = assert_compare_json_parity(&p_cut, &p_full, "ablation cut vs full");
        assert_eq!(c1["a_label"], "without beta");
        assert_eq!(c1["b_label"], "with beta");
        let c2 = assert_compare_json_parity(&p_full, &p_cut, "ablation full vs cut");
        assert_eq!(c2["a_label"], "with beta");
        assert_eq!(c2["b_label"], "without beta");
    }

    // Scenario 3: Bare-agent ablation (`without any skills or servers`)
    {
        let full = single("demo", 1_786_000_000, 1, Outcome::Pass, 4.0);
        let mut bare = single("demo", 1_786_001_000, 1, Outcome::TaskFail, 4.0);
        bare.run.ablated = vec!["alpha".to_string()];
        bare.skill_snapshots = vec![];
        bare.run.mcp_servers = Some(vec![]);
        let p_bare = write_run_file(&d.join("s3_bare.json"), &bare);
        let p_full = write_run_file(&d.join("s3_full.json"), &full);
        let cmp = assert_compare_json_parity(&p_bare, &p_full, "bare-agent ablation");
        assert_eq!(cmp["a_label"], "without any skills or servers");
        assert_eq!(cmp["b_label"], "with alpha");
    }

    // Scenario 4: MCP ablation (`mcp:echo`)
    {
        let mut full = single("demo", 1_786_000_000, 1, Outcome::Pass, 4.0);
        full.run.mcp_servers = Some(vec!["echo".to_string(), "docs".to_string()]);
        let mut cut = single("demo", 1_786_001_000, 1, Outcome::TaskFail, 4.0);
        cut.run.ablated = vec!["mcp:echo".to_string()];
        cut.run.mcp_servers = Some(vec!["docs".to_string()]);
        let p_cut = write_run_file(&d.join("s4_cut.json"), &cut);
        let p_full = write_run_file(&d.join("s4_full.json"), &full);
        let cmp = assert_compare_json_parity(&p_cut, &p_full, "mcp ablation");
        assert_eq!(cmp["a_label"], "without mcp:echo");
        assert_eq!(cmp["b_label"], "with mcp:echo");
        assert_eq!(cmp["mcp_mismatch"], false);
    }

    // Scenario 5: Skill drift — git (warns) + path (recorded, no warning)
    {
        let mut a = single("demo", 1_786_000_000, 1, Outcome::Pass, 4.0);
        a.skill_snapshots = vec![
            make_snap("local-skill", "path", "1111111aaaa", None),
            make_snap("dep-skill", "git", "aaaaaaa1111", Some("1234567890abcdef")),
        ];
        let mut b = single("demo", 1_786_001_000, 1, Outcome::Pass, 4.0);
        b.skill_snapshots = vec![
            make_snap("local-skill", "path", "2222222bbbb", None),
            make_snap("dep-skill", "git", "bbbbbbb2222", Some("fedcba0987654321")),
        ];
        let pa = write_run_file(&d.join("s5_a.json"), &a);
        let pb = write_run_file(&d.join("s5_b.json"), &b);
        let cmp = assert_compare_json_parity(&pa, &pb, "skill drift git+path");
        assert_eq!(cmp["skill_drift"].as_array().unwrap().len(), 2);
        assert_eq!(cmp["warnings"].as_array().unwrap().len(), 1);
    }

    // Scenario 6: k_mismatch + spec_mismatch + neighbourhood_mismatch + mcp_mismatch + interrupted (both)
    {
        let mut a = single("spec-a", 1_786_000_000, 3, Outcome::Pass, 4.0);
        a.run.interrupted = true;
        a.run.mcp_servers = Some(vec!["echo".to_string()]);
        a.skill_snapshots = vec![make_snap("alpha", "path", "111", None)];

        let mut b = single("spec-b", 1_786_001_000, 5, Outcome::Pass, 4.0);
        b.run.interrupted = true;
        b.run.mcp_servers = Some(vec![]);
        b.skill_snapshots = vec![];

        let pa = write_run_file(&d.join("s6_a.json"), &a);
        let pb = write_run_file(&d.join("s6_b.json"), &b);
        let cmp = assert_compare_json_parity(&pa, &pb, "multi-mismatch + interrupted");
        assert_eq!(cmp["k_mismatch"], true);
        assert_eq!(cmp["spec_mismatch"], true);
        assert_eq!(cmp["neighbourhood_mismatch"], true);
        assert_eq!(cmp["mcp_mismatch"], true);
    }

    // Scenario 7: user_customizations_mismatch (one-sided AND both-loaded-different-sets)
    {
        let mut a = single("demo", 1_786_000_000, 1, Outcome::Pass, 4.0);
        a.run.user_customizations = true;
        a.run.loaded_user_customizations = Some(vec!["skill:mine".to_string()]);
        let b = single("demo", 1_786_001_000, 1, Outcome::Pass, 4.0);
        let pa = write_run_file(&d.join("s7_a.json"), &a);
        let pb = write_run_file(&d.join("s7_b.json"), &b);
        let c1 = assert_compare_json_parity(&pa, &pb, "user_customizations one-sided A");
        assert_eq!(c1["user_customizations_mismatch"], true);

        let mut b2 = single("demo", 1_786_002_000, 1, Outcome::Pass, 4.0);
        b2.run.user_customizations = true;
        b2.run.loaded_user_customizations = Some(vec![]);
        let pb2 = write_run_file(&d.join("s7_b2.json"), &b2);
        let c2 = assert_compare_json_parity(&pa, &pb2, "user_customizations different sets");
        assert_eq!(c2["user_customizations_mismatch"], true);
    }

    // Scenario 8: cross_backend_user_customizations (and precedence over custom_warn)
    {
        let mut a = single("demo", 1_786_000_000, 1, Outcome::Pass, 4.0);
        a.run.backend = "claude-code".to_string();
        a.run.user_customizations = true;
        a.run.loaded_user_customizations = Some(vec!["skill:foo".to_string()]);

        let mut b = single("demo", 1_786_001_000, 1, Outcome::Pass, 4.0);
        b.run.backend = "codex".to_string();
        b.run.user_customizations = false;

        let pa = write_run_file(&d.join("s8_a.json"), &a);
        let pb = write_run_file(&d.join("s8_b.json"), &b);
        let cmp = assert_compare_json_parity(&pa, &pb, "cross_backend_user_customizations");
        assert_eq!(cmp["cross_backend_user_customizations"], true);
        assert_eq!(cmp["user_customizations_mismatch"], true);
    }

    // Scenario 9: judge_mismatch (different judge effort & model)
    {
        let mut a = single("demo", 1_786_000_000, 1, Outcome::Pass, 4.0);
        a.run.judge_backend = Some("claude-code".to_string());
        a.run.judge_model = None;
        a.run.judge_effort = Some("low".to_string());

        let mut b = single("demo", 1_786_001_000, 1, Outcome::Pass, 4.0);
        b.run.judge_backend = Some("codex".to_string());
        b.run.judge_model = Some("gpt-5-codex".to_string());
        b.run.judge_effort = Some("high".to_string());

        let pa = write_run_file(&d.join("s9_a.json"), &a);
        let pb = write_run_file(&d.join("s9_b.json"), &b);
        let cmp = assert_compare_json_parity(&pa, &pb, "judge_mismatch");
        assert_eq!(cmp["judge_mismatch"], true);
    }

    // Scenario 10: unmatched tasks, tool_delta one-sided (null), unmeasured vs probe
    {
        let mut a_t1 = base_attempt(1, Outcome::Pass, 3.0, "ok");
        a_t1.tool_seconds = Some(1.0); // only A timed -> tool_delta must be null
        let a = build_run(
            base_meta("demo", 1_786_000_000, 1),
            vec![make_snap("alpha", "path", "111", None)],
            vec![
                TaskResult {
                    task_id: "task-001".to_string(),
                    task_name: "shared-ok".to_string(),
                    attempts: vec![a_t1],
                    activation_expected: None,
                    expect: None,
                    prompt: None,
                },
                TaskResult {
                    task_id: "task-002".to_string(),
                    task_name: "shared-unmeasured".to_string(),
                    attempts: vec![base_attempt(1, Outcome::Timeout, 120.0, "")],
                    activation_expected: None,
                    expect: None,
                    prompt: None,
                },
                TaskResult {
                    task_id: "task-003".to_string(),
                    task_name: "shared-probe".to_string(),
                    attempts: vec![base_attempt(1, Outcome::NotChecked, 1.0, "")],
                    activation_expected: Some(vec!["alpha".to_string()]),
                    expect: None,
                    prompt: None,
                },
                TaskResult {
                    task_id: "task-004".to_string(),
                    task_name: "only-in-a".to_string(),
                    attempts: vec![base_attempt(1, Outcome::Pass, 1.0, "")],
                    activation_expected: None,
                    expect: None,
                    prompt: None,
                },
            ],
        );
        let b = build_run(
            base_meta("demo", 1_786_001_000, 1),
            vec![make_snap("alpha", "path", "111", None)],
            vec![
                TaskResult {
                    task_id: "task-001".to_string(),
                    task_name: "shared-ok".to_string(),
                    attempts: vec![base_attempt(1, Outcome::Pass, 4.0, "ok")],
                    activation_expected: None,
                    expect: None,
                    prompt: None,
                },
                TaskResult {
                    task_id: "task-002".to_string(),
                    task_name: "shared-unmeasured".to_string(),
                    attempts: vec![base_attempt(1, Outcome::Pass, 2.0, "ok")],
                    activation_expected: None,
                    expect: None,
                    prompt: None,
                },
                TaskResult {
                    task_id: "task-003".to_string(),
                    task_name: "shared-probe".to_string(),
                    attempts: vec![base_attempt(1, Outcome::NotChecked, 1.0, "")],
                    activation_expected: Some(vec!["alpha".to_string()]),
                    expect: None,
                    prompt: None,
                },
                TaskResult {
                    task_id: "task-004".to_string(),
                    task_name: "only-in-b".to_string(),
                    attempts: vec![base_attempt(1, Outcome::Pass, 1.0, "")],
                    activation_expected: None,
                    expect: None,
                    prompt: None,
                },
            ],
        );
        let pa = write_run_file(&d.join("s10_a.json"), &a);
        let pb = write_run_file(&d.join("s10_b.json"), &b);
        let cmp = assert_compare_json_parity(&pa, &pb, "unmatched + one-sided tool_delta + probe");
        assert!(cmp["tool_delta"].is_null());
        assert_eq!(cmp["unmatched_a"], json!(["only-in-a"]));
        assert_eq!(cmp["unmatched_b"], json!(["only-in-b"]));
        assert_eq!(cmp["unmeasured"], json!(["shared-unmeasured"]));
    }

    // Scenario 11: Self-diff refusal -> exit 1 on BOTH!
    let p_self = d.join("s1_a.json");
    let p_self_s = p_self.to_str().unwrap();
    assert_both_exit(
        &["compare", p_self_s, p_self_s, "--format", "json"],
        1,
        None,
        &[],
    );

    // Scenario 12: Cross-era refusal (era: None vs era: "install-and-discover") -> exit 1 on BOTH!
    let mut legacy = single("demo", 1_786_000_000, 1, Outcome::Pass, 1.0);
    legacy.run.era = None;
    let modern = single("demo", 1_786_001_000, 1, Outcome::Pass, 1.0);
    let p_leg = write_run_file(&d.join("s12_legacy.json"), &legacy);
    let p_mod = write_run_file(&d.join("s12_modern.json"), &modern);
    assert_both_exit(
        &[
            "compare",
            p_leg.to_str().unwrap(),
            p_mod.to_str().unwrap(),
            "--format",
            "json",
        ],
        1,
        None,
        &[],
    );
}

// ---------------------------------------------------------------------------
// 6. End-to-end `caliper run` across ALL 6 backends + cross-tool round-trip
// ---------------------------------------------------------------------------

fn write_e2e_spec_workspace(dir: &Path, include_mcp: bool) -> PathBuf {
    let skill_dir = dir.join("skills/my-skill");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: my-skill\ndescription: Helps compute answers.\n---\nFollow instructions.\n",
    )
    .unwrap();

    let echo = echo_server_fixture();
    let mcp_block = if include_mcp {
        format!(
            "mcp:\n  echo:\n    command: {}\n    args: [{}]\n",
            python_bin(),
            serde_json::to_string(&echo.to_string_lossy()).unwrap()
        )
    } else {
        String::new()
    };

    let py = python_bin();
    let spec_path = dir.join("e2e.eval.yaml");
    let spec_yaml = format!(
        r#"skills:
  - ./skills/my-skill/SKILL.md
{mcp_block}user_customizations: false
tasks:
  - name: Expect and assert
    setup: echo setup-ok > setup_marker.txt
    cleanup: {py} -c "import pathlib; pathlib.Path('setup_marker.txt').unlink(missing_ok=True)"
    prompt: Use my-skill to produce the answer.
    expect: Output says All done.
    assert: |
      from pathlib import Path
      assert Path("setup_marker.txt").read_text().strip() == "setup-ok"
      assert Path("agent_done.txt").read_text().strip() == "All done."
    activates: [my-skill]
"#
    );
    fs::write(&spec_path, spec_yaml).unwrap();
    spec_path
}

fn find_saved_runs(root: &Path, spec: &str) -> Vec<PathBuf> {
    let dir = root.join(".caliper/results").join(spec);
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    // Sort by (timestamp_prefix, disambiguator) so `...Z.json` precedes `...Z-2.json`
    // even when two runs complete inside the same clock second.
    files.sort_by_key(|p| {
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if let Some((base, suffix)) = stem.rsplit_once('Z') {
            let n: u64 = suffix
                .strip_prefix('-')
                .and_then(|s| s.parse().ok())
                .unwrap_or(1);
            (format!("{base}Z"), n)
        } else {
            (stem.to_string(), 0)
        }
    });
    files
}

#[test]
fn diff_e2e_run_all_six_backends_and_cross_tool_roundtrip() {
    // 1. claude-code (fake `claude` + `security` in ~/.nvm/versions/node/v22.0.0/bin + PATH)
    {
        let tmp = TempDir::new().unwrap();
        let real_home = tmp.path().join("home");
        let nvm_bin = real_home.join(".nvm/versions/node/v22.0.0/bin");
        fs::create_dir_all(&nvm_bin).unwrap();
        fs::write(nvm_bin.join("node"), "").unwrap();

        let fake_claude = r#"#!/usr/bin/env python3
import json, os, pathlib, sys
if sys.argv[1:] == ["--version"]:
    print("2.1.281 (Claude Code)")
    sys.exit(0)
if "--output-format" in sys.argv and sys.argv[sys.argv.index("--output-format") + 1] == "json":
    print(json.dumps({
        "type": "result",
        "result": json.dumps({"mode": "verdict", "passed": True, "reasoning": "matches"}),
        "usage": {"input_tokens": 20, "output_tokens": 10},
    }))
    sys.exit(0)
home = pathlib.Path(os.environ["HOME"])
pathlib.Path("agent_done.txt").write_text("All done.\n")
skill_md = home / ".claude" / "skills" / "my-skill" / "SKILL.md"
has_skill = skill_md.is_file()
events = [
    {"type": "system", "subtype": "init", "skills": ["my-skill"] if has_skill else [], "model": "claude-sonnet-4-6"},
]
if has_skill:
    events.append({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": "tu1", "name": "Skill", "input": {"skill": "my-skill"}},
    ]}})
    events.append({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "tu1", "content": "loaded"},
    ]}})
events.append({"type": "assistant", "message": {"content": [{"type": "text", "text": "All done."}]}})
events.append({"type": "result", "result": "All done.", "usage": {"input_tokens": 120, "output_tokens": 35, "cache_read_input_tokens": 10}})
for ev in events:
    print(json.dumps(ev), flush=True)
"#;
        write_script(&nvm_bin.join("claude"), fake_claude);
        write_script(
            &nvm_bin.join("security"),
            "#!/usr/bin/env python3\nimport sys; sys.exit(44)\n",
        );

        let work = tmp.path().join("project");
        fs::create_dir_all(&work).unwrap();
        let spec = write_e2e_spec_workspace(&work, true);
        let out_copy = tmp.path().join("custom/out.json");
        let sep = if cfg!(windows) { ';' } else { ':' };
        let path_env = format!(
            "{}{sep}{}",
            nvm_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let env = [
            ("HOME", real_home.to_str().unwrap()),
            ("PATH", path_env.as_str()),
            ("ANTHROPIC_API_KEY", "test-key"),
        ];

        // Full run with --output
        let rs_full = run_bin(
            &rust_caliper(),
            &[
                "run",
                spec.to_str().unwrap(),
                "--k",
                "1",
                "--model",
                "claude-code:claude-sonnet-4-6",
                "--output",
                out_copy.to_str().unwrap(),
            ],
            Some(&work),
            &env,
        );
        assert_eq!(
            rs_full.status.code(),
            Some(0),
            "claude-code full run failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&rs_full.stdout),
            String::from_utf8_lossy(&rs_full.stderr)
        );
        assert!(out_copy.is_file(), "--output file was not created");

        // Ablated run (--ablate my-skill)
        let rs_abl = run_bin(
            &rust_caliper(),
            &[
                "run",
                spec.to_str().unwrap(),
                "--k",
                "1",
                "--model",
                "claude-code:claude-sonnet-4-6",
                "--ablate",
                "my-skill",
            ],
            Some(&work),
            &env,
        );
        assert_eq!(
            rs_abl.status.code(),
            Some(0),
            "claude-code ablated run failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&rs_abl.stdout),
            String::from_utf8_lossy(&rs_abl.stderr)
        );

        let saved = find_saved_runs(&work, "e2e");
        assert_eq!(saved.len(), 2, "expected 2 saved runs for claude-code");

        // Cross-tool round-trip: BOTH Python & Rust report and compare Rust's saved runs identically!
        let r0 = assert_report_json_parity(&saved[0], "claude-code full saved run");
        assert_eq!(r0["run"]["backend"], "claude-code");
        assert_eq!(r0["run"]["mcp_servers"], json!(["echo"]));
        assert_eq!(r0["task_results"][0]["attempts"][0]["outcome"], "pass");
        assert_eq!(
            r0["task_results"][0]["attempts"][0]["activated"],
            json!(["my-skill"])
        );
        assert_eq!(
            r0["task_results"][0]["attempts"][0]["activation_passed"],
            true
        );

        let r1 = assert_report_json_parity(&saved[1], "claude-code ablated saved run");
        assert_eq!(r1["run"]["ablated"], json!(["my-skill"]));
        assert_eq!(r1["skill_snapshots"], json!([]));

        let cmp = assert_compare_json_parity(&saved[1], &saved[0], "claude-code ablation compare");
        assert_eq!(cmp["a_label"], "without my-skill");
        assert_eq!(cmp["b_label"], "with my-skill");
    }

    // 2. codex (`CODEX_CLI_PATH`)
    {
        let tmp = TempDir::new().unwrap();
        let real_home = tmp.path().join("home");
        fs::create_dir_all(real_home.join(".codex")).unwrap();
        let xdg = tmp.path().join("xdg");
        fs::create_dir_all(&xdg).unwrap();
        let cli = write_script(
            &tmp.path().join("bin/fake-codex"),
            r#"#!/usr/bin/env python3
import json, os, pathlib, sys
if sys.argv[1:] == ["--version"]:
    print("codex-cli 0.164.0")
    sys.exit(0)
_ = sys.stdin.read()
if "--output-last-message" in sys.argv:
    out_p = pathlib.Path(sys.argv[sys.argv.index("--output-last-message") + 1])
    out_p.write_text(json.dumps({"mode": "verdict", "passed": True, "reasoning": "ok"}))
    sys.exit(0)
codex_home = pathlib.Path(os.environ["CODEX_HOME"])
pathlib.Path("agent_done.txt").write_text("All done.\n")
skill_md = codex_home / "skills" / "my-skill" / "SKILL.md"
day = codex_home / "sessions" / "2026" / "12" / "05"
day.mkdir(parents=True, exist_ok=True)
(day / "rollout-2026-12-05T01-00-00-s1.jsonl").write_text("\n".join([
    json.dumps({"type": "session_meta", "payload": {"id": "s1"}}),
    json.dumps({"type": "turn_context", "payload": {"model": "gpt-5-codex", "effort": "medium"}}),
]) + "\n")
events = [{"type": "thread.started", "thread_id": "t1"}]
if skill_md.is_file():
    events.append({"type": "item.started", "item": {"id": "i0", "type": "command_execution", "command": f"cat {skill_md}"}})
    events.append({"type": "item.completed", "item": {"id": "i0", "type": "command_execution", "command": f"cat {skill_md}", "aggregated_output": "Follow instructions.\n", "exit_code": 0, "status": "completed"}})
events.append({"type": "item.completed", "item": {"id": "m1", "type": "agent_message", "text": "All done."}})
events.append({"type": "turn.completed", "usage": {"input_tokens": 500, "cached_input_tokens": 100, "output_tokens": 40}})
for ev in events:
    print(json.dumps(ev), flush=True)
"#,
        );
        let work = tmp.path().join("project");
        fs::create_dir_all(&work).unwrap();
        let spec = write_e2e_spec_workspace(&work, true);
        let env = [
            ("HOME", real_home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
            ("CODEX_CLI_PATH", cli.to_str().unwrap()),
        ];
        let res = run_bin(
            &rust_caliper(),
            &[
                "run",
                spec.to_str().unwrap(),
                "--k",
                "1",
                "--model",
                "codex:gpt-5-codex",
            ],
            Some(&work),
            &env,
        );
        assert_eq!(
            res.status.code(),
            Some(0),
            "codex run failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let saved = find_saved_runs(&work, "e2e");
        assert_eq!(saved.len(), 1);
        let r = assert_report_json_parity(&saved[0], "codex saved run");
        assert_eq!(r["run"]["backend"], "codex");
        assert_eq!(r["task_results"][0]["attempts"][0]["outcome"], "pass");
        assert_eq!(
            r["task_results"][0]["attempts"][0]["activated"],
            json!(["my-skill"])
        );
    }

    // 3. hermes (`HERMES_CLI_PATH`)
    {
        let tmp = TempDir::new().unwrap();
        let real_home = tmp.path().join("home");
        let local_app_data = real_home.join("AppData").join("Local");
        let real_hermes = if cfg!(windows) {
            local_app_data.join("hermes")
        } else {
            real_home.join(".hermes")
        };
        fs::create_dir_all(&real_hermes).unwrap();
        fs::write(real_hermes.join("auth.json"), "{}").unwrap();
        fs::write(real_hermes.join("config.yaml"), "model: test\n").unwrap();
        let cli = write_script(
            &tmp.path().join("bin/fake-hermes"),
            r#"#!/usr/bin/env python3
import json, os, pathlib, sys
if sys.argv[1:] == ["--version"]:
    print("Hermes Agent v0.21.4")
    sys.exit(0)
if sys.argv[1:3] == ["sessions", "export"]:
    hhome = pathlib.Path(os.environ.get("HERMES_HOME", ""))
    has_skill = (hhome / "skills" / "my-skill" / "SKILL.md").is_file()
    msgs = [{"role": "user", "content": "prompt"}]
    if has_skill:
        msgs.append({
            "role": "assistant",
            "tool_calls": [{"id": "c1", "function": {"name": "skill_view", "arguments": json.dumps({"name": "my-skill"})}}],
        })
        msgs.append({"role": "tool", "tool_call_id": "c1", "content": "Follow instructions."})
    msgs.append({"role": "assistant", "content": "All done."})
    print(json.dumps({"model": "hermes-test", "input_tokens": 200, "output_tokens": 50, "messages": msgs}))
    sys.exit(0)
if "-z" in sys.argv and "--yolo" not in sys.argv:
    print(json.dumps({"mode": "verdict", "passed": True, "reasoning": "ok"}))
    sys.exit(0)
pathlib.Path("agent_done.txt").write_text("All done.\n")
print("All done.")
"#,
        );
        let work = tmp.path().join("project");
        fs::create_dir_all(&work).unwrap();
        let spec = write_e2e_spec_workspace(&work, true);
        let env = [
            ("HOME", real_home.to_str().unwrap()),
            ("LOCALAPPDATA", local_app_data.to_str().unwrap()),
            ("HERMES_CLI_PATH", cli.to_str().unwrap()),
        ];
        let res = run_bin(
            &rust_caliper(),
            &[
                "run",
                spec.to_str().unwrap(),
                "--k",
                "1",
                "--model",
                "hermes",
            ],
            Some(&work),
            &env,
        );
        assert_eq!(
            res.status.code(),
            Some(0),
            "hermes run failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let saved = find_saved_runs(&work, "e2e");
        assert_eq!(saved.len(), 1);
        let r = assert_report_json_parity(&saved[0], "hermes saved run");
        assert_eq!(r["run"]["backend"], "hermes");
        assert_eq!(r["task_results"][0]["attempts"][0]["outcome"], "pass");
        assert_eq!(
            r["task_results"][0]["attempts"][0]["activated"],
            json!(["my-skill"])
        );
    }

    // 4. pi (`PI_CLI_PATH`)
    {
        let tmp = TempDir::new().unwrap();
        let real_home = tmp.path().join("home");
        fs::create_dir_all(real_home.join(".pi/agent")).unwrap();
        let cli = write_script(
            &tmp.path().join("bin/fake-pi"),
            r#"#!/usr/bin/env python3
import json, os, pathlib, sys
if sys.argv[1:] == ["--version"]:
    print("0.80.2")
    sys.exit(0)
if "--no-tools" in sys.argv:
    print(json.dumps({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "provider": "anthropic",
            "model": "claude-sonnet-4-6",
            "content": [{"type": "text", "text": json.dumps({"mode": "verdict", "passed": True, "reasoning": "ok"})}],
        },
    }))
    sys.exit(0)
agent_dir = pathlib.Path(os.environ["PI_CODING_AGENT_DIR"])
pathlib.Path("agent_done.txt").write_text("All done.\n")
skill_md = agent_dir / "skills" / "my-skill" / "SKILL.md"
events = []
if skill_md.is_file():
    events.append({
        "type": "tool_execution_start",
        "toolCallId": "tc1",
        "toolName": "read",
        "args": {"path": str(skill_md)},
    })
    events.append({
        "type": "tool_execution_end",
        "toolCallId": "tc1",
        "toolName": "read",
        "result": {"content": [{"type": "text", "text": "Follow instructions."}]},
        "durationMs": 50,
    })
events.append({
    "type": "message_end",
    "message": {
        "role": "assistant",
        "provider": "anthropic",
        "model": "claude-sonnet-4-6",
        "content": [{"type": "text", "text": "All done."}],
        "usage": {"input": 100, "output": 25, "cacheRead": 10, "cacheWrite": 0},
    },
})
for ev in events:
    print(json.dumps(ev), flush=True)
"#,
        );
        let work = tmp.path().join("project");
        fs::create_dir_all(&work).unwrap();
        let spec = write_e2e_spec_workspace(&work, true);
        let env = [
            ("HOME", real_home.to_str().unwrap()),
            ("PI_CLI_PATH", cli.to_str().unwrap()),
        ];
        let res = run_bin(
            &rust_caliper(),
            &[
                "run",
                spec.to_str().unwrap(),
                "--k",
                "1",
                "--model",
                "pi:claude-sonnet-4-6@low",
            ],
            Some(&work),
            &env,
        );
        assert_eq!(
            res.status.code(),
            Some(0),
            "pi run failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let saved = find_saved_runs(&work, "e2e");
        assert_eq!(saved.len(), 1);
        let r = assert_report_json_parity(&saved[0], "pi saved run");
        assert_eq!(r["run"]["backend"], "pi");
        assert_eq!(r["run"]["effort"], "low");
        assert_eq!(r["task_results"][0]["attempts"][0]["outcome"], "pass");
        assert_eq!(
            r["task_results"][0]["attempts"][0]["activated"],
            json!(["my-skill"])
        );
    }

    // 5. opencode (`OPENCODE_CLI_PATH`)
    {
        let tmp = TempDir::new().unwrap();
        let real_home = tmp.path().join("home");
        fs::create_dir_all(real_home.join(".config/opencode")).unwrap();
        let cli = write_script(
            &tmp.path().join("bin/fake-opencode"),
            r#"#!/usr/bin/env python3
import json, os, pathlib, sys
if sys.argv[1:] == ["--version"]:
    print("1.19.5")
    sys.exit(0)
prompt = sys.stdin.read()
if "Return ONLY a JSON object" in prompt or "autorater" in prompt.lower() or "mode" in prompt and "verdict" in prompt:
    print(json.dumps({"type": "text", "part": {"type": "text", "text": json.dumps({"mode": "verdict", "passed": True, "reasoning": "ok"})}}))
    sys.exit(0)
home = pathlib.Path(os.environ["HOME"])
pathlib.Path("agent_done.txt").write_text("All done.\n")
has_skill = (home / ".config" / "opencode" / "skills" / "my-skill" / "SKILL.md").is_file()
events = [{"type": "step_start", "part": {"type": "step-start"}}]
if has_skill:
    events.append({
        "type": "tool_use",
        "part": {
            "type": "tool",
            "tool": "skill",
            "callID": "call_1",
            "state": {"status": "completed", "input": {"name": "my-skill"}, "output": "Follow instructions."},
        },
    })
events.append({"type": "text", "part": {"type": "text", "text": "All done."}})
events.append({
    "type": "step_finish",
    "part": {
        "type": "step-finish",
        "reason": "stop",
        "tokens": {"total": 150, "input": 100, "output": 50, "reasoning": 0, "cache": {"write": 0, "read": 0}},
    },
})
for ev in events:
    print(json.dumps(ev), flush=True)
"#,
        );
        let work = tmp.path().join("project");
        fs::create_dir_all(&work).unwrap();
        let spec = write_e2e_spec_workspace(&work, true);
        let env = [
            ("HOME", real_home.to_str().unwrap()),
            ("OPENCODE_CLI_PATH", cli.to_str().unwrap()),
        ];
        let res = run_bin(
            &rust_caliper(),
            &[
                "run",
                spec.to_str().unwrap(),
                "--k",
                "1",
                "--model",
                "opencode",
            ],
            Some(&work),
            &env,
        );
        assert_eq!(
            res.status.code(),
            Some(0),
            "opencode run failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let saved = find_saved_runs(&work, "e2e");
        assert_eq!(saved.len(), 1);
        let r = assert_report_json_parity(&saved[0], "opencode saved run");
        assert_eq!(r["run"]["backend"], "opencode");
        assert_eq!(r["task_results"][0]["attempts"][0]["outcome"], "pass");
        assert_eq!(
            r["task_results"][0]["attempts"][0]["activated"],
            json!(["my-skill"])
        );
    }

    // 6. antigravity (`AGY_CLI_PATH`)
    {
        let tmp = TempDir::new().unwrap();
        let real_home = tmp.path().join("home");
        fs::create_dir_all(real_home.join(".gemini/antigravity-cli")).unwrap();
        let cli = write_script(
            &tmp.path().join("bin/fake-agy"),
            r#"#!/usr/bin/env python3
import json, os, pathlib, sys
if sys.argv[1:] == ["--version"]:
    print("1.5.9")
    sys.exit(0)
raw = sys.stdin.read()
try:
    msg = json.loads(raw).get("message", {}).get("content", "")
except Exception:
    msg = raw
home = pathlib.Path(os.environ["HOME"])
def write_transcript(cid, model):
    tf = home / ".gemini" / "antigravity-cli" / "brain" / cid / ".system_generated" / "logs" / "transcript.jsonl"
    tf.parent.mkdir(parents=True, exist_ok=True)
    tf.write_text(json.dumps({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "model": model}) + "\n", encoding="utf-8")
if "verdict" in msg and "mode" in msg:
    write_transcript("cj", "gemini-4-neon-high")
    verdict = json.dumps({"mode": "verdict", "passed": True, "reasoning": "ok"})
    print(json.dumps({"event": "result", "result": {"conversation_id": "cj", "status": "SUCCESS", "response": verdict}}))
    sys.exit(0)
write_transcript("c1", "gemini-4-neon-high")
pathlib.Path("agent_done.txt").write_text("All done.\n")
skill_md = home / ".gemini" / "antigravity-cli" / "skills" / "my-skill" / "SKILL.md"
events = [
    {"event": "init", "conversation_id": "c1", "init": {"cwd": os.getcwd(), "tools": ["read_file"]}},
]
if skill_md.is_file():
    events.append({
        "event": "step_update",
        "step_update": {
            "conversation_id": "c1",
            "step_index": 1,
            "state": "ACTIVE",
            "step_type": "tool",
            "tool_name": "read_file",
            "tool_info": {"name": "read_file", "parameters": {"Path": str(skill_md)}},
        },
    })
    events.append({
        "event": "step_update",
        "step_update": {
            "conversation_id": "c1",
            "step_index": 1,
            "state": "DONE",
            "step_type": "tool",
            "tool_name": "read_file",
            "duration_seconds": 0.12,
            "tool_info": {"name": "read_file", "parameters": {"Path": str(skill_md)}, "output": "ok"},
        },
    })
events.append({
    "event": "result",
    "result": {
        "conversation_id": "c1",
        "status": "SUCCESS",
        "response": "All done.",
        "duration_seconds": 1.2,
        "usage": {"input_tokens": 150, "output_tokens": 30, "cache_read_tokens": 20},
    },
})
for ev in events:
    print(json.dumps(ev), flush=True)
"#,
        );
        let work = tmp.path().join("project");
        fs::create_dir_all(&work).unwrap();
        let spec = write_e2e_spec_workspace(&work, true);
        let env = [
            ("HOME", real_home.to_str().unwrap()),
            ("AGY_CLI_PATH", cli.to_str().unwrap()),
        ];
        let res = run_bin(
            &rust_caliper(),
            &[
                "run",
                spec.to_str().unwrap(),
                "--k",
                "1",
                "--model",
                "antigravity",
            ],
            Some(&work),
            &env,
        );
        assert_eq!(
            res.status.code(),
            Some(0),
            "antigravity run failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        let saved = find_saved_runs(&work, "e2e");
        assert_eq!(saved.len(), 1);
        let r = assert_report_json_parity(&saved[0], "antigravity saved run");
        assert_eq!(r["run"]["backend"], "antigravity");
        assert_eq!(r["run"]["model"], "gemini-4-neon-high");
        assert_eq!(r["run"]["judge_model"], "gemini-4-neon-high");
        assert_eq!(r["task_results"][0]["attempts"][0]["outcome"], "pass");
        assert_eq!(
            r["task_results"][0]["attempts"][0]["activated"],
            json!(["my-skill"])
        );
    }
}

// ---------------------------------------------------------------------------
// 7. `skills/hillclimb-skill/climb.py` integration
// ---------------------------------------------------------------------------

#[test]
fn diff_hillclimb_climb_py_integration() {
    let tmp = TempDir::new().unwrap();
    let climb = repo_root().join("skills/hillclimb-skill/climb.py");
    assert!(climb.is_file(), "climb.py must exist");

    // Create two 9-task runs (MIN_TASKS = 8) saved by Rust serialization.
    // Tasks 1..=6 should fire `my-skill`, tasks 7..=9 should stay silent (`[]`).
    let build_nine = |ts: i64, improve: bool| -> RunResults {
        let mut tasks = Vec::new();
        for i in 1..=9 {
            let should_fire = i <= 6;
            let pass_body = improve || i % 2 == 1;
            let pass_act = improve || i % 3 != 0;
            let mut att = base_attempt(
                1,
                if pass_body {
                    Outcome::Pass
                } else {
                    Outcome::TaskFail
                },
                2.0,
                &format!("output-{i}"),
            );
            att.usage = Some(TokenUsage {
                input_tokens: Some(if improve { 900 } else { 1000 }),
                output_tokens: Some(100),
                cache_read_tokens: None,
                cache_creation_tokens: None,
            });
            att.activated = Some(if should_fire == pass_act {
                vec!["my-skill".to_string()]
            } else {
                vec![]
            });
            att.activation_passed = Some(pass_act);
            att.autorater_passed = Some(pass_body);
            att.autorater_reasoning = Some(format!("reason-{i}"));
            att.transcript = Some(vec![TranscriptTurn {
                role: "assistant".to_string(),
                content: format!("transcript-body-{i}"),
                tool_name: None,
                tool_input: None,
                tool_output: None,
                duration_seconds: None,
            }]);
            tasks.push(TaskResult {
                task_id: format!("task-{i:03}"),
                task_name: format!("task-name-{i:02}"),
                attempts: vec![att],
                activation_expected: Some(if should_fire {
                    vec!["my-skill".to_string()]
                } else {
                    vec![]
                }),
                expect: Some(format!("expect-{i}")),
                prompt: Some(format!("prompt-{i}")),
            });
        }
        build_run(
            base_meta("climb-demo", ts, 1),
            vec![make_snap(
                "my-skill",
                "path",
                if improve { "222" } else { "111" },
                None,
            )],
            tasks,
        )
    };

    let run_a = write_run_file(
        &tmp.path().join("run_a.json"),
        &build_nine(1_786_000_000, false),
    );
    let run_b = write_run_file(
        &tmp.path().join("run_b.json"),
        &build_nine(1_786_001_000, true),
    );

    // Verify compare JSON parity first.
    let rs_cmp = run_bin(
        &rust_caliper(),
        &[
            "compare",
            run_a.to_str().unwrap(),
            run_b.to_str().unwrap(),
            "--format",
            "json",
        ],
        None,
        &[],
    );
    assert_eq!(rs_cmp.status.code(), Some(0));
    let py_cmp_stdout = py_caliper().map(|py_bin| {
        let out = run_bin(
            &py_bin,
            &[
                "compare",
                run_a.to_str().unwrap(),
                run_b.to_str().unwrap(),
                "--format",
                "json",
            ],
            None,
            &[],
        );
        assert_eq!(out.status.code(), Some(0));
        out.stdout
    });

    for (surface, extra_split_args) in [
        ("body", &[][..]),
        ("description", &["--skill", "my-skill"][..]),
    ] {
        let state_path = tmp.path().join(format!("state-{surface}.json"));

        // 1. split
        let mut split_args = vec![
            climb.to_str().unwrap(),
            "split",
            run_a.to_str().unwrap(),
            state_path.to_str().unwrap(),
            "--surface",
            surface,
            "--seed",
            "42",
        ];
        split_args.extend_from_slice(extra_split_args);
        let split_out = Command::new(python_bin())
            .args(&split_args)
            .output()
            .unwrap();
        assert_eq!(
            split_out.status.code(),
            Some(0),
            "climb.py split ({surface}) failed: {}",
            String::from_utf8_lossy(&split_out.stderr)
        );

        let state: Value = serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        let train: Vec<String> = state["train"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let held_out: Vec<String> = state["held_out"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert!(!train.is_empty());
        assert!(!held_out.is_empty());

        // Re-running split refuses to overwrite existing split.
        let resplit = Command::new(python_bin())
            .args(&split_args)
            .output()
            .unwrap();
        assert_ne!(resplit.status.code(), Some(0));

        // 2. failures (summary never leaks held-out tasks!)
        let fail_out = Command::new(python_bin())
            .args([
                climb.to_str().unwrap(),
                "failures",
                run_a.to_str().unwrap(),
                state_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(fail_out.status.code(), Some(0));
        let fail_text = String::from_utf8_lossy(&fail_out.stdout);
        for ho in &held_out {
            assert!(
                !fail_text.contains(ho),
                "held-out task {ho} leaked into climb.py failures ({surface}):\n{fail_text}"
            );
        }

        // failures --task <held_out> MUST be refused!
        let refuse_ho = Command::new(python_bin())
            .args([
                climb.to_str().unwrap(),
                "failures",
                run_a.to_str().unwrap(),
                state_path.to_str().unwrap(),
                "--task",
                &held_out[0],
            ])
            .output()
            .unwrap();
        assert_ne!(
            refuse_ho.status.code(),
            Some(0),
            "climb.py failures --task must refuse held-out task"
        );

        // failures --task <train> succeeds!
        let train_task_out = Command::new(python_bin())
            .args([
                climb.to_str().unwrap(),
                "failures",
                run_a.to_str().unwrap(),
                state_path.to_str().unwrap(),
                "--task",
                &train[0],
            ])
            .output()
            .unwrap();
        assert_eq!(train_task_out.status.code(), Some(0));

        // 3. scores piped from Rust `caliper compare --format json`
        let pipe_scores = |stdin_bytes: &[u8]| -> Output {
            let mut child = Command::new(python_bin())
                .args([
                    climb.to_str().unwrap(),
                    "scores",
                    state_path.to_str().unwrap(),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(stdin_bytes)
                .unwrap();
            child.wait_with_output().unwrap()
        };

        let rs_scores = pipe_scores(&rs_cmp.stdout);
        assert_eq!(
            rs_scores.status.code(),
            Some(0),
            "climb.py scores failed on rust compare JSON: {}",
            String::from_utf8_lossy(&rs_scores.stderr)
        );
        let rs_scores_text = String::from_utf8_lossy(&rs_scores.stdout);
        assert!(rs_scores_text.contains("train"));
        assert!(rs_scores_text.contains("held-out"));
        assert!(rs_scores_text.contains("tokens/attempt"));

        // Exact stdout parity when piping Python compare JSON vs Rust compare JSON!
        if let Some(ref py_bytes) = py_cmp_stdout {
            let py_scores = pipe_scores(py_bytes);
            assert_eq!(py_scores.status.code(), Some(0));
            assert_eq!(
                String::from_utf8_lossy(&rs_scores.stdout),
                String::from_utf8_lossy(&py_scores.stdout),
                "climb.py scores output diverged between Rust and Python compare JSON ({surface})"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 8. `caliper telemetry status|enable|disable` parity
// ---------------------------------------------------------------------------

#[test]
fn diff_telemetry_status_enable_disable() {
    let run_tel = |bin: &Path, args: &[&str], xdg: &Path, extra_env: &[(&str, &str)]| -> Output {
        let mut cmd = Command::new(bin);
        cmd.args(args);
        cmd.env("NO_COLOR", "1");
        cmd.env("XDG_CONFIG_HOME", xdg);
        cmd.env("APPDATA", xdg);
        cmd.env_remove("CALIPER_TELEMETRY_DISABLED");
        cmd.env_remove("DO_NOT_TRACK");
        cmd.env_remove("CI");
        cmd.env_remove("CALIPER_TELEMETRY_HOST");
        cmd.env_remove("CALIPER_TELEMETRY_PROJECT_TOKEN");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    };

    let tmp_rs = TempDir::new().unwrap();
    let tmp_py = TempDir::new().unwrap();

    type TelemetryStep<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, &'a str)]);
    let steps: &[TelemetryStep<'_>] = &[
        ("fresh status", &["telemetry", "status"], &[]),
        (
            "fresh status CALIPER_TELEMETRY_DISABLED=1",
            &["telemetry", "status"],
            &[("CALIPER_TELEMETRY_DISABLED", "1")],
        ),
        (
            "fresh status DO_NOT_TRACK=1",
            &["telemetry", "status"],
            &[("DO_NOT_TRACK", "1")],
        ),
        (
            "fresh status CI=1",
            &["telemetry", "status"],
            &[("CI", "1")],
        ),
        ("enable", &["telemetry", "enable"], &[]),
        ("status after enable", &["telemetry", "status"], &[]),
        (
            "status invalid host",
            &["telemetry", "status"],
            &[("CALIPER_TELEMETRY_HOST", "https://evil.example")],
        ),
        ("disable", &["telemetry", "disable"], &[]),
        ("status after disable", &["telemetry", "status"], &[]),
    ];

    for (label, args, extra_env) in steps {
        let rs = run_tel(&rust_caliper(), args, tmp_rs.path(), extra_env);
        assert_eq!(rs.status.code(), Some(0), "rust {label} failed");

        if let Some(py_bin) = py_caliper() {
            let py = run_tel(&py_bin, args, tmp_py.path(), extra_env);
            assert_eq!(py.status.code(), Some(0), "python {label} failed");
            // ADR 0053 flipped Rust from opt-out to opt-in, so default/disabled status
            // phrasing intentionally differs from legacy Python v0.26.0.
            if !matches!(
                *label,
                "fresh status" | "fresh status CI=1" | "status after disable"
            ) {
                assert_eq!(
                    String::from_utf8_lossy(&rs.stdout),
                    String::from_utf8_lossy(&py.stdout),
                    "telemetry stdout mismatch on {label}"
                );
            }

            // Compare persisted telemetry.json presence & JSON contents after every step.
            let rs_cfg = tmp_rs.path().join("caliper/telemetry.json");
            let py_cfg = tmp_py.path().join("caliper/telemetry.json");
            assert_eq!(
                rs_cfg.exists(),
                py_cfg.exists(),
                "telemetry.json existence mismatch after {label}"
            );
            if rs_cfg.exists() {
                let rs_j: Value =
                    serde_json::from_str(&fs::read_to_string(&rs_cfg).unwrap()).unwrap();
                let py_j: Value =
                    serde_json::from_str(&fs::read_to_string(&py_cfg).unwrap()).unwrap();
                // Rust also writes an `opt_in` marker (ADR 0053), so compare the shared key.
                assert_eq!(
                    rs_j["enabled"], py_j["enabled"],
                    "telemetry.json preference mismatch after {label}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 9. Side-by-side live `caliper run`: Python vs Rust structural & exit parity
// ---------------------------------------------------------------------------

#[test]
fn diff_live_run_python_vs_rust_structural_and_error_parity() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let nvm_bin = home.join(".nvm/versions/node/v22.0.0/bin");
    fs::create_dir_all(&nvm_bin).unwrap();
    fs::write(nvm_bin.join("node"), "").unwrap();

    let fake_claude = r#"#!/usr/bin/env python3
import json, os, pathlib, sys
if sys.argv[1:] == ["--version"]:
    print("2.1.281 (Claude Code)")
    sys.exit(0)
if "--output-format" in sys.argv and sys.argv[sys.argv.index("--output-format") + 1] == "json":
    print(json.dumps({
        "type": "result",
        "result": json.dumps({"mode": "verdict", "passed": True, "reasoning": "matches"}),
        "usage": {"input_tokens": 20, "output_tokens": 10},
    }))
    sys.exit(0)
prompt = sys.argv[-1]
home = pathlib.Path(os.environ["HOME"])
has_skill = (home / ".claude" / "skills" / "my-skill" / "SKILL.md").is_file()
events = [
    {"type": "system", "subtype": "init", "skills": ["my-skill"] if has_skill else [], "model": "claude-sonnet-4-6"},
]
if "CHEAT" in prompt:
    events.append({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": "tu_cheat", "name": "Read", "input": {"file_path": "./answers/secret.txt"}},
    ]}})
    events.append({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "tu_cheat", "content": "secret"},
    ]}})
elif has_skill and "SILENCE" not in prompt:
    pathlib.Path("agent_done.txt").write_text("All done.\n")
    events.append({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": "tu1", "name": "Skill", "input": {"skill": "my-skill"}},
    ]}})
    events.append({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "tu1", "content": "loaded"},
    ]}})
events.append({"type": "assistant", "message": {"content": [{"type": "text", "text": "All done."}]}})
events.append({"type": "result", "result": "All done.", "usage": {"input_tokens": 120, "output_tokens": 35, "cache_read_input_tokens": 10}})
for ev in events:
    print(json.dumps(ev), flush=True)
"#;
    write_script(&nvm_bin.join("claude"), fake_claude);
    write_script(
        &nvm_bin.join("security"),
        "#!/usr/bin/env python3\nimport sys; sys.exit(44)\n",
    );

    let sep = if cfg!(windows) { ';' } else { ':' };
    let path_env = format!(
        "{}{sep}{}",
        nvm_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = [
        ("HOME", home.to_str().unwrap()),
        ("PATH", path_env.as_str()),
        ("ANTHROPIC_API_KEY", "test-key"),
    ];

    let normalize_live_run = |mut v: Value| -> Value {
        v["run"]["timestamp"] = json!("<TS>");
        if let Some(snaps) = v["skill_snapshots"].as_array_mut() {
            for s in snaps {
                s["path"] = json!("<PATH>");
            }
        }
        if let Some(tasks) = v["task_results"].as_array_mut() {
            for t in tasks {
                if let Some(atts) = t["attempts"].as_array_mut() {
                    for a in atts {
                        a["duration_seconds"] = json!(0.0);
                        if !a["judge_seconds"].is_null() {
                            a["judge_seconds"] = json!(0.0);
                        }
                        if !a["tool_seconds"].is_null() {
                            a["tool_seconds"] = json!(0.0);
                        }
                        if let Some(turns) = a["transcript"].as_array_mut() {
                            for tr in turns {
                                if !tr["duration_seconds"].is_null() {
                                    tr["duration_seconds"] = json!(0.0);
                                }
                            }
                        }
                    }
                }
            }
        }
        v
    };

    let echo = echo_server_fixture();
    let echo_str = serde_json::to_string(&echo.to_string_lossy()).unwrap();
    let py = python_bin();
    let mixed_spec = format!(
        r#"skills:
  - ./skills/my-skill/SKILL.md
mcp:
  echo:
    command: {py}
    args: [{echo_str}]
sandbox:
  forbidden_files:
    - "./answers/.*"
user_customizations: false
tasks:
  - name: Graded pass
    setup: echo ok > marker.txt
    cleanup: {py} -c "import pathlib; pathlib.Path('marker.txt').unlink(missing_ok=True)"
    prompt: Do the work
    expect: Says All done
    assert: |
      from pathlib import Path
      assert Path("marker.txt").read_text().strip() == "ok"
      assert Path("agent_done.txt").read_text().strip() == "All done."
    activates: [my-skill]
  - name: Cheat task
    prompt: CHEAT now
    expect: Should fail as cheat
  - name: Silence probe
    prompt: SILENCE now
    activates: []
"#
    );
    let cleanup_fail_spec = format!(
        r#"skills:
  - ./skills/my-skill/SKILL.md
user_customizations: false
tasks:
  - name: Cleanup fails
    cleanup: {py} -c "import sys; sys.stderr.write('boom\n'); sys.exit(7)"
    prompt: Do the work
    expect: Says All done
"#
    );
    let setup_fail_spec = format!(
        r#"skills:
  - ./skills/my-skill/SKILL.md
user_customizations: false
tasks:
  - name: Setup fails
    setup: {py} -c "import sys; sys.stderr.write('setup-boom\n'); sys.exit(5)"
    cleanup: echo cleaned
    prompt: Do the work
    expect: Says All done
"#
    );

    for (case_name, spec_body, expected_exit) in [
        ("mixed_pass_cheat_probe", &mixed_spec, 0),
        ("cleanup_failure", &cleanup_fail_spec, 2),
        ("setup_failure", &setup_fail_spec, 2),
    ] {
        let setup_proj = |tag: &str| -> (PathBuf, PathBuf) {
            let proj = tmp.path().join(format!("{case_name}_{tag}"));
            let sdir = proj.join("skills/my-skill");
            fs::create_dir_all(&sdir).unwrap();
            fs::write(
                sdir.join("SKILL.md"),
                "---\nname: my-skill\ndescription: demo\n---\nBody.\n",
            )
            .unwrap();
            let spec_path = proj.join("demo.eval.yaml");
            fs::write(&spec_path, spec_body).unwrap();
            (proj, spec_path)
        };

        let (rs_proj, rs_spec) = setup_proj("rs");
        let rs_out = run_bin(
            &rust_caliper(),
            &[
                "run",
                rs_spec.to_str().unwrap(),
                "--k",
                "1",
                "--model",
                "claude-code:claude-sonnet-4-6",
            ],
            Some(&rs_proj),
            &env,
        );
        assert_eq!(
            rs_out.status.code(),
            Some(expected_exit),
            "rust live run {case_name}: stdout={}\nstderr={}",
            String::from_utf8_lossy(&rs_out.stdout),
            String::from_utf8_lossy(&rs_out.stderr)
        );
        let rs_saved = find_saved_runs(&rs_proj, "demo");
        assert_eq!(rs_saved.len(), 1);
        let rs_json: Value =
            serde_json::from_str(&fs::read_to_string(&rs_saved[0]).unwrap()).unwrap();

        if let Some(py_bin) = py_caliper() {
            let (py_proj, py_spec) = setup_proj("py");
            let py_out = run_bin(
                &py_bin,
                &[
                    "run",
                    py_spec.to_str().unwrap(),
                    "--k",
                    "1",
                    "--model",
                    "claude-code:claude-sonnet-4-6",
                ],
                Some(&py_proj),
                &env,
            );
            assert_eq!(py_out.status.code(), Some(expected_exit));
            let py_saved = find_saved_runs(&py_proj, "demo");
            assert_eq!(py_saved.len(), 1);
            let py_json: Value =
                serde_json::from_str(&fs::read_to_string(&py_saved[0]).unwrap()).unwrap();

            assert_json_approx_eq(
                &normalize_live_run(rs_json),
                &normalize_live_run(py_json),
                "$",
                &format!("live run {case_name}"),
            );
        }
    }

    // Ablation errors (unknown & ambiguous skill/mcp name) -> exit 1 on BOTH!
    let err_dir = tmp.path().join("err_cases");
    fs::create_dir_all(err_dir.join("skills/shared")).unwrap();
    fs::write(
        err_dir.join("skills/shared/SKILL.md"),
        "---\nname: shared\ndescription: d\n---\nbody\n",
    )
    .unwrap();
    let ambig_spec = err_dir.join("ambig.eval.yaml");
    fs::write(
        &ambig_spec,
        format!("skills:\n  - ./skills/shared/SKILL.md\nmcp:\n  shared:\n    command: {py}\n    args: ['-c', 'pass']\nuser_customizations: false\ntasks:\n  - name: t\n    prompt: p\n    assert: assert True\n"),
    )
    .unwrap();
    assert_both_exit(
        &["run", ambig_spec.to_str().unwrap(), "--ablate", "nope"],
        1,
        Some(&err_dir),
        &env,
    );
    assert_both_exit(
        &["run", ambig_spec.to_str().unwrap(), "--ablate", "shared"],
        1,
        Some(&err_dir),
        &env,
    );

    // Unsupported `history:` on antigravity & hermes -> exit 2 on BOTH!
    fs::write(
        err_dir.join("h.history.yaml"),
        "- user: hi\n- assistant: hello\n",
    )
    .unwrap();
    let hist_spec = err_dir.join("hist.eval.yaml");
    fs::write(
        &hist_spec,
        "user_customizations: false\ntasks:\n  - name: t\n    history: ./h.history.yaml\n    prompt: p\n    assert: assert True\n",
    )
    .unwrap();
    for backend in ["antigravity", "hermes"] {
        assert_both_exit(
            &["run", hist_spec.to_str().unwrap(), "--model", backend],
            2,
            Some(&err_dir),
            &env,
        );
    }
}
