mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use caliper_core::{
    ConfigSignal, ConversationTurn, EffortSource, ProcessResult, RefusalKind, RunContext,
    AUTH_MARKERS,
};
use caliper_harness::base::{
    execute_subprocess, find_binary, isolated_env, monotonic_seconds, qualified_model,
    rejected_option, stream_events, sum_usage, timed_stream_events, AgentReport, CliHarness,
    CliHarnessHooks, CommandSpec, ProbeOutput, StderrMode,
};
use caliper_harness::{HarnessBackend, HarnessError};
use caliper_runtime::cancel;
use serde_json::{json, Map, Value};
use tempfile::TempDir;

use common::{global_lock, python_bin, run_context, EnvGuard};

#[test]
fn agent_report_helpers_and_sanitization() {
    let mut rep = AgentReport::new();
    rep.say_part("first");
    rep.say_part("second");
    let idx = rep.tool(
        Some("bash".to_string()),
        Some(json!({"cmd": "ls"}).as_object().unwrap().clone()),
        Some(Some("out".to_string())),
        None,
        Some(0.75),
    );
    assert_eq!(idx, 2);
    assert_eq!(rep.transcript[idx].duration_seconds, Some(0.75));
    assert_eq!(rep.transcript[idx + 1].role, "tool_result");
    assert_eq!(rep.transcript[idx + 1].tool_output.as_deref(), Some("out"));
    assert_eq!(rep.answer(), "second");

    // Explicit final_output wins
    rep.say("final answer");
    assert_eq!(rep.answer(), "final answer");

    // Non-finite / negative tool durations sanitize to None
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
        rep.set_tool_seconds(Some(bad));
        assert_eq!(rep.sanitized_tool_seconds(), None);
        let i = rep.tool(Some("t".to_string()), None, None, None, Some(bad));
        assert_eq!(rep.transcript[i].duration_seconds, None);
    }
    rep.set_tool_seconds(Some(-0.0));
    let zero = rep.sanitized_tool_seconds().unwrap();
    assert_eq!(zero, 0.0);
    assert!(zero.is_sign_positive());
}

#[test]
fn stream_events_qualified_model_sum_usage_and_rejected_option() {
    let proc = ProcessResult {
        stdout: "{\"a\": 1}\ntext\n42\n{\"b\": 2}\n".to_string(),
        stderr: String::new(),
        returncode: 0,
        timed_out: false,
        cancelled: false,
        stdout_lines: None,
        end_monotonic: None,
    };
    let evs = stream_events(&proc.stdout);
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0]["a"], 1);
    assert_eq!(evs[1]["b"], 2);

    let timed = timed_stream_events(&ProcessResult {
        stdout: "{\"ignored\": true}".to_string(),
        stderr: String::new(),
        returncode: 0,
        timed_out: false,
        cancelled: false,
        stdout_lines: Some(vec![
            (10.0, "{\"n\": 1}".to_string()),
            (10.2, "bad".to_string()),
            (10.3, "[1,2]".to_string()),
            (10.5, "{\"n\": 2}".to_string()),
        ]),
        end_monotonic: Some(11.0),
    });
    assert_eq!(timed.len(), 2);
    assert_eq!(timed[0].0, Some(10.0));
    assert_eq!(timed[1].0, Some(10.5));

    assert_eq!(
        qualified_model(Some("anthropic"), Some("claude-sonnet")),
        Some("anthropic/claude-sonnet".to_string())
    );
    assert_eq!(
        qualified_model(Some("anthropic"), Some("anthropic/claude-sonnet")),
        Some("anthropic/claude-sonnet".to_string())
    );
    assert_eq!(qualified_model(None, Some("   ")), None);

    // sum_usage: nested cache, subtract_cached, multiple output keys, rejects bools/floats
    let rows: Vec<Map<String, Value>> = vec![
        json!({
            "input": 100,
            "output": 20,
            "reasoning": 5,
            "cache": {"read": 40, "write": 10}
        })
        .as_object()
        .unwrap()
        .clone(),
        json!({
            "input": true,
            "output": 1.5,
            "cache": {"read": 10}
        })
        .as_object()
        .unwrap()
        .clone(),
    ];
    let usage = sum_usage(
        &rows,
        "input",
        &["output", "reasoning"],
        (Some("read"), Some("write")),
        Some("cache"),
        true,
    )
    .unwrap();
    assert_eq!(usage.input_tokens, Some(50)); // 100 - (40 + 10)
    assert_eq!(usage.output_tokens, Some(25)); // 20 + 5
    assert_eq!(usage.cache_read_tokens, Some(50));
    assert_eq!(usage.cache_creation_tokens, Some(10));

    assert!(rejected_option("error: unknown option '--foo'").is_some());
    assert!(rejected_option("flag provided but not defined: -x").is_some());
    assert!(rejected_option("everything went fine").is_none());
}

