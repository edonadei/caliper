mod common;

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use caliper_core::{
    AttemptResult, CliRefusal, ConversationTurn, EffortSource, EvalSpec, HookPhase, JudgeResult,
    Outcome, RefusalKind, RunContext,
};
use caliper_harness::{
    render_judge_prompt, run, AttemptEvent, EvalJudge, HarnessError, RunError, RunOptions,
    JUDGE_PROMPT_VERSION,
};
use caliper_runtime::cancel;
use proptest::prelude::*;
use tempfile::TempDir;

use common::{
    agent_result, failed_result, global_lock, python_bin, simple_spec, simple_task,
    ScriptedHarness, ScriptedJudge,
};

fn py_cmd(code: &str) -> String {
    let hex: String = code.bytes().map(|b| format!("{b:02x}")).collect();
    format!(
        "{} -c \"exec(bytes.fromhex('{hex}').decode())\"",
        python_bin()
    )
}

#[test]
fn run_refuses_k_less_than_one() {
    let _lock = global_lock();
    let tmp = TempDir::new().unwrap();
    let spec = simple_spec(vec![simple_task("task-001", "t")]);
    let opts = RunOptions {
        k: 0,
        ..Default::default()
    };
    let err = run(
        &spec,
        &tmp.path().join("s.eval.yaml"),
        &ScriptedHarness::new(),
        &ScriptedJudge::default(),
        opts,
    )
    .unwrap_err();
    assert!(matches!(err, RunError::InvalidInput(_)));
    assert!(err.to_string().contains("k must be at least 1"));
}

