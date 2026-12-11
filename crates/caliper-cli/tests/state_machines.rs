//! Statechart locks and stateful property tests matching `docs/statecharts.md`.
//!
//! Locks all three Mermaid statecharts in `docs/statecharts.md` against the
//! real Rust implementation (`caliper-domain`, `caliper-runtime::cancel`, and
//! `skills/hillclimb-skill/climb.py`), porting `tests/test_state_machines.py`.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(unix)]
use std::sync::Mutex;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

use caliper_cli::reporter::comparison_to_json;
use caliper_core::{
    AggregateScore, AttemptRecord, AttemptResult, CliRefusal, ConversationTurn, JudgeResult,
    Outcome, PlantedTurn, RefusalKind, RunMeta, RunResults, StepResult, TaskResult, TaskSpec,
    TranscriptTurn, ERA_INSTALL_AND_DISCOVER,
};
use caliper_domain::state_machine::{
    outcome_state_name, verdict_exit_edge, verdict_outcome, Edge, JudgeVerdict, VerdictFacts,
    VerdictResolution, HILLCLIMB_EDGES, HILLCLIMB_MIN_TASKS, PROCESS_EDGES, VERDICT_EDGES,
};
use caliper_domain::{
    assemble_attempt, diff_runs, ActivationDetector, AttemptEnded, AttemptWorkdirLike, JudgeLike,
    Sandbox, SetupFailed,
};
#[cfg(unix)]
use caliper_runtime::cancel;
use chrono::Utc;
use proptest::prelude::*;
use regex::Regex;
use serde_json::Value;
use tempfile::TempDir;

/// Serialize tests touching process-global `caliper_runtime::cancel` state.
#[cfg(unix)]
static CANCEL_LOCK: Mutex<()> = Mutex::new(());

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

fn extract_mermaid_charts() -> Vec<BTreeSet<(String, String)>> {
    let text = fs::read_to_string(repo_root().join("docs/statecharts.md"))
        .expect("docs/statecharts.md must exist");
    let block_re = Regex::new(r"(?s)```mermaid\r?\n(.*?)```").unwrap();
    let edge_re = Regex::new(r"(?m)^\s*(\[\*\]|\w+)\s*-->\s*(\[\*\]|\w+)").unwrap();

    block_re
        .captures_iter(&text)
        .map(|cap| {
            let body = cap.get(1).unwrap().as_str();
            edge_re
                .captures_iter(body)
                .map(|e| (e[1].to_string(), e[2].to_string()))
                .collect()
        })
        .collect()
}

