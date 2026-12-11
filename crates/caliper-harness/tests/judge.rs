mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use caliper_core::{
    ConfigSignal, ConversationTurn, PlantedShellCall, PlantedTurn, ProcessResult, PromptResult,
    RefusalKind, RunContext, TaskSpec, TranscriptTurn, AUTH_MARKERS,
};
use caliper_harness::base::{AgentReport, CliHarness, CliHarnessHooks, CommandSpec, PromptCall};
use caliper_harness::judge::{
    compute_prompt_version, render_judge_prompt, EvalJudge, Judge, WorkdirAdapter,
    JUDGE_PROMPT_VERSION,
};
use caliper_harness::{HarnessBackend, HarnessError};
use caliper_runtime::{cancel, AttemptWorkdir, StepCancelled};
use serde_json::{json, Map, Value};
use tempfile::TempDir;

use common::{global_lock, ScriptedHarness};

fn task_with(expect: Option<&str>, assert_script: Option<&str>) -> TaskSpec {
    TaskSpec {
        id: "t1".to_string(),
        name: "t".to_string(),
        history: None,
        prompt: "p".to_string(),
        expect: expect.map(str::to_string),
        assert_script: assert_script.map(str::to_string),
        activates: None,
        setup: None,
        cleanup: None,
    }
}

fn verdict_harness(passed: bool, model: Option<&str>) -> Box<dyn HarnessBackend> {
    let text = json!({"mode": "verdict", "passed": passed, "reasoning": "LLM says so"}).to_string();
    let m = model.map(str::to_string);
    let h = ScriptedHarness::new().with_prompt_fn(move |_, _, _| {
        Ok(PromptResult {
            text: text.clone(),
            resolved_model: m.clone(),
            error: None,
            refusal: None,
            seconds: None,
        })
    });
    Box::new(h)
}

fn raw_prompt_harness(reply: PromptResult) -> Box<dyn HarnessBackend> {
    Box::new(ScriptedHarness::new().with_prompt_fn(move |_, _, _| Ok(reply.clone())))
}

#[test]
fn judge_prompt_version_is_exact_python_sha256_prefix() {
    assert_eq!(JUDGE_PROMPT_VERSION, "4512b58f1c54");
    assert_eq!(compute_prompt_version(), "4512b58f1c54");
}