#[test]
fn setup_and_cleanup_hooks_and_shared_attempt_workdir() {
    let _lock = global_lock();
    let tmp = TempDir::new().unwrap();
    let cleaned = tmp.path().join("cleaned");

    // 1. Failed setup skips agent and judge, still runs cleanup, records HookFailure
    let mut task = simple_task("task-001", "Stale artifact");
    task.setup = Some(py_cmd(
        "import sys; sys.stderr.write('setup broke\\n'); raise SystemExit(7)",
    ));
    task.cleanup = Some(py_cmd(&format!(
        "import pathlib; pathlib.Path({:?}).touch()",
        cleaned.to_string_lossy()
    )));
    let harness = ScriptedHarness::new();
    let judge = EvalJudge::default();
    let results = run(
        &simple_spec(vec![task]),
        &tmp.path().join("stale.eval.yaml"),
        &harness,
        &judge,
        RunOptions {
            k: 1,
            workers: 1,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(harness.call_count(), 0);
    let rec = &results.task_results[0].attempts[0];
    assert_eq!(rec.outcome, Outcome::InfraError);
    assert_eq!(rec.assert_passed, None);
    assert!(cleaned.exists());
    assert_eq!(rec.hook_failures.len(), 1);
    assert_eq!(rec.hook_failures[0].phase, HookPhase::Setup);
    assert_eq!(rec.hook_failures[0].exit_code, 7);
    assert_eq!(rec.hook_failures[0].output, "setup broke");
    assert_eq!(results.run.hook_failures, rec.hook_failures);

    // 2. Failed cleanup keeps agent PASS outcome and reports hook failure
    let mut task2 = simple_task("task-001", "Cleanup failure");
    task2.cleanup = Some(py_cmd(
        "import sys; sys.stderr.write('cleanup broke\\n'); raise SystemExit(9)",
    ));
    let passed = run(
        &simple_spec(vec![task2]),
        &tmp.path().join("hooks.eval.yaml"),
        &ScriptedHarness::new(),
        &EvalJudge::default(),
        RunOptions {
            k: 1,
            workers: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let rec2 = &passed.task_results[0].attempts[0];
    assert_eq!(rec2.outcome, Outcome::Pass);
    assert_eq!(rec2.hook_failures[0].phase, HookPhase::Cleanup);
    assert_eq!(passed.run.hook_failures, rec2.hook_failures);

    // 3. Cancelled agent still runs cleanup and persists cleanup hook failure on RunMeta
    let cleaned_cancel = tmp.path().join("cleaned-cancel");
    let mut task3 = simple_task("task-001", "Cancelled");
    task3.cleanup = Some(py_cmd(&format!(
        "import pathlib, sys; pathlib.Path({:?}).touch(); sys.stderr.write('c-fail\\n'); raise SystemExit(9)",
        cleaned_cancel.to_string_lossy()
    )));
    let mut cancelled_res = AttemptResult::new(Vec::new(), "", -9, 0.01);
    cancelled_res.cancelled = true;
    let res_cancel = run(
        &simple_spec(vec![task3]),
        &tmp.path().join("cancel.eval.yaml"),
        &ScriptedHarness::new().with_result(cancelled_res),
        &EvalJudge::default(),
        RunOptions {
            k: 1,
            workers: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(cleaned_cancel.exists());
    assert!(res_cancel.task_results[0].attempts.is_empty());
    assert_eq!(res_cancel.run.hook_failures.len(), 1);
    assert_eq!(res_cancel.run.hook_failures[0].phase, HookPhase::Cleanup);

    // 4. Shared workdir across setup, agent, and assert, cleaned up after attempt
    let spec_dir = tmp.path().join("spec");
    fs::create_dir_all(&spec_dir).unwrap();
    fs::write(spec_dir.join("fixture.txt"), "from spec dir").unwrap();
    let seen_workdir = Arc::new(Mutex::new(None::<String>));
    let seen_clone = Arc::clone(&seen_workdir);
    let saw_setup = Arc::new(AtomicBool::new(false));
    let saw_setup_clone = Arc::clone(&saw_setup);
    let wd_harness = ScriptedHarness::new().with_run_fn(move |ctx| {
        let wd = Path::new(&ctx.workdir);
        *seen_clone.lock().unwrap() = Some(ctx.workdir.clone());
        saw_setup_clone.store(wd.join("SETUP_MARKER").exists(), Ordering::SeqCst);
        fs::write(wd.join("out.txt"), "banana").unwrap();
        Ok(agent_result("done"))
    });
    let mut wd_task = simple_task("task-001", "Shared workdir");
    wd_task.setup = Some(py_cmd(
        "import pathlib; pathlib.Path('SETUP_MARKER').touch()",
    ));
    wd_task.assert_script = Some(concat!(
        "import os\n",
        "from pathlib import Path\n",
        "assert Path('out.txt').read_text() == 'banana'\n",
        "assert Path('SETUP_MARKER').exists()\n",
        "assert Path.cwd().resolve() == Path(os.environ['CALIPER_WORKDIR']).resolve()\n",
        "assert (Path(os.environ['CALIPER_SPEC_DIR']) / 'fixture.txt').read_text() == 'from spec dir'\n",
    ).to_string());
    let wd_results = run(
        &simple_spec(vec![wd_task]),
        &spec_dir.join("workdir.eval.yaml"),
        &wd_harness,
        &EvalJudge::default(),
        RunOptions {
            k: 1,
            workers: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(saw_setup.load(Ordering::SeqCst));
    assert_eq!(
        wd_results.task_results[0].attempts[0].outcome,
        Outcome::Pass
    );
    let wd_path = seen_workdir.lock().unwrap().clone().unwrap();
    assert!(!Path::new(&wd_path).exists());

    // 5. Hanging setup times out cleanly via step_timeouts override
    let mut hang_task = simple_task("task-001", "Hanging setup");
    hang_task.setup = Some(py_cmd("import time; time.sleep(30)"));
    let mut opts = RunOptions {
        k: 1,
        workers: 1,
        ..Default::default()
    };
    opts.step_timeouts.insert("setup".to_string(), 1);
    let hang_harness = ScriptedHarness::new();
    let hang_res = run(
        &simple_spec(vec![hang_task]),
        &tmp.path().join("hang.eval.yaml"),
        &hang_harness,
        &EvalJudge::default(),
        opts,
    )
    .unwrap();
    assert_eq!(hang_harness.call_count(), 0);
    let hrec = &hang_res.task_results[0].attempts[0];
    assert_eq!(hrec.outcome, Outcome::InfraError);
    assert_eq!(
        hrec.assert_evidence.as_deref(),
        Some("setup timed out after 1s")
    );
}

#[test]
fn fail_fast_and_judge_error_streak_and_task_done_callback() {
    let _lock = global_lock();
    let tmp = TempDir::new().unwrap();
    let spec = simple_spec(vec![simple_task("task-001", "t")]);
    let spec_path = tmp.path().join("ff.eval.yaml");

    // 1. Fail-fast does NOT reset streak on JudgeError: [Infra, JudgeError, Infra] -> stops at 3 of 4
    let harness = ScriptedHarness::new().with_run_fn(|ctx| {
        if ctx.attempt == 1 || ctx.attempt == 3 {
            Ok(failed_result("agent failed"))
        } else {
            Ok(agent_result("judge this"))
        }
    });
    let judge_calls = Arc::new(AtomicUsize::new(0));
    let jc = Arc::clone(&judge_calls);
    let judge = ScriptedJudge::new(true).with_eval_fn(move |_, _, _, _| {
        let n = jc.fetch_add(1, Ordering::SeqCst);
        let mut r = JudgeResult::new(n != 0);
        if n == 0 {
            r.errored = true;
        }
        Ok(r)
    });
    let task_done = Arc::new(Mutex::new(Vec::<String>::new()));
    let td = Arc::clone(&task_done);
    let results = run(
        &spec,
        &spec_path,
        &harness,
        &judge,
        RunOptions {
            k: 4,
            workers: 1,
            fail_fast_unusable: 2,
            on_task_done: Some(Box::new(move |tr| {
                td.lock().unwrap().push(tr.task_id.clone());
            })),
            ..Default::default()
        },
    )
    .unwrap();

    let tr = &results.task_results[0];
    assert_eq!(
        tr.outcomes(),
        vec![
            Outcome::InfraError,
            Outcome::JudgeError,
            Outcome::InfraError
        ]
    );
    assert_eq!(tr.unusable(), 3);
    assert_eq!(*task_done.lock().unwrap(), vec!["task-001"]);
}

#[test]
fn attempt_parallelism_barriers_round_robin_and_sequential_fail_fast() {
    let _lock = global_lock();
    let tmp = TempDir::new().unwrap();
    let spec_path = tmp.path().join("par.eval.yaml");

    // 1. Single task k=4, workers=4 overlap on barrier, complete in reverse order [4,3,2,1], record [1,2,3,4]
    let barrier = Arc::new(Barrier::new(4));
    let gates: Arc<HashMap<usize, (Mutex<bool>, Condvar)>> = Arc::new(
        (1..=4)
            .map(|i| (i, (Mutex::new(i == 4), Condvar::new())))
            .collect(),
    );
    let completed = Arc::new(Mutex::new(Vec::<usize>::new()));

    let b_run = Arc::clone(&barrier);
    let g_run = Arc::clone(&gates);
    let harness = ScriptedHarness::new().with_run_fn(move |ctx| {
        b_run.wait();
        let (lock, cvar) = &g_run[&ctx.attempt];
        let mut ready = lock.lock().unwrap();
        while !*ready {
            ready = cvar.wait(ready).unwrap();
        }
        Ok(agent_result(&format!("answer {}", ctx.attempt)))
    });

    let c_done = Arc::clone(&completed);
    let g_done = Arc::clone(&gates);
    let res = run(
        &simple_spec(vec![simple_task("task-001", "solo")]),
        &spec_path,
        &harness,
        &ScriptedJudge::default(),
        RunOptions {
            k: 4,
            workers: 4,
            on_attempt_done: Some(Box::new(move |ev: AttemptEvent| {
                c_done.lock().unwrap().push(ev.attempt);
                if ev.attempt > 1 {
                    let (lock, cvar) = &g_done[&(ev.attempt - 1)];
                    *lock.lock().unwrap() = true;
                    cvar.notify_all();
                }
            })),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(*completed.lock().unwrap(), vec![4, 3, 2, 1]);
    let atts = &res.task_results[0].attempts;
    assert_eq!(
        atts.iter().map(|a| a.attempt).collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    assert_eq!(
        atts.iter().map(|a| a.output.as_str()).collect::<Vec<_>>(),
        vec!["answer 1", "answer 2", "answer 3", "answer 4"]
    );

    // 2. Workers shared across tasks (2 tasks × k=3 = 6 simultaneous on barrier)
    let barrier6 = Arc::new(Barrier::new(6));
    let b6 = Arc::clone(&barrier6);
    let h6 = ScriptedHarness::new().with_run_fn(move |_| {
        b6.wait();
        Ok(agent_result("ok"))
    });
    let two_tasks = simple_spec(vec![
        simple_task("task-001", "T1"),
        simple_task("task-002", "T2"),
    ]);
    let r6 = run(
        &two_tasks,
        &spec_path,
        &h6,
        &ScriptedJudge::default(),
        RunOptions {
            k: 3,
            workers: 6,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        r6.task_results
            .iter()
            .map(|t| t.attempts.len())
            .sum::<usize>(),
        6
    );

    // 3. Round-robin scheduling across 3 tasks with 1 worker
    let started = Arc::new(Mutex::new(Vec::<(String, usize)>::new()));
    let st_clone = Arc::clone(&started);
    let h_rr = ScriptedHarness::new().with_run_fn(move |ctx| {
        st_clone
            .lock()
            .unwrap()
            .push((ctx.task_id.clone(), ctx.attempt));
        Ok(agent_result("ok"))
    });
    let three_tasks = simple_spec(vec![
        simple_task("task-001", "T1"),
        simple_task("task-002", "T2"),
        simple_task("task-003", "T3"),
    ]);
    run(
        &three_tasks,
        &spec_path,
        &h_rr,
        &ScriptedJudge::default(),
        RunOptions {
            k: 2,
            workers: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        *started.lock().unwrap(),
        vec![
            ("task-001".to_string(), 1),
            ("task-002".to_string(), 1),
            ("task-003".to_string(), 1),
            ("task-001".to_string(), 2),
            ("task-002".to_string(), 2),
            ("task-003".to_string(), 2),
        ]
    );

    // 4. fail_fast_unusable > 0 keeps each task sequential (peak per-task concurrency == 1)
    let live: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let peak = Arc::new(AtomicUsize::new(0));
    let l_clone = Arc::clone(&live);
    let p_clone = Arc::clone(&peak);
    let h_seq = ScriptedHarness::new().with_run_fn(move |ctx| {
        {
            let mut m = l_clone.lock().unwrap();
            let c = m.entry(ctx.task_id.clone()).or_insert(0);
            *c += 1;
            p_clone.fetch_max(*c, Ordering::SeqCst);
        }
        thread::sleep(Duration::from_millis(40));
        {
            let mut m = l_clone.lock().unwrap();
            *m.get_mut(&ctx.task_id).unwrap() -= 1;
        }
        Ok(failed_result("fail"))
    });
    run(
        &two_tasks,
        &spec_path,
        &h_seq,
        &ScriptedJudge::default(),
        RunOptions {
            k: 3,
            workers: 6,
            fail_fast_unusable: 3,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(peak.load(Ordering::SeqCst), 1);
}

#[test]
fn metadata_consensus_warnings_effort_source_and_judge_provenance() {
    let _lock = global_lock();
    let tmp = TempDir::new().unwrap();
    let spec_path = tmp.path().join("meta.eval.yaml");

    let mut task = simple_task("task-001", "t");
    task.expect = Some("says ok".to_string());
    task.assert_script = None;
    let spec = simple_spec(vec![task]);

    // Mixed models (b, a, a) -> picks 'a' and warns; mixed effort sources (config, reported, named) for 'high' -> picks Reported!
    let models = ["m-b", "m-a", "m-a"];
    let sources = [
        EffortSource::Config,
        EffortSource::Reported,
        EffortSource::Named,
    ];
    let mut harness = ScriptedHarness::new().with_run_fn(move |ctx| {
        let mut r = agent_result("ok");
        r.resolved_model = Some(models[ctx.attempt - 1].to_string());
        r.effort = Some("high".to_string());
        r.effort_source = Some(sources[ctx.attempt - 1]);
        Ok(r)
    });
    harness.model = Some("m-a".to_string());
    harness.effort = Some("low".to_string());
    harness.cli_version = Some("agent 1.0".to_string());

    let j_models = ["jm-b", "jm-a", "jm-a"];
    let j_idx = Arc::new(AtomicUsize::new(0));
    let ji = Arc::clone(&j_idx);
    let mut judge = ScriptedJudge::new(true).with_eval_fn(move |_, _, _, _| {
        let i = ji.fetch_add(1, Ordering::SeqCst);
        let mut jr = JudgeResult::new(true);
        jr.resolved_model = Some(j_models[i].to_string());
        Ok(jr)
    });
    judge.backend = "codex".to_string();
    judge.model = Some("opus".to_string());
    judge.effort = Some("low".to_string());
    judge.prompt_version = Some(JUDGE_PROMPT_VERSION.to_string());
    judge.cli_version = Some("codex 0.162".to_string());

    let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
    let w = Arc::clone(&warnings);
    let before_called = Arc::new(AtomicBool::new(false));
    let bc = Arc::clone(&before_called);

    let res = run(
        &spec,
        &spec_path,
        &harness,
        &judge,
        RunOptions {
            k: 3,
            workers: 1,
            on_warning: Some(Box::new(move |msg| {
                w.lock().unwrap().push(msg.to_string());
            })),
            before_attempts: Some(Box::new(move || {
                bc.store(true, Ordering::SeqCst);
            })),
            ..Default::default()
        },
    )
    .unwrap();

    assert!(before_called.load(Ordering::SeqCst));
    assert_eq!(res.run.model.as_deref(), Some("m-a"));
    assert_eq!(res.run.effort.as_deref(), Some("high"));
    assert_eq!(res.run.effort_source, Some(EffortSource::Reported));
    assert_eq!(res.run.judge_backend.as_deref(), Some("codex"));
    assert_eq!(res.run.judge_model.as_deref(), Some("jm-a"));
    assert_eq!(res.run.judge_effort.as_deref(), Some("low"));
    assert_eq!(
        res.run.judge_prompt_version.as_deref(),
        Some(JUDGE_PROMPT_VERSION)
    );
    assert_eq!(res.run.cli_version.as_deref(), Some("agent 1.0"));
    assert_eq!(res.run.judge_cli_version.as_deref(), Some("codex 0.162"));

    let warns = warnings.lock().unwrap();
    assert!(warns
        .iter()
        .any(|m| m.contains("Different models") && m.contains("'m-b' ×1")));
    assert!(warns
        .iter()
        .any(|m| m.starts_with("Judge: Different models")));
    assert!(warns
        .iter()
        .any(|m| m.contains("Requested effort 'low', ran 'high'.")));

    // Saved task carries prompt & expect so render_judge_prompt rebuilds identically
    let saved = &res.task_results[0];
    let rebuilt = render_judge_prompt(
        saved.expect.as_deref().unwrap(),
        saved.prompt.as_deref().unwrap(),
        saved.attempts[0].transcript.as_deref().unwrap(),
        None,
    );
    assert!(rebuilt.contains("says ok"));

    // Assert-only run records no judge_cli_version and no judge_prompt_version
    let assert_only = simple_spec(vec![simple_task("task-001", "a")]);
    let mut judge_ao = ScriptedJudge::new(true);
    judge_ao.backend = "codex".to_string();
    judge_ao.prompt_version = Some(JUDGE_PROMPT_VERSION.to_string());
    judge_ao.cli_version = Some("codex 0.162".to_string());
    let res_ao = run(
        &assert_only,
        &spec_path,
        &harness,
        &judge_ao,
        RunOptions {
            k: 1,
            workers: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(res_ao.run.judge_cli_version, None);
    assert_eq!(res_ao.run.judge_prompt_version, None);
}

#[test]
fn fatal_judge_error_aborts_run_preserving_finished_attempts() {
    let _lock = global_lock();
    let tmp = TempDir::new().unwrap();
    let mut task = simple_task("task-001", "t");
    task.expect = Some("works".to_string());
    task.assert_script = None;
    let spec = simple_spec(vec![task]);

    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let judge = ScriptedJudge::new(true).with_eval_fn(move |_, _, _, _| {
        if c.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(JudgeResult::new(true))
        } else {
            Err(HarnessError::login_required(
                "judge token expired",
                "codex",
                Some(vec!["codex".to_string(), "login".to_string()]),
            ))
        }
    });

    let err = run(
        &spec,
        &tmp.path().join("abort.eval.yaml"),
        &ScriptedHarness::new(),
        &judge,
        RunOptions {
            k: 3,
            workers: 1,
            ..Default::default()
        },
    )
    .unwrap_err();
    let aborted = err.into_aborted().expect("expected RunAborted");
    assert!(aborted.cause.is_login_required());
    assert!(aborted.results.run.interrupted);
    // Attempt 1 finished before attempt 2 aborted, so attempt 1 is preserved and attempt 3 never ran
    assert_eq!(aborted.results.task_results[0].attempts.len(), 1);
    assert_eq!(aborted.results.task_results[0].attempts[0].attempt, 1);
}

#[test]
fn cancelling_setup_skips_agent_and_still_runs_cleanup() {
    let _lock = global_lock();
    cancel::reset();
    let tmp = TempDir::new().unwrap();
    let started = tmp.path().join("setup-started");
    let cleaned = tmp.path().join("cleanup-ran");

    let mut task = simple_task("task-001", "Interrupted setup");
    task.setup = Some(py_cmd(&format!(
        "import pathlib, time; pathlib.Path({:?}).touch(); time.sleep(10)",
        started.to_string_lossy()
    )));
    task.cleanup = Some(py_cmd(&format!(
        "import pathlib; pathlib.Path({:?}).touch()",
        cleaned.to_string_lossy()
    )));

    let spec = simple_spec(vec![task]);
    let spec_path = tmp.path().join("int.eval.yaml");
    let harness = Arc::new(ScriptedHarness::new());
    let h_thread = Arc::clone(&harness);

    let handle = thread::spawn(move || {
        run(
            &spec,
            &spec_path,
            h_thread.as_ref(),
            &EvalJudge::default(),
            RunOptions {
                k: 1,
                workers: 1,
                ..Default::default()
            },
        )
    });

    let wait_start = Instant::now();
    while !started.exists() && wait_start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(started.exists());
    cancel::request();

    let results = handle.join().unwrap().unwrap();
    cancel::reset();
    assert!(cleaned.exists());
    assert_eq!(harness.call_count(), 0);
    assert!(results.run.interrupted);
    assert!(results.task_results[0].attempts.is_empty());
}

// --- Property test: test_a_stopped_run_keeps_what_failed_on_its_own_and_drops_what_it_killed ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    Passes,
    Fails,
    TimesOut,
    Killed,
    FailsWhileStopping,
    Misconfigured,
    Capped,
}

impl Ending {
    fn stops(self) -> bool {
        matches!(
            self,
            Self::Killed | Self::FailsWhileStopping | Self::Misconfigured | Self::Capped
        )
    }

    fn fatal(self) -> bool {
        matches!(self, Self::Misconfigured | Self::Capped)
    }

    fn kept(self) -> Option<Outcome> {
        match self {
            Self::Passes => Some(Outcome::Pass),
            Self::Fails | Self::FailsWhileStopping => Some(Outcome::InfraError),
            Self::TimesOut => Some(Outcome::Timeout),
            Self::Killed | Self::Misconfigured | Self::Capped => None,
        }
    }
}

fn ending_strategy() -> impl Strategy<Value = Ending> {
    prop_oneof![
        Just(Ending::Passes),
        Just(Ending::Fails),
        Just(Ending::TimesOut),
        Just(Ending::Killed),
        Just(Ending::FailsWhileStopping),
        Just(Ending::Misconfigured),
        Just(Ending::Capped),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(60))]

    #[test]
    fn stopped_run_keeps_what_failed_on_its_own_and_drops_what_it_killed(
        endings in prop::collection::vec(ending_strategy(), 1..=6),
        workers in 1usize..=3,
    ) {
        let _lock = global_lock();
        let tmp = TempDir::new().unwrap();
        let spec_path = tmp.path().join("sample.eval.yaml");
        fs::write(&spec_path, "tasks: []\n").unwrap();

        let endings_arc = Arc::new(endings.clone());
        let e_run = Arc::clone(&endings_arc);
        let harness = ScriptedHarness::new().with_run_fn(move |ctx: &RunContext| {
            let ending = e_run[ctx.attempt - 1];
            if ending == Ending::Misconfigured {
                return Err(HarnessError::Configuration("credentials expired mid-run".to_string()));
            }
            if ending.stops() && !ending.fatal() {
                cancel::request();
            }
            let mut res = AttemptResult::new(
                vec![ConversationTurn::new("assistant", "done")],
                "done",
                0,
                0.01,
            );
            match ending {
                Ending::Passes => {}
                Ending::Fails | Ending::FailsWhileStopping => res.exit_code = 1,
                Ending::TimesOut => res.timed_out = true,
                Ending::Killed => {
                    res.exit_code = -9;
                    res.cancelled = true;
                }
                Ending::Capped => {
                    res.refusal = Some(CliRefusal::new(RefusalKind::SpendingCap, "cap reached"));
                }
                Ending::Misconfigured => unreachable!(),
            }
            Ok(res)
        });
        let judge = ScriptedJudge::new(true);

        let mut task = simple_task("task-001", "t");
        task.expect = Some("it works".to_string());
        task.assert_script = None;
        let spec = EvalSpec {
            tasks: vec![task],
            ..simple_spec(Vec::new())
        };

        let outcome = run(
            &spec,
            &spec_path,
            &harness,
            &judge,
            RunOptions {
                k: endings.len(),
                workers,
                timeout: 5,
                ..Default::default()
            },
        );
        cancel::reset();

        let (aborted, results) = match outcome {
            Ok(r) => (false, r),
            Err(RunError::Aborted(a)) => (true, a.results),
            Err(other) => panic!("unexpected run error: {other}"),
        };

        let mut started: Vec<usize> = harness
            .recorded_contexts()
            .into_iter()
            .map(|c| c.attempt)
            .collect();
        started.sort_unstable();

        if workers == 1 {
            let first_stop = endings
                .iter()
                .position(|e| e.stops())
                .map(|i| i + 1)
                .unwrap_or(endings.len());
            let expected_started: Vec<usize> = (1..=first_stop).collect();
            prop_assert_eq!(&started, &expected_started);
        }

        let ran: Vec<(usize, Ending)> = started.iter().map(|&i| (i, endings[i - 1])).collect();
        let kept: Vec<(usize, Outcome)> = ran
            .iter()
            .filter_map(|&(i, e)| e.kept().map(|o| (i, o)))
            .collect();
        let recorded: Vec<(usize, Outcome)> = results.task_results[0]
            .attempts
            .iter()
            .map(|a| (a.attempt, a.outcome))
            .collect();

        prop_assert_eq!(&recorded, &kept);
        prop_assert_eq!(results.run.interrupted, ran.iter().any(|(_, e)| e.stops()));
        prop_assert_eq!(aborted, ran.iter().any(|(_, e)| e.fatal()));
        prop_assert_eq!(
            judge.call_count(),
            kept.iter().filter(|(_, o)| *o == Outcome::Pass).count()
        );
    }
}