#[test]
fn find_binary_and_isolated_env_precedence() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();

    let override_bin = tmp.path().join("custom-cli");
    let candidate_bin = tmp.path().join("bundled-cli");
    fs::write(&override_bin, "").unwrap();
    fs::write(&candidate_bin, "").unwrap();

    // Env var override wins
    env.set("CALIPER_TEST_CLI_PATH", &override_bin.to_string_lossy());
    assert_eq!(
        find_binary(
            Some("CALIPER_TEST_CLI_PATH"),
            Some("definitely-nonexistent-caliper-bin-xyz"),
            std::slice::from_ref(&candidate_bin),
        ),
        Some(override_bin.to_string_lossy().into_owned())
    );

    // Stale env var falls through to candidate
    env.set(
        "CALIPER_TEST_CLI_PATH",
        &tmp.path().join("deleted").to_string_lossy(),
    );
    assert_eq!(
        find_binary(
            Some("CALIPER_TEST_CLI_PATH"),
            Some("definitely-nonexistent-caliper-bin-xyz"),
            std::slice::from_ref(&candidate_bin),
        ),
        Some(candidate_bin.to_string_lossy().into_owned())
    );

    // Nothing found -> None
    assert_eq!(
        find_binary(
            Some("CALIPER_TEST_CLI_PATH"),
            Some("definitely-nonexistent-caliper-bin-xyz"),
            &[],
        ),
        None
    );

    // isolated_env prepends extra_path once ahead of PATH and forwards only passthrough vars
    let sep = if cfg!(windows) { ";" } else { ":" };
    env.set("PATH", &format!("/usr/bin{sep}/staged{sep}/bin"));
    env.set("LANG", "en_GB.UTF-8");
    env.set("AWS_SECRET_ACCESS_KEY", "leaked");

    struct EnvHooks;
    impl CliHarnessHooks for EnvHooks {
        fn name(&self) -> &str {
            "env-test"
        }
        fn config_home(&self) -> &str {
            ".env-test"
        }
        fn config_home_env(&self) -> Option<&str> {
            Some("ENV_TEST_HOME")
        }
        fn command(
            &self,
            _ctx: &RunContext,
            _planted: Option<&caliper_harness::history::PlantedSession>,
        ) -> Result<CommandSpec, HarnessError> {
            Ok(CommandSpec::new(vec!["true".to_string()]))
        }
        fn read(&self, _proc: &ProcessResult, _ctx: &RunContext) -> AgentReport {
            AgentReport::new()
        }
    }

    let mut ctx = run_context(
        tmp.path().join("iso").to_string_lossy(),
        tmp.path().join("work").to_string_lossy(),
    );
    ctx.extra_path = vec!["/staged".to_string()];
    let iso = isolated_env(&EnvHooks, &ctx, None);
    assert_eq!(iso["HOME"], ctx.isolated_home);
    assert_eq!(iso["LANG"], "en_GB.UTF-8");
    assert!(!iso.contains_key("AWS_SECRET_ACCESS_KEY"));
    assert_eq!(
        iso["ENV_TEST_HOME"],
        tmp.path().join("iso").join(".env-test").to_string_lossy()
    );
    let parts: Vec<&str> = iso["PATH"].split(sep).collect();
    assert_eq!(parts[0], "/staged");
    assert_eq!(parts.iter().filter(|&&p| p == "/staged").count(), 1);
}