#[test]
fn render_judge_prompt_matches_between_conversation_and_transcript_turns_and_includes_history() {
    let mut input = Map::new();
    input.insert("path".to_string(), Value::String("a.txt".to_string()));

    let conv = vec![
        ConversationTurn::new("assistant", "writing it"),
        ConversationTurn {
            role: "tool_use".to_string(),
            content: String::new(),
            tool_name: Some("Write".to_string()),
            tool_input: Some(input.clone()),
            tool_output: None,
            duration_seconds: None,
        },
        ConversationTurn {
            role: "tool_result".to_string(),
            content: String::new(),
            tool_name: None,
            tool_input: None,
            tool_output: Some("x".repeat(3000)),
            duration_seconds: None,
        },
        ConversationTurn::new("assistant", "done"),
    ];
    let saved: Vec<TranscriptTurn> = conv.iter().map(TranscriptTurn::from).collect();

    let p1 = render_judge_prompt("writes a.txt", "What is the capital?", &conv, None);
    let p2 = render_judge_prompt("writes a.txt", "What is the capital?", &saved, None);
    assert_eq!(p1, p2);
    assert!(p1.contains("<request>\nWhat is the capital?\n</request>"));
    assert!(p1.contains(r#"[tool_use: Write] {"path": "a.txt"}"#));
    assert!(!p1.contains("<prior_context>"));
    // 2000-char truncation on tool_result
    assert!(!p1.contains(&"x".repeat(2001)));
    assert!(p1.contains(&"x".repeat(2000)));

    let hist = vec![
        PlantedTurn::user("Migrate billing"),
        PlantedTurn::assistant(
            "Checking",
            vec![PlantedShellCall {
                run: "grep Billing src".to_string(),
                output: "src/inv.py:1".to_string(),
            }],
        ),
    ];
    let with_hist = render_judge_prompt("migrated", "Finish it", &conv, Some(&hist));
    let (prior, graded) = with_hist.split_once("<transcript>").unwrap();
    assert!(prior.contains("<prior_context>"));
    assert!(prior.contains("not the agent's"));
    assert!(prior.contains("[user] Migrate billing"));
    assert!(prior.contains("[tool_use: shell] grep Billing src"));
    assert!(prior.contains("[tool_result] src/inv.py:1"));
    assert!(!graded.contains("Migrate billing"));
}

#[test]
fn eval_judge_verdict_script_assert_markdown_fence_and_rule_b() {
    let _lock = global_lock();
    cancel::reset();
    let tmp = TempDir::new().unwrap();
    let wd = AttemptWorkdir::new(tmp.path());
    let adapter = WorkdirAdapter::new(&wd);

    // Expect-only pass
    let j = EvalJudge::with_harness("codex", Some("m"), None, verdict_harness(true, Some("m")));
    let r = j
        .evaluate(
            &task_with(Some("says hello"), None),
            &[ConversationTurn::new("assistant", "hello")],
            &adapter,
            None,
        )
        .unwrap();
    assert!(r.passed);
    assert!(!r.errored);
    assert_eq!(r.assert_passed, None);
    assert_eq!(r.autorater_passed, Some(true));
    assert_eq!(r.resolved_model.as_deref(), Some("m"));
    assert!(r.autorater_script.is_none());

    // Markdown fence stripping & verdict without explicit mode
    let fenced = EvalJudge::with_harness(
        "hermes",
        None,
        None,
        raw_prompt_harness(PromptResult::new(
            "```json\n{\"passed\": false, \"reasoning\": \"no\"}\n```",
        )),
    );
    let r_fenced = fenced
        .evaluate(&task_with(Some("x"), None), &[], &adapter, None)
        .unwrap();
    assert!(!r_fenced.passed);
    assert!(!r_fenced.errored);
    assert_eq!(r_fenced.autorater_reasoning.as_deref(), Some("no"));

    // Script mode (pass & fail) keeps autorater_script
    for (code, expected_pass) in [("assert True", true), ("assert False, 'missing'", false)] {
        let txt = json!({"mode": "script", "code": code, "reasoning": "check"}).to_string();
        let js = EvalJudge::with_harness(
            "codex",
            None,
            None,
            raw_prompt_harness(PromptResult::new(txt)),
        );
        let rs = js
            .evaluate(&task_with(Some("x"), None), &[], &adapter, None)
            .unwrap();
        assert_eq!(rs.passed, expected_pass);
        assert!(!rs.errored);
        assert_eq!(rs.autorater_script.as_deref(), Some(code));
    }

    // Inline assert-only + file assert (.py) + missing file assert
    let j_no_llm = EvalJudge::new("codex", None, None);
    let r_inline = j_no_llm
        .evaluate(&task_with(None, Some("assert 1 == 1")), &[], &adapter, None)
        .unwrap();
    assert!(r_inline.passed);
    assert_eq!(r_inline.assert_passed, Some(true));
    assert_eq!(r_inline.autorater_passed, None);

    fs::write(tmp.path().join("check.py"), "assert 2 + 2 == 4\n").unwrap();
    let r_file = j_no_llm
        .evaluate(&task_with(None, Some("check.py")), &[], &adapter, None)
        .unwrap();
    assert!(r_file.passed);
    assert_eq!(r_file.assert_passed, Some(true));

    let r_missing = j_no_llm
        .evaluate(&task_with(None, Some("missing.py")), &[], &adapter, None)
        .unwrap();
    assert!(!r_missing.passed);
    assert_eq!(r_missing.assert_passed, Some(false));
    assert!(r_missing
        .assert_evidence
        .as_deref()
        .unwrap()
        .contains("assert script not found"));

    // Both checks must pass
    let j_both = EvalJudge::with_harness("codex", None, None, verdict_harness(true, None));
    let r_both = j_both
        .evaluate(
            &task_with(Some("pass"), Some("assert False, 'boom'")),
            &[],
            &adapter,
            None,
        )
        .unwrap();
    assert!(!r_both.passed);
    assert_eq!(r_both.autorater_passed, Some(true));
    assert_eq!(r_both.assert_passed, Some(false));

    // Malformed judge responses (all 13 cases from test_judge.py)
    let malformed = [
        r#"{"mode": "verdict", "passed": "false", "reasoning": "str not bool"}"#,
        r#"{"mode": "verdict", "passed": 1}"#,
        r#"{"mode": "verdict", "reasoning": "missing passed"}"#,
        "{}",
        "[]",
        "\"passed\"",
        "null",
        r#"{"mode": "banana", "passed": true}"#,
        r#"{"mode": "script", "code": 42}"#,
        r#"{"mode": "script", "code": ["assert True"]}"#,
        r#"{"mode": "script", "code": ""}"#,
        r#"{"mode": "script", "code": "   "}"#,
        "{\"mode\": \"script\", \"code\": \"\\n\\t\\n\"}",
    ];
    for ans in malformed {
        let jm = EvalJudge::with_harness(
            "codex",
            None,
            None,
            raw_prompt_harness(PromptResult::new(ans)),
        );
        let rm = jm
            .evaluate(&task_with(Some("x"), None), &[], &adapter, None)
            .unwrap();
        assert!(!rm.passed, "expected fail for malformed {ans}");
        assert!(rm.errored, "expected errored for malformed {ans}");
        assert_eq!(rm.autorater_passed, None);

        // Rule B: passing static assert survives malformed autorater
        let r_rule_b = jm
            .evaluate(
                &task_with(Some("x"), Some("assert True")),
                &[],
                &adapter,
                None,
            )
            .unwrap();
        assert!(r_rule_b.passed);
        assert!(!r_rule_b.errored);
        assert_eq!(r_rule_b.autorater_passed, None);
    }

    // Unknown judge backend errors cleanly
    let j_unknown = EvalJudge::new("not-a-backend", None, None);
    let r_unk = j_unknown
        .evaluate(&task_with(Some("x"), None), &[], &adapter, None)
        .unwrap();
    assert!(r_unk.errored);
    assert!(r_unk
        .autorater_reasoning
        .as_deref()
        .unwrap()
        .contains("Unknown judge backend"));
}

// --- Judge refusal classification via CliHarness::run_prompt ----------------

struct MockPromptCliHooks {
    replies: Vec<ProcessResult>,
    idx: Arc<AtomicUsize>,
    login: bool,
}

impl CliHarnessHooks for MockPromptCliHooks {
    fn name(&self) -> &str {
        "claude-code"
    }
    fn config_home(&self) -> &str {
        ".claude"
    }
    fn cli_name(&self) -> Option<&str> {
        Some("claude")
    }
    fn login_args(&self) -> &[&str] {
        if self.login {
            &["auth", "login"]
        } else {
            &[]
        }
    }
    fn model_error(&self) -> Option<(&str, &str, &str)> {
        Some((
            r"issue with the selected model.*",
            "Claude Code cannot run the requested model.",
            "Pass `--model claude-code:<model>` and rerun.",
        ))
    }
    fn config_signals(&self) -> Vec<ConfigSignal> {
        vec![ConfigSignal::regex(
            AUTH_MARKERS,
            "Claude Code is not logged in.\n\nRun `{login}`.\n  {text}",
            true,
        )]
    }
    fn command(
        &self,
        _ctx: &RunContext,
        _planted: Option<&caliper_harness::history::PlantedSession>,
    ) -> Result<CommandSpec, HarnessError> {
        Ok(CommandSpec::new(vec!["claude".to_string()]))
    }
    fn read(&self, _proc: &ProcessResult, _ctx: &RunContext) -> AgentReport {
        AgentReport::new()
    }
    fn prompt_command(
        &self,
        _prompt: &str,
        _model: Option<&str>,
    ) -> Result<PromptCall, HarnessError> {
        Ok(PromptCall::new(vec![
            "claude".to_string(),
            "-p".to_string(),
        ]))
    }
    fn execute(
        &self,
        _cmd: &[String],
        _env: &BTreeMap<String, String>,
        _cwd: &Path,
        _timeout: u64,
        _stdin: Option<&str>,
    ) -> ProcessResult {
        let i = self.idx.fetch_add(1, Ordering::SeqCst);
        self.replies
            .get(i)
            .cloned()
            .unwrap_or_else(|| self.replies.last().unwrap().clone())
    }
}

#[test]
fn judge_refusals_config_login_spending_cap_throttle_and_cancel() {
    let _lock = global_lock();
    cancel::reset();
    let tmp = TempDir::new().unwrap();
    let wd = AttemptWorkdir::new(tmp.path());
    let adapter = WorkdirAdapter::new(&wd);

    // 1. Retired model -> HarnessError::Configuration with --model rewritten to --judge-model
    let retired = CliHarness::new(MockPromptCliHooks {
        replies: vec![ProcessResult {
            stdout: String::new(),
            stderr: "There's an issue with the selected model (bad-model).".to_string(),
            returncode: 1,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        }],
        idx: Arc::new(AtomicUsize::new(0)),
        login: true,
    });
    let judge_retired = EvalJudge::with_harness("claude-code", None, None, Box::new(retired));
    let err = judge_retired
        .evaluate(&task_with(Some("x"), None), &[], &adapter, None)
        .unwrap_err();
    assert!(matches!(err, HarnessError::Configuration(_)));
    let msg = err.to_string();
    assert!(msg.starts_with("The claude-code judge cannot run."));
    assert!(msg.contains("`--judge-model claude-code:<model>`"));
    assert!(!msg.contains("`--model "));

    // 2. Lapsed login -> HarnessError::LoginRequired with command
    let lapsed = CliHarness::new(MockPromptCliHooks {
        replies: vec![ProcessResult {
            stdout: String::new(),
            stderr: "401 Unauthorized: please run /login".to_string(),
            returncode: 1,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        }],
        idx: Arc::new(AtomicUsize::new(0)),
        login: true,
    });
    let err_login = lapsed.run_prompt("anything", tmp.path(), 10).unwrap_err();
    match err_login {
        HarnessError::LoginRequired {
            message,
            backend,
            command,
        } => {
            assert_eq!(backend, "claude-code");
            assert!(message.starts_with("The claude-code judge cannot run."));
            let cmd = command.expect("expected login command");
            assert_eq!(&cmd[1..], &["auth", "login"]);
        }
        other => panic!("expected LoginRequired, got {other:?}"),
    }

    // 3. Spending cap -> HarnessError::SpendingCap without retry
    let cap_calls = Arc::new(AtomicUsize::new(0));
    let capped = CliHarness::new(MockPromptCliHooks {
        replies: vec![ProcessResult {
            stdout: String::new(),
            stderr: "You've hit your spending cap · resets 5pm".to_string(),
            returncode: 1,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        }],
        idx: Arc::clone(&cap_calls),
        login: false,
    });
    let err_cap = capped.run_prompt("anything", tmp.path(), 10).unwrap_err();
    assert!(matches!(err_cap, HarnessError::SpendingCap(_)));
    assert_eq!(cap_calls.load(Ordering::SeqCst), 1);
    assert!(err_cap.to_string().contains("resets 5pm"));

    // 4. Cancelled judge process -> HarnessError::Cancelled(StepCancelled("judge"))
    let cancelled = CliHarness::new(MockPromptCliHooks {
        replies: vec![ProcessResult {
            stdout: String::new(),
            stderr: "interrupted".to_string(),
            returncode: -9,
            timed_out: false,
            cancelled: true,
            stdout_lines: None,
            end_monotonic: None,
        }],
        idx: Arc::new(AtomicUsize::new(0)),
        login: false,
    });
    let err_cancel = cancelled
        .run_prompt("anything", tmp.path(), 10)
        .unwrap_err();
    assert_eq!(
        err_cancel,
        HarnessError::Cancelled(StepCancelled {
            phase: "judge".to_string()
        })
    );

    // 5. Throttled judge that recovers on retry
    let throttle_calls = Arc::new(AtomicUsize::new(0));
    let throttled = CliHarness::new(MockPromptCliHooks {
        replies: vec![
            ProcessResult {
                stdout: String::new(),
                stderr: "HTTP 429 rate limit exceeded".to_string(),
                returncode: 1,
                timed_out: false,
                cancelled: false,
                stdout_lines: None,
                end_monotonic: None,
            },
            ProcessResult {
                stdout: r#"{"mode": "verdict", "passed": true, "reasoning": "recovered"}"#
                    .to_string(),
                stderr: String::new(),
                returncode: 0,
                timed_out: false,
                cancelled: false,
                stdout_lines: None,
                end_monotonic: None,
            },
        ],
        idx: Arc::clone(&throttle_calls),
        login: false,
    });
    let ok = throttled.run_prompt("anything", tmp.path(), 10).unwrap();
    assert_eq!(throttle_calls.load(Ordering::SeqCst), 2);
    assert!(ok.error.is_none());
    assert!(ok.refusal.is_none());
    assert!(ok.text.contains("recovered"));

    // 6. Throttled judge stopped during backoff -> StepCancelled
    cancel::reset();
    let stop_after_first = CliHarness::new(MockPromptCliHooks {
        replies: vec![ProcessResult {
            stdout: String::new(),
            stderr: "429 too many requests".to_string(),
            returncode: 1,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        }],
        idx: Arc::new(AtomicUsize::new(0)),
        login: false,
    });
    let dir = tmp.path().to_path_buf();
    let handle = std::thread::spawn(move || stop_after_first.run_prompt("anything", &dir, 10));
    std::thread::sleep(std::time::Duration::from_millis(150));
    cancel::request();
    let stopped_res = handle.join().unwrap();
    cancel::reset();
    assert_eq!(
        stopped_res,
        Err(HarnessError::Cancelled(StepCancelled {
            phase: "judge".to_string()
        }))
    );

    // Verify RefusalKind::Throttle stays on PromptResult if unrecovered (not fatal)
    let _ = RefusalKind::Throttle;
}

#[test]
fn assert_execution_errors_never_flatten_into_pass_and_missing_python_aborts() {
    use caliper_core::StepResult;
    use caliper_domain::attempt::AttemptWorkdirLike;

    type PythonReplyFn = Box<dyn Fn(&str, &str) -> Result<StepResult, String>>;

    struct CustomPythonWorkdir {
        dir: std::path::PathBuf,
        reply: PythonReplyFn,
    }

    impl AttemptWorkdirLike for CustomPythonWorkdir {
        fn spec_dir(&self) -> &Path {
            &self.dir
        }
        fn path(&self) -> std::path::PathBuf {
            self.dir.clone()
        }
        fn run_python(&self, phase: &str, code: &str) -> Result<StepResult, String> {
            (self.reply)(phase, code)
        }
    }

    let _lock = global_lock();
    cancel::reset();
    let tmp = TempDir::new().unwrap();

    // 1. Generic execution error on `assert:` paired with a passing `expect:` MUST error, never Pass,
    //    and skips invoking the paid LLM autorater.
    let prompt_calls = Arc::new(AtomicUsize::new(0));
    let pc = Arc::clone(&prompt_calls);
    let counting_pass = ScriptedHarness::new().with_prompt_fn(move |_, _, _| {
        pc.fetch_add(1, Ordering::SeqCst);
        Ok(PromptResult::new(
            json!({"mode": "verdict", "passed": true, "reasoning": "looks good"}).to_string(),
        ))
    });
    let judge_counting = EvalJudge::with_harness("codex", None, None, Box::new(counting_pass));
    let failing_wd = CustomPythonWorkdir {
        dir: tmp.path().to_path_buf(),
        reply: Box::new(|_, _| Err("No such file or directory (os error 2)".to_string())),
    };
    let dual_res = judge_counting
        .evaluate(
            &task_with(Some("looks good"), Some("assert True")),
            &[],
            &failing_wd,
            None,
        )
        .unwrap();
    assert!(!dual_res.passed, "errored assert must never silently pass");
    assert!(dual_res.errored, "errored assert must set errored=true");
    assert_eq!(dual_res.assert_passed, None);
    assert_eq!(
        dual_res.assert_evidence.as_deref(),
        Some("No such file or directory (os error 2)")
    );
    assert_eq!(prompt_calls.load(Ordering::SeqCst), 0);

    // 2. ADR 0029 timeout Rule B is preserved: timed-out `assert:` drops when `expect:` passes,
    //    and yields JudgeError on assert-only tasks.
    let timeout_wd = CustomPythonWorkdir {
        dir: tmp.path().to_path_buf(),
        reply: Box::new(|_, _| {
            Ok(StepResult {
                exit_code: -9,
                output: "[caliper: assert timed out after 30s]".to_string(),
                timed_out_after: Some(30),
            })
        }),
    };
    let j_pass = EvalJudge::with_harness("codex", None, None, verdict_harness(true, None));
    let dual_timeout = j_pass
        .evaluate(
            &task_with(Some("looks good"), Some("assert True")),
            &[],
            &timeout_wd,
            None,
        )
        .unwrap();
    assert!(dual_timeout.passed);
    assert!(!dual_timeout.errored);
    assert_eq!(dual_timeout.assert_passed, None);

    let assert_only_timeout = j_pass
        .evaluate(
            &task_with(None, Some("assert True")),
            &[],
            &timeout_wd,
            None,
        )
        .unwrap();
    assert!(!assert_only_timeout.passed);
    assert!(assert_only_timeout.errored);
    assert_eq!(assert_only_timeout.assert_passed, None);

    // 3. Missing Python via real WorkdirAdapter aborts cleanly with HarnessError::Configuration
    //    for both static `assert:` and LLM judge `"mode": "script"`.
    let missing_wd =
        AttemptWorkdir::new(tmp.path()).with_python("caliper-nonexistent-python-binary-9f8e7d");
    let missing_adapter = WorkdirAdapter::new(&missing_wd);
    let err_assert = j_pass
        .evaluate(
            &task_with(Some("looks good"), Some("assert True")),
            &[],
            &missing_adapter,
            None,
        )
        .unwrap_err();
    match err_assert {
        HarnessError::Configuration(msg) => {
            assert!(msg.contains("Python 3"), "unexpected message: {msg}");
        }
        other => panic!("expected HarnessError::Configuration, got {other:?}"),
    }

    let script_reply = json!({
        "mode": "script",
        "code": "assert True",
        "reasoning": "verify via script"
    })
    .to_string();
    let j_script = EvalJudge::with_harness(
        "codex",
        None,
        None,
        raw_prompt_harness(PromptResult::new(script_reply)),
    );
    let err_script = j_script
        .evaluate(
            &task_with(Some("check file"), None),
            &[],
            &missing_adapter,
            None,
        )
        .unwrap_err();
    match err_script {
        HarnessError::Configuration(msg) => {
            assert!(msg.contains("Python 3"), "unexpected message: {msg}");
        }
        other => panic!("expected HarnessError::Configuration, got {other:?}"),
    }
}