fn edge_set(edges: &[Edge]) -> BTreeSet<(String, String)> {
    edges
        .iter()
        .map(|(a, b)| ((*a).to_string(), (*b).to_string()))
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Chart-to-code edge locks (`docs/statecharts.md`)
// ---------------------------------------------------------------------------

#[test]
fn verdict_chart_ends_in_every_outcome() {
    let mut reached: BTreeSet<&str> = BTreeSet::new();
    for &(from, to) in VERDICT_EDGES {
        if matches!(
            to,
            "Pass"
                | "TaskFail"
                | "JudgeError"
                | "InfraError"
                | "Timeout"
                | "Cheat"
                | "NotChecked"
                | "Discarded"
        ) {
            assert_ne!(from, "[*]");
            reached.insert(to);
        }
    }
    let expected: BTreeSet<&str> = [
        Outcome::Pass,
        Outcome::TaskFail,
        Outcome::JudgeError,
        Outcome::InfraError,
        Outcome::Timeout,
        Outcome::Cheat,
        Outcome::NotChecked,
    ]
    .into_iter()
    .map(outcome_state_name)
    .chain(std::iter::once("Discarded"))
    .collect();
    assert_eq!(reached, expected);
}

#[test]
fn each_chart_draws_the_edges_its_machine_moves_along() {
    let charts = extract_mermaid_charts();
    assert_eq!(
        charts.len(),
        3,
        "docs/statecharts.md must hold exactly 3 Mermaid charts (verdict, process, hillclimb)"
    );
    assert_eq!(charts[0], edge_set(VERDICT_EDGES), "verdict chart drifted");
    assert_eq!(charts[1], edge_set(PROCESS_EDGES), "process chart drifted");
    assert_eq!(
        charts[2],
        edge_set(HILLCLIMB_EDGES),
        "hillclimb chart drifted"
    );
}

// ---------------------------------------------------------------------------
// 2. Attempt verdict state machine against real `assemble_attempt`
// ---------------------------------------------------------------------------

struct DummyWorkdir(PathBuf);
impl AttemptWorkdirLike for DummyWorkdir {
    fn spec_dir(&self) -> &Path {
        &self.0
    }

    fn path(&self) -> PathBuf {
        self.0.clone()
    }

    fn run_python(&self, _phase: &str, _code: &str) -> Result<StepResult, String> {
        Ok(StepResult {
            exit_code: 0,
            output: String::new(),
            timed_out_after: None,
        })
    }
}

struct FlagSandbox {
    cheated: bool,
}
impl Sandbox for FlagSandbox {
    fn violations(&self, _transcript: &[ConversationTurn]) -> Vec<String> {
        if self.cheated {
            vec!["read forbidden /secret".to_string()]
        } else {
            Vec::new()
        }
    }
}

struct CountingJudge {
    verdict: JudgeVerdict,
    calls: AtomicUsize,
}
impl JudgeLike for CountingJudge {
    fn evaluate(
        &self,
        _task: &TaskSpec,
        _transcript: &[ConversationTurn],
        _workdir: &dyn AttemptWorkdirLike,
        _history: Option<&[PlantedTurn]>,
    ) -> JudgeResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut res = match self.verdict {
            JudgeVerdict::Pass => {
                let mut r = JudgeResult::new(true);
                r.autorater_passed = Some(true);
                r.autorater_reasoning = Some("ok".to_string());
                r
            }
            JudgeVerdict::TaskFail => {
                let mut r = JudgeResult::new(false);
                r.autorater_passed = Some(false);
                r.autorater_reasoning = Some("nope".to_string());
                r
            }
            JudgeVerdict::JudgeError => {
                let mut r = JudgeResult::new(false);
                r.errored = true;
                r.autorater_reasoning = Some("judge failed".to_string());
                r
            }
        };
        res.resolved_model = Some("fake-judge".to_string());
        res.autorater_seconds = Some(0.01);
        res
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn attempt_verdict_precedence_matches_real_assemble_attempt(
        setup_failed in any::<bool>(),
        cancelled in any::<bool>(),
        timed_out in any::<bool>(),
        exit_nonzero in any::<bool>(),
        refused in any::<bool>(),
        no_model_call in any::<bool>(),
        forbidden_read in any::<bool>(),
        unchecked in any::<bool>(),
        judge_idx in 0u8..3u8,
    ) {
        let facts = VerdictFacts {
            setup_failed,
            cancelled,
            timed_out,
            exit_nonzero,
            refused,
            no_model_call,
            forbidden_read,
            unchecked,
        };
        let judge_verdict = match judge_idx {
            0 => JudgeVerdict::Pass,
            1 => JudgeVerdict::TaskFail,
            _ => JudgeVerdict::JudgeError,
        };

        let task = TaskSpec {
            id: "task-001".to_string(),
            name: "demo".to_string(),
            prompt: "do the task".to_string(),
            expect: (!unchecked).then(|| "passes".to_string()),
            assert_script: None,
            activates: None,
            setup: None,
            cleanup: None,
            history: None,
        };
        let ended = if setup_failed {
            AttemptEnded::SetupFailed(SetupFailed::new("setup boom"))
        } else {
            let transcript = if no_model_call {
                Vec::new()
            } else {
                vec![ConversationTurn::new("assistant", "done")]
            };
            let output = if no_model_call { "" } else { "done" };
            let mut res = AttemptResult::new(
                transcript,
                output,
                if exit_nonzero { 1 } else { 0 },
                0.2,
            );
            res.timed_out = timed_out;
            res.cancelled = cancelled;
            res.refusal = refused.then(|| CliRefusal::new(RefusalKind::Throttle, "429"));
            AttemptEnded::Ran(res)
        };

        let judge = CountingJudge {
            verdict: judge_verdict,
            calls: AtomicUsize::new(0),
        };
        let detector = ActivationDetector::new::<[&str; 0], [&str; 0]>([], []);
        let sandbox = FlagSandbox {
            cheated: forbidden_read,
        };
        let wd = DummyWorkdir(PathBuf::from("."));
        let assembled = assemble_attempt(
            ended,
            1,
            &task,
            &wd,
            None,
            &detector,
            &sandbox,
            &judge,
            0,
            None,
        );

        let expected = verdict_outcome(facts, judge_verdict);
        match (expected, assembled) {
            (VerdictResolution::Discarded, None) => {}
            (VerdictResolution::Recorded(exp_outcome), Some(got)) => {
                prop_assert_eq!(got.record.outcome, exp_outcome);
            }
            (exp, got) => {
                prop_assert!(false, "expected {exp:?}, got {got:?} for facts={facts:?}");
            }
        }

        // Paid judge is called iff the terminal exit edge originates from `Judge`.
        let edge = verdict_exit_edge(facts, judge_verdict);
        prop_assert!(VERDICT_EDGES.contains(&edge));
        let expected_calls = usize::from(edge.0 == "Judge");
        prop_assert_eq!(judge.calls.load(Ordering::SeqCst), expected_calls);
    }
}

// ---------------------------------------------------------------------------
// 3. Tracked process state machine against real `caliper_runtime::cancel`
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn tracked_process_state_machine_matches_real_cancel_module() {
    let _guard = CANCEL_LOCK.lock().unwrap();
    cancel::reset();

    // Path 1: [*] -> Live -> Finished (exits on its own, was_killed == false).
    {
        let mut child = Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn quick child");
        let track = cancel::track(child.id(), true, None);
        let id = track.id();
        let status = child.wait().expect("wait quick child");
        assert!(status.success());
        drop(track);
        assert!(!cancel::was_killed(id));
    }

    // Path 2: [*] -> Live -> Killed (stop kills live child, was_killed == true).
    {
        cancel::reset();
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30"])
            .spawn()
            .expect("spawn sleeping child");
        let track = cancel::track(child.id(), true, None);
        let id = track.id();
        cancel::request();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(
            child.try_wait().unwrap().is_some(),
            "cancel::request() must kill live tracked child"
        );
        drop(track);
        assert!(cancel::was_killed(id));
    }

    // Path 3: [*] -> Killed (spawned after a stop outside a cleanup hook).
    {
        assert!(cancel::requested());
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30"])
            .spawn()
            .expect("spawn child after stop");
        let track = cancel::track(child.id(), true, None);
        let id = track.id();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(child.try_wait().unwrap().is_some());
        drop(track);
        assert!(cancel::was_killed(id));
    }

    // Cleanup hook spawned after stop stays Live (cancel_if_requested = false) -> Finished.
    {
        assert!(cancel::requested());
        let mut child = Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn cleanup child");
        let track = cancel::track(child.id(), false, None);
        let id = track.id();
        let status = child.wait().unwrap();
        assert!(status.success());
        drop(track);
        assert!(!cancel::was_killed(id));
    }

    cancel::reset();
}

// ---------------------------------------------------------------------------
// 4. Held-out boundary state machine against real `skills/hillclimb-skill/climb.py`
// ---------------------------------------------------------------------------

fn build_climb_run(names: &[String], pass_flags: &[bool], surface: &str) -> RunResults {
    let mut tasks = Vec::new();
    for (idx, name) in names.iter().enumerate() {
        let passed = pass_flags.get(idx).copied().unwrap_or(true);
        let marker = format!("SECRET_MARKER_{name}");
        let expected = if surface == "description" {
            if idx % 2 == 0 {
                Some(vec!["demo-skill".to_string()])
            } else {
                Some(Vec::new())
            }
        } else {
            None
        };
        let activated = if surface == "description" {
            if passed {
                expected.clone()
            } else if idx % 2 == 0 {
                Some(Vec::new())
            } else {
                Some(vec!["demo-skill".to_string()])
            }
        } else {
            None
        };
        let attempt = AttemptRecord {
            attempt: 1,
            output: format!("output {marker}"),
            duration_seconds: 1.0,
            outcome: if passed {
                Outcome::Pass
            } else {
                Outcome::TaskFail
            },
            hook_failures: Vec::new(),
            usage: None,
            transcript: Some(vec![TranscriptTurn::from(ConversationTurn::new(
                "assistant",
                format!("transcript {marker}"),
            ))]),
            cheat_evidence: Vec::new(),
            activated,
            activation_passed: (surface == "description").then_some(passed),
            builtin_activated: None,
            assert_passed: None,
            assert_evidence: None,
            autorater_passed: Some(passed),
            autorater_reasoning: Some(format!("judge {marker}")),
            autorater_script: None,
            judge_seconds: Some(0.1),
            tool_seconds: Some(0.0),
            retries: 0,
        };
        tasks.push(TaskResult {
            task_id: format!("task-{idx:03}"),
            task_name: name.clone(),
            attempts: vec![attempt],
            activation_expected: expected,
            expect: Some(format!("expect {marker}")),
            prompt: Some(format!("prompt {marker}")),
        });
    }
    let aggregate = AggregateScore::from_task_results(&tasks, 1, None);
    RunResults {
        run: RunMeta {
            spec: "demo-skill".to_string(),
            timestamp: Utc::now(),
            k: 1,
            backend: "claude-code".to_string(),
            model: Some("haiku".to_string()),
            effort: None,
            effort_source: None,
            era: Some(ERA_INSTALL_AND_DISCOVER.to_string()),
            ablated: Vec::new(),
            mcp_servers: None,
            user_customizations: false,
            loaded_user_customizations: None,
            judge_backend: Some("claude-code".to_string()),
            judge_model: None,
            judge_effort: None,
            judge_prompt_version: None,
            cli_version: None,
            judge_cli_version: None,
            interrupted: false,
            hook_failures: Vec::new(),
        },
        skill_snapshots: Vec::new(),
        task_results: tasks,
        aggregate,
    }
}

fn run_climb(args: &[&str], stdin_data: Option<&str>) -> std::process::Output {
    let script = repo_root().join("skills/hillclimb-skill/climb.py");
    let mut cmd = Command::new(python_bin());
    cmd.arg(&script).args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().expect("spawn climb.py");
    if let Some(input) = stdin_data {
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    child.wait_with_output().expect("wait climb.py")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(12))]

    #[test]
    fn held_out_boundary_machine_matches_real_climb_py(
        count in HILLCLIMB_MIN_TASKS..=12usize,
        use_description in any::<bool>(),
        seed in 0u32..100_000u32,
        pass_a in prop::collection::vec(any::<bool>(), 12),
        pass_b in prop::collection::vec(any::<bool>(), 12),
    ) {
        let dir = TempDir::new().unwrap();
        let run_path = dir.path().join("run.json");
        let state_path = dir.path().join("hillclimb/state.json");
        let surface = if use_description { "description" } else { "body" };

        // Unsplit -> Unsplit: fewer than MIN_TASKS must be refused without creating state.
        let small_names: Vec<String> = (0..(HILLCLIMB_MIN_TASKS - 1))
            .map(|i| format!("task-{i:02}"))
            .collect();
        let small_run = build_climb_run(&small_names, &pass_a, surface);
        fs::write(&run_path, serde_json::to_string(&small_run).unwrap()).unwrap();
        let seed_s = seed.to_string();
        let mut split_args = vec![
            "split",
            run_path.to_str().unwrap(),
            state_path.to_str().unwrap(),
            "--surface",
            surface,
            "--seed",
            &seed_s,
        ];
        if use_description {
            split_args.extend(["--skill", "demo-skill"]);
        }
        let refused_small = run_climb(&split_args, None);
        prop_assert!(!refused_small.status.success());
        prop_assert!(!state_path.exists());

        // Unsplit -> Split: >= MIN_TASKS succeeds and fixes train/held-out.
        let names: Vec<String> = (0..count).map(|i| format!("task-{i:02}")).collect();
        let run_a = build_climb_run(&names, &pass_a, surface);
        fs::write(&run_path, serde_json::to_string(&run_a).unwrap()).unwrap();
        let ok_split = run_climb(&split_args, None);
        prop_assert!(
            ok_split.status.success(),
            "split failed: {}",
            String::from_utf8_lossy(&ok_split.stderr)
        );
        let saved_state = fs::read_to_string(&state_path).unwrap();
        let state: Value = serde_json::from_str(&saved_state).unwrap();
        let train: BTreeSet<String> = state["train"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let held_out: BTreeSet<String> = state["held_out"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        prop_assert!(train.is_disjoint(&held_out));
        prop_assert!(!held_out.is_empty());
        prop_assert_eq!(train.len() + held_out.len(), names.len());

        // Split -> Split: second split is refused and leaves state bit-for-bit unchanged.
        let second_split = run_climb(&split_args, None);
        prop_assert!(!second_split.status.success());
        prop_assert_eq!(fs::read_to_string(&state_path).unwrap(), saved_state.as_str());

        // Split -> Split: `failures` hides every held-out task name and marker.
        let fail_out = run_climb(
            &["failures", run_path.to_str().unwrap(), state_path.to_str().unwrap()],
            None,
        );
        prop_assert!(fail_out.status.success());
        let fail_txt = String::from_utf8_lossy(&fail_out.stdout);
        for hidden in &held_out {
            let marker = format!("SECRET_MARKER_{hidden}");
            prop_assert!(!fail_txt.contains(hidden.as_str()));
            prop_assert!(!fail_txt.contains(marker.as_str()));
        }

        // Split -> Split: `failures --task <held_out>` is refused.
        let hidden_one = held_out.iter().next().unwrap();
        let refused_task = run_climb(
            &[
                "failures",
                run_path.to_str().unwrap(),
                state_path.to_str().unwrap(),
                "--task",
                hidden_one,
            ],
            None,
        );
        prop_assert!(!refused_task.status.success());

        // Split -> Split: `scores` over Rust `diff_runs` + `comparison_to_json` hides held-out.
        let run_b = build_climb_run(&names, &pass_b, surface);
        let cmp_json = comparison_to_json(&diff_runs(&run_a, &run_b).unwrap());
        let scores_out = run_climb(&["scores", state_path.to_str().unwrap()], Some(&cmp_json));
        prop_assert!(
            scores_out.status.success(),
            "scores failed: {}",
            String::from_utf8_lossy(&scores_out.stderr)
        );
        let scores_txt = String::from_utf8_lossy(&scores_out.stdout);
        for hidden in &held_out {
            let marker = format!("SECRET_MARKER_{hidden}");
            prop_assert!(!scores_txt.contains(hidden.as_str()));
            prop_assert!(!scores_txt.contains(marker.as_str()));
        }
        prop_assert_eq!(fs::read_to_string(&state_path).unwrap(), saved_state.as_str());
    }
}