#[test]
fn execute_subprocess_live_timing_crlf_utf8_timeout_post_pipe_close_and_cancel() {
    let _lock = global_lock();
    cancel::reset();
    let tmp = TempDir::new().unwrap();
    let env: BTreeMap<String, String> = std::env::vars().collect();

    // 1. Live timing + CRLF + partial trailing line
    let script = concat!(
        "import sys, time; o, e = sys.stdout.buffer, sys.stderr.buffer\n",
        "o.write(b'{\"n\":1}\\r\\n'); o.flush(); e.write(b'e1\\r\\n'); e.flush(); time.sleep(0.15)\n",
        "o.write(b'{\"n\":2}\\n{\"n\":3}'); o.flush(); e.write(b'e2'); e.flush()\n",
    );
    let before = monotonic_seconds();
    let proc = execute_subprocess(
        "dummy",
        &[
            python_bin().to_string(),
            "-u".to_string(),
            "-c".to_string(),
            script.to_string(),
        ],
        &env,
        tmp.path(),
        10,
        None,
    );
    let after = monotonic_seconds();
    assert_eq!(
        (proc.returncode, proc.timed_out, proc.cancelled),
        (0, false, false)
    );
    assert_eq!(proc.stdout, "{\"n\":1}\n{\"n\":2}\n{\"n\":3}");
    assert_eq!(proc.stderr, "e1\ne2");
    let end = proc.end_monotonic.unwrap();
    assert!(before <= end && end <= after);
    let evs = timed_stream_events(&proc);
    assert_eq!(evs.len(), 3);
    let (ts1, ts2, ts3) = (evs[0].0.unwrap(), evs[1].0.unwrap(), evs[2].0.unwrap());
    assert!(before <= ts1 && ts1 <= ts2 && ts2 <= ts3 && ts3 <= end);
    assert!(ts2 - ts1 >= 0.1);

    // 2. Large multibyte UTF-8
    let utf8_script = "import json, sys; b = json.dumps({'t': '\\u20ac' * 40_000}, ensure_ascii=False).encode(); sys.stdout.buffer.write(b + b'\\n'); sys.stdout.buffer.flush()";
    let p_utf8 = execute_subprocess(
        "dummy",
        &[
            python_bin().to_string(),
            "-u".to_string(),
            "-c".to_string(),
            utf8_script.to_string(),
        ],
        &env,
        tmp.path(),
        10,
        None,
    );
    let ev_utf8 = timed_stream_events(&p_utf8);
    assert_eq!(p_utf8.returncode, 0);
    assert_eq!(ev_utf8.len(), 1);
    assert_eq!(ev_utf8[0].1["t"], "€".repeat(40_000));

    // 3. Stdin delivery via anonymous temp file
    let stdin_script = "import sys; print(sys.stdin.read().upper())";
    let p_stdin = execute_subprocess(
        "dummy",
        &[
            python_bin().to_string(),
            "-u".to_string(),
            "-c".to_string(),
            stdin_script.to_string(),
        ],
        &env,
        tmp.path(),
        10,
        Some("hello stdin"),
    );
    assert_eq!(p_stdin.returncode, 0);
    assert_eq!(p_stdin.stdout, "HELLO STDIN");

    // 4. Timeout preserves partial output and partial lines
    let timeout_script =
        "import sys, time; sys.stdout.write('{\"t\":1}\\npartial'); sys.stdout.flush(); time.sleep(10)";
    let before_t = monotonic_seconds();
    let p_to = execute_subprocess(
        "dummy",
        &[
            python_bin().to_string(),
            "-u".to_string(),
            "-c".to_string(),
            timeout_script.to_string(),
        ],
        &env,
        tmp.path(),
        1,
        None,
    );
    assert_eq!(
        (p_to.timed_out, p_to.cancelled, p_to.returncode),
        (true, false, 124)
    );
    assert_eq!(p_to.stdout, "{\"t\":1}\npartial");
    let lines = p_to.stdout_lines.as_ref().unwrap();
    let texts: Vec<&str> = lines.iter().map(|(_, s)| s.as_str()).collect();
    assert_eq!(texts, vec!["{\"t\":1}", "partial"]);
    assert!(before_t <= lines[0].0 && lines[0].0 <= p_to.end_monotonic.unwrap());

    // 5. Post-pipe-close clean exit keeps exit code 7 and measures end_monotonic after exit
    let close_exit =
        "import os, time, sys; print('{\"d\":1}', flush=True); os.close(1); os.close(2); time.sleep(0.2); sys.exit(7)";
    let p_ce = execute_subprocess(
        "dummy",
        &[
            python_bin().to_string(),
            "-u".to_string(),
            "-c".to_string(),
            close_exit.to_string(),
        ],
        &env,
        tmp.path(),
        5,
        None,
    );
    assert_eq!((p_ce.returncode, p_ce.timed_out), (7, false));
    assert_eq!(p_ce.stdout, "{\"d\":1}");
    assert!(p_ce.end_monotonic.unwrap() - p_ce.stdout_lines.as_ref().unwrap()[0].0 >= 0.1);

    // 6. Cooperative cancellation kills subprocess cleanly
    cancel::reset();
    let ready = tmp.path().join("ready");
    let cancel_script = format!(
        "import pathlib, time; pathlib.Path({:?}).write_text('up'); time.sleep(30)",
        ready.to_string_lossy()
    );
    let env_clone = env.clone();
    let cwd_clone = tmp.path().to_path_buf();
    let handle = thread::spawn(move || {
        execute_subprocess(
            "dummy",
            &[
                python_bin().to_string(),
                "-u".to_string(),
                "-c".to_string(),
                cancel_script,
            ],
            &env_clone,
            &cwd_clone,
            15,
            None,
        )
    });
    while !ready.exists() {
        thread::sleep(Duration::from_millis(10));
    }
    cancel::request();
    let p_cancel = handle.join().unwrap();
    cancel::reset();
    assert!(p_cancel.cancelled);
    assert!(!p_cancel.timed_out);
}

#[test]
fn cli_harness_template_handles_effort_readiness_version_cache_and_refusals() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();

    // Fake CLI binary on disk so cli_path succeeds
    let fake_cli = tmp.path().join("stub-cli");
    fs::write(&fake_cli, "").unwrap();
    env.set("STUB_CLI_PATH", &fake_cli.to_string_lossy());

    // User settings.json with effortLevel for config-source test
    let user_cfg_dir = tmp.path().join("real-stub");
    fs::create_dir_all(&user_cfg_dir).unwrap();
    fs::write(
        user_cfg_dir.join("settings.json"),
        r#"{"effortLevel": "xhigh"}"#,
    )
    .unwrap();
    env.set("STUB_CONFIG_DIR", &user_cfg_dir.to_string_lossy());

    struct TemplateHooks {
        model: Option<String>,
        effort: Option<String>,
        reported_effort: Option<String>,
        proc_result: ProcessResult,
        probe_count: Arc<AtomicUsize>,
        probe_rc: i32,
        unavailable_msg: Option<String>,
        stderr_mode: StderrMode,
    }

    impl CliHarnessHooks for TemplateHooks {
        fn name(&self) -> &str {
            "stub"
        }
        fn config_home(&self) -> &str {
            ".stub"
        }
        fn model(&self) -> Option<&str> {
            self.model.as_deref()
        }
        fn effort(&self) -> Option<&str> {
            self.effort.as_deref()
        }
        fn supports_mcp(&self) -> bool {
            true
        }
        fn cli_name(&self) -> Option<&str> {
            Some("stub-cli")
        }
        fn cli_path_env_var(&self) -> Option<&str> {
            Some("STUB_CLI_PATH")
        }
        fn cli_unavailable_message(&self) -> Option<&str> {
            self.unavailable_msg.as_deref()
        }
        fn config_home_env(&self) -> Option<&str> {
            Some("STUB_CONFIG_DIR")
        }
        fn seed_names(&self) -> &[&str] {
            &["settings.json"]
        }
        fn effort_setting(&self) -> Option<(&str, &str)> {
            Some(("settings.json", "effortLevel"))
        }
        fn stderr_mode(&self) -> StderrMode {
            self.stderr_mode
        }
        fn login_args(&self) -> &[&str] {
            &["login"]
        }
        fn config_signals(&self) -> Vec<ConfigSignal> {
            vec![ConfigSignal::regex(
                AUTH_MARKERS,
                "stub auth failed ({cli}): {text}\nRun `{login}`.",
                true,
            )]
        }
        fn command(
            &self,
            _ctx: &RunContext,
            _planted: Option<&caliper_harness::history::PlantedSession>,
        ) -> Result<CommandSpec, HarnessError> {
            Ok(CommandSpec::new(vec!["stub-cli".to_string()]))
        }
        fn read(&self, proc: &ProcessResult, _ctx: &RunContext) -> AgentReport {
            let mut rep = AgentReport::new();
            if !proc.stdout.is_empty() {
                rep.say(proc.stdout.clone());
            }
            rep.resolved_effort = self.reported_effort.clone();
            rep.mcp_servers = Some(Vec::new());
            rep
        }
        fn execute(
            &self,
            _cmd: &[String],
            _env: &BTreeMap<String, String>,
            _cwd: &Path,
            _timeout: u64,
            _stdin: Option<&str>,
        ) -> ProcessResult {
            self.proc_result.clone()
        }
        fn probe_command(
            &self,
            _cmd: &[String],
            _timeout: u64,
            _env: Option<&BTreeMap<String, String>>,
        ) -> Option<ProbeOutput> {
            self.probe_count.fetch_add(1, Ordering::SeqCst);
            Some(ProbeOutput {
                stdout: "stub-cli 1.2.3\nbuilt today\n".to_string(),
                stderr: String::new(),
                returncode: self.probe_rc,
            })
        }
    }

    // 1. Cached cli_version per prompt mode
    let probes = Arc::new(AtomicUsize::new(0));
    let h = CliHarness::new(TemplateHooks {
        model: Some("default-m".to_string()),
        effort: None,
        reported_effort: None,
        proc_result: ProcessResult {
            stdout: "ok".to_string(),
            stderr: "warn".to_string(),
            returncode: 0,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        },
        probe_count: Arc::clone(&probes),
        probe_rc: 0,
        unavailable_msg: Some("stub missing".to_string()),
        stderr_mode: StderrMode::NonZero,
    });
    assert_eq!(h.cli_version(false), Some("stub-cli 1.2.3".to_string()));
    assert_eq!(h.cli_version(false), Some("stub-cli 1.2.3".to_string()));
    assert_eq!(h.cli_version(true), Some("stub-cli 1.2.3".to_string()));
    assert_eq!(probes.load(Ordering::SeqCst), 2);

    // 2. Empty ctx.model falls back to harness model; config effort used only with user_customizations
    let mut ctx = run_context(
        tmp.path().join("iso1").to_string_lossy(),
        tmp.path().join("work1").to_string_lossy(),
    );
    fs::create_dir_all(&ctx.workdir).unwrap();
    ctx.model = Some(String::new());
    ctx.user_customizations = true;
    let res = h.run(&ctx).unwrap();
    assert_eq!(res.resolved_model.as_deref(), Some("default-m"));
    assert_eq!(res.effort.as_deref(), Some("xhigh"));
    assert_eq!(res.effort_source, Some(EffortSource::Config));
    assert_eq!(res.error, None); // NonZero suppresses stderr on exit 0

    // Isolated does not read user effort setting
    let mut iso_ctx = run_context(
        tmp.path().join("iso2").to_string_lossy(),
        tmp.path().join("work2").to_string_lossy(),
    );
    fs::create_dir_all(&iso_ctx.workdir).unwrap();
    iso_ctx.user_customizations = false;
    let res_iso = h.run(&iso_ctx).unwrap();
    assert_eq!(res_iso.effort, None);
    assert_eq!(res_iso.effort_source, None);

    // 3. Reported effort beats named effort
    let h_rep = CliHarness::new(TemplateHooks {
        model: None,
        effort: Some("low".to_string()),
        reported_effort: Some("max".to_string()),
        proc_result: ProcessResult {
            stdout: "done".to_string(),
            stderr: String::new(),
            returncode: 0,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        },
        probe_count: Arc::new(AtomicUsize::new(0)),
        probe_rc: 0,
        unavailable_msg: None,
        stderr_mode: StderrMode::Always,
    });
    let res_rep = h_rep.run(&iso_ctx).unwrap();
    assert_eq!(res_rep.effort.as_deref(), Some("max"));
    assert_eq!(res_rep.effort_source, Some(EffortSource::Reported));

    // 4. Failing probe stops readiness with binary path
    let h_bad_probe = CliHarness::new(TemplateHooks {
        model: None,
        effort: None,
        reported_effort: None,
        proc_result: ProcessResult {
            stdout: String::new(),
            stderr: String::new(),
            returncode: 0,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        },
        probe_count: Arc::new(AtomicUsize::new(0)),
        probe_rc: 1,
        unavailable_msg: Some("stub missing".to_string()),
        stderr_mode: StderrMode::Always,
    });
    let err_probe = h_bad_probe.run(&iso_ctx).unwrap_err();
    assert!(err_probe.to_string().contains("stub missing"));
    assert!(err_probe
        .to_string()
        .contains(&format!("Caliper ran {}.", fake_cli.display())));

    // 5. Auth refusal -> LoginRequired with {cli} and {login} expanded
    let h_auth = CliHarness::new(TemplateHooks {
        model: None,
        effort: None,
        reported_effort: None,
        proc_result: ProcessResult {
            stdout: String::new(),
            stderr: "Error: not logged in".to_string(),
            returncode: 1,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        },
        probe_count: Arc::new(AtomicUsize::new(0)),
        probe_rc: 0,
        unavailable_msg: None,
        stderr_mode: StderrMode::Always,
    });
    let err_auth = h_auth.run(&iso_ctx).unwrap_err();
    match err_auth {
        HarnessError::LoginRequired {
            message,
            backend,
            command,
        } => {
            assert_eq!(backend, "stub");
            assert!(message.contains("stub-cli 1.2.3"));
            assert!(message.contains("login"));
            assert_eq!(
                command,
                Some(vec![
                    fake_cli.to_string_lossy().into_owned(),
                    "login".to_string()
                ])
            );
        }
        other => panic!("expected LoginRequired, got {other:?}"),
    }

    // 6. Spending cap stays on AttemptResult.refusal (not raised as HarnessError)
    let h_cap = CliHarness::new(TemplateHooks {
        model: None,
        effort: None,
        reported_effort: None,
        proc_result: ProcessResult {
            stdout: String::new(),
            stderr: "Error: quota exceeded for this key".to_string(),
            returncode: 1,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        },
        probe_count: Arc::new(AtomicUsize::new(0)),
        probe_rc: 0,
        unavailable_msg: None,
        stderr_mode: StderrMode::Always,
    });
    let res_cap = h_cap.run(&iso_ctx).unwrap();
    assert_eq!(
        res_cap.refusal.as_ref().map(|r| r.kind),
        Some(RefusalKind::SpendingCap)
    );

    // 7. Answer mentioning auth/limit words is NOT classified as a refusal
    let h_ans = CliHarness::new(TemplateHooks {
        model: None,
        effort: None,
        reported_effort: None,
        proc_result: ProcessResult {
            stdout: "When not logged in, return 401 Unauthorized and back off on 429 rate limit or quota exceeded.".to_string(),
            stderr: String::new(),
            returncode: 0,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        },
        probe_count: Arc::new(AtomicUsize::new(0)),
        probe_rc: 0,
        unavailable_msg: None,
        stderr_mode: StderrMode::Always,
    });
    let res_ans = h_ans.run(&iso_ctx).unwrap();
    assert!(res_ans.refusal.is_none());
    assert!(res_ans.final_output.contains("401 Unauthorized"));

    let _ = PathBuf::new();
    let _ = ConversationTurn::new("user", "hi");
}
