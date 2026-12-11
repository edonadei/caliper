use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use caliper_core::{
    AggregateScore, AttemptRecord, AttemptResult, CliRefusal, ConversationTurn, JudgeResult,
    Outcome, PlantedTurn, RefusalKind, StepResult, TaskResult, TaskSpec, TokenUsage, UsageTotals,
};
use caliper_domain::{
    assemble_attempt, ActivationDetector, AssembledAttempt, AttemptEnded, AttemptWorkdirLike,
    JudgeLike, Sandbox, SetupFailed,
};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

struct DummyWorkdir(PathBuf);

impl AttemptWorkdirLike for DummyWorkdir {
    fn spec_dir(&self) -> &Path {
        &self.0
    }

    fn path(&self) -> PathBuf {
        self.0.join("work")
    }

    fn run_python(&self, _phase: &str, _code: &str) -> Result<StepResult, String> {
        Ok(StepResult {
            exit_code: 0,
            output: String::new(),
            timed_out_after: None,
        })
    }
}

struct RecordingJudge {
    result: JudgeResult,
    calls: AtomicUsize,
}

impl RecordingJudge {
    fn new(result: JudgeResult) -> Self {
        Self {
            result,
            calls: AtomicUsize::new(0),
        }
    }

    fn passing() -> Self {
        Self::new(JudgeResult::new(true))
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl JudgeLike for RecordingJudge {
    fn evaluate(
        &self,
        _task: &TaskSpec,
        _transcript: &[ConversationTurn],
        _workdir: &dyn AttemptWorkdirLike,
        _history: Option<&[PlantedTurn]>,
    ) -> JudgeResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.clone()
    }
}

struct StubSandbox(Vec<String>);

impl StubSandbox {
    fn clean() -> Self {
        Self(vec![])
    }

    fn with(found: &[&str]) -> Self {
        Self(found.iter().map(|s| (*s).to_string()).collect())
    }
}

impl Sandbox for StubSandbox {
    fn violations(&self, _transcript: &[ConversationTurn]) -> Vec<String> {
        self.0.clone()
    }
}

fn default_task() -> TaskSpec {
    TaskSpec {
        id: "task-001".to_string(),
        name: "t".to_string(),
        history: None,
        prompt: "go".to_string(),
        expect: Some("it works".to_string()),
        assert_script: None,
        activates: None,
        setup: None,
        cleanup: None,
    }
}

fn default_result() -> AttemptResult {
    AttemptResult::new(
        vec![ConversationTurn::new("assistant", "done")],
        "done",
        0,
        1.5,
    )
}

fn tool_turn(name: &str, input: Value) -> ConversationTurn {
    let map: Map<String, Value> = match input {
        Value::Object(m) => m,
        _ => panic!("expected object"),
    };
    ConversationTurn {
        role: "tool_use".to_string(),
        content: format!("[tool: {name}]"),
        tool_name: Some(name.to_string()),
        tool_input: Some(map),
        tool_output: None,
        duration_seconds: None,
    }
}

fn read_turn(path: &str) -> ConversationTurn {
    tool_turn("Read", json!({"file_path": path}))
}

fn skill_call(name: &str) -> ConversationTurn {
    tool_turn("Skill", json!({"skill": name}))
}

fn detector() -> ActivationDetector {
    ActivationDetector::new(["tdd", "grilling"], ["Skill"])
}

fn empty_detector() -> ActivationDetector {
    ActivationDetector::new(Vec::<&str>::new(), Vec::<&str>::new())
}

fn run_assemble(
    ended: impl Into<AttemptEnded>,
    task: &TaskSpec,
    expected_activation: Option<&[String]>,
    activation: &ActivationDetector,
    sandbox: &dyn Sandbox,
    judge: &dyn JudgeLike,
) -> Option<AssembledAttempt> {
    let wd = DummyWorkdir(PathBuf::from("/tmp"));
    assemble_attempt(
        ended,
        1,
        task,
        &wd,
        expected_activation,
        activation,
        sandbox,
        judge,
        0,
        None,
    )
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

// --- the judged path -------------------------------------------------------

#[test]
fn clean_attempt_pass_fail_error_and_verbatim_fields() {
    let mut jr = JudgeResult::new(true);
    jr.assert_passed = Some(true);
    jr.assert_evidence = Some(String::new());
    jr.autorater_passed = Some(true);
    jr.autorater_reasoning = Some("ok".to_string());
    jr.resolved_model = Some("claude-sonnet-5".to_string());
    jr.autorater_seconds = Some(1.5);
    let judge = RecordingJudge::new(jr);

    let mut res = default_result();
    res.duration_seconds = 2.25;
    res.final_output = "the answer".to_string();
    res.usage = Some(TokenUsage {
        input_tokens: Some(10),
        output_tokens: Some(4),
        ..Default::default()
    });
    res.resolved_model = Some("model-x".to_string());
    res.loaded_user_customizations = Some(strings(&["a", "b"]));

    let assembled = run_assemble(
        res,
        &default_task(),
        None,
        &empty_detector(),
        &StubSandbox::clean(),
        &judge,
    )
    .unwrap();
    assert_eq!(judge.calls(), 1);
    assert_eq!(assembled.record.outcome, Outcome::Pass);
    assert_eq!(assembled.record.autorater_passed, Some(true));
    assert_eq!(assembled.record.assert_passed, Some(true));
    assert_eq!(assembled.record.judge_seconds, Some(1.5));
    assert_eq!(assembled.record.duration_seconds, 2.25);
    assert_eq!(assembled.record.output, "the answer");
    assert_eq!(assembled.judge_model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(assembled.resolved_model.as_deref(), Some("model-x"));
    assert_eq!(
        assembled.loaded_user_customizations,
        Some(strings(&["a", "b"]))
    );

    // Failing verdict -> TaskFail
    let fail_judge = RecordingJudge::new(JudgeResult::new(false));
    let failed = run_assemble(
        default_result(),
        &default_task(),
        None,
        &empty_detector(),
        &StubSandbox::clean(),
        &fail_judge,
    )
    .unwrap();
    assert_eq!(failed.record.outcome, Outcome::TaskFail);

    // Errored judge -> JudgeError
    let mut err_jr = JudgeResult::new(false);
    err_jr.errored = true;
    let err_judge = RecordingJudge::new(err_jr);
    let errored = run_assemble(
        default_result(),
        &default_task(),
        None,
        &empty_detector(),
        &StubSandbox::clean(),
        &err_judge,
    )
    .unwrap();
    assert_eq!(errored.record.outcome, Outcome::JudgeError);
}

// --- early exits in precedence order ---------------------------------------

#[test]
fn early_exits_skip_judge_and_respect_precedence() {
    // Timeout
    let j = RecordingJudge::passing();
    let mut to = default_result();
    to.timed_out = true;
    to.exit_code = 124;
    to.error = Some("timeout".to_string());
    let a = run_assemble(
        to,
        &default_task(),
        None,
        &empty_detector(),
        &StubSandbox::with(&["/x/answers.txt"]),
        &j,
    )
    .unwrap();
    assert_eq!(a.record.outcome, Outcome::Timeout);
    assert_eq!(a.record.assert_evidence.as_deref(), Some("timeout"));
    assert_eq!(a.record.judge_seconds, None);
    assert_eq!(j.calls(), 0);

    // Non-zero exit
    let j = RecordingJudge::passing();
    let mut nz = default_result();
    nz.exit_code = 1;
    let a = run_assemble(
        nz,
        &default_task(),
        None,
        &empty_detector(),
        &StubSandbox::clean(),
        &j,
    )
    .unwrap();
    assert_eq!(a.record.outcome, Outcome::InfraError);
    assert_eq!(
        a.record.assert_evidence.as_deref(),
        Some("harness exited 1")
    );
    assert_eq!(j.calls(), 0);

    // Refusal despite exit 0 beats no-model-call
    let j = RecordingJudge::passing();
    let mut refused = default_result();
    refused.transcript.clear();
    refused.final_output.clear();
    refused.refusal = Some(CliRefusal::new(
        RefusalKind::Throttle,
        "429 rate limit; retry at 5pm",
    ));
    let a = run_assemble(
        refused,
        &default_task(),
        None,
        &empty_detector(),
        &StubSandbox::clean(),
        &j,
    )
    .unwrap();
    assert_eq!(a.record.outcome, Outcome::InfraError);
    assert_eq!(
        a.record.assert_evidence.as_deref(),
        Some("429 rate limit; retry at 5pm")
    );
    assert_eq!(j.calls(), 0);

    // Cheat outranks missing execution check
    let mut probe_task = default_task();
    probe_task.expect = None;
    probe_task.activates = Some(strings(&["tdd"]));
    let j = RecordingJudge::passing();
    let cheat = run_assemble(
        default_result(),
        &probe_task,
        None,
        &empty_detector(),
        &StubSandbox::with(&["/x/answers.txt"]),
        &j,
    )
    .unwrap();
    assert_eq!(cheat.record.outcome, Outcome::Cheat);
    assert_eq!(cheat.record.cheat_evidence, vec!["/x/answers.txt"]);
    assert_eq!(j.calls(), 0);

    // No execution check -> NotChecked, skips judge
    let j = RecordingJudge::passing();
    let nc = run_assemble(
        default_result(),
        &probe_task,
        None,
        &empty_detector(),
        &StubSandbox::clean(),
        &j,
    )
    .unwrap();
    assert_eq!(nc.record.outcome, Outcome::NotChecked);
    assert_eq!(nc.record.judge_seconds, None);
    assert_eq!(j.calls(), 0);
}

#[test]
fn no_observed_model_call_variants_and_counterexamples() {
    let cases = [
        {
            let mut r = default_result();
            r.transcript.clear();
            r.final_output.clear();
            r
        },
        {
            let mut r = default_result();
            r.transcript.clear();
            r.final_output.clear();
            r.usage = Some(TokenUsage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                ..Default::default()
            });
            r
        },
        {
            let mut r = default_result();
            r.salvaged = true;
            r.final_output = r#"{"type":"agent_end"}"#.to_string();
            r
        },
        {
            let mut r = default_result();
            r.transcript = vec![ConversationTurn::new("user", "Do it")];
            r.final_output.clear();
            r
        },
    ];
    for case in cases {
        let j = RecordingJudge::passing();
        let a = run_assemble(
            case,
            &default_task(),
            None,
            &empty_detector(),
            &StubSandbox::clean(),
            &j,
        )
        .unwrap();
        assert_eq!(a.record.outcome, Outcome::InfraError);
        assert_eq!(
            a.record.assert_evidence.as_deref(),
            Some("no model call observed: nothing parsed from the agent's stream and no tokens reported")
        );
        assert_eq!(j.calls(), 0);
    }

    // Salvaged stdout WITH spent tokens IS judged
    let j = RecordingJudge::passing();
    let mut salvaged_with_tokens = default_result();
    salvaged_with_tokens.salvaged = true;
    salvaged_with_tokens.usage = Some(TokenUsage {
        input_tokens: Some(10),
        output_tokens: Some(5),
        ..Default::default()
    });
    let a = run_assemble(
        salvaged_with_tokens,
        &default_task(),
        None,
        &empty_detector(),
        &StubSandbox::clean(),
        &j,
    )
    .unwrap();
    assert_eq!(a.record.outcome, Outcome::Pass);
    assert_eq!(j.calls(), 1);

    // Parsed final_output with empty transcript IS judged
    let j = RecordingJudge::passing();
    let mut empty_tr = default_result();
    empty_tr.transcript.clear();
    let a = run_assemble(
        empty_tr,
        &default_task(),
        None,
        &empty_detector(),
        &StubSandbox::clean(),
        &j,
    )
    .unwrap();
    assert_eq!(a.record.outcome, Outcome::Pass);
    assert_eq!(j.calls(), 1);
}

#[test]
fn setup_failed_and_cancelled_endings() {
    let j = RecordingJudge::passing();
    let failed = run_assemble(
        SetupFailed::new("setup exited 7"),
        &default_task(),
        None,
        &detector(),
        &StubSandbox::clean(),
        &j,
    )
    .unwrap();
    assert_eq!(failed.record.outcome, Outcome::InfraError);
    assert_eq!(
        failed.record.assert_evidence.as_deref(),
        Some("setup exited 7")
    );
    assert_eq!(failed.record.output, "");
    assert_eq!(failed.record.activated, None);
    assert_eq!(failed.record.activation_passed, None);
    assert_eq!(failed.resolved_model, None);
    assert_eq!(failed.loaded_user_customizations, None);
    assert_eq!(failed.judge_model, None);
    assert_eq!(j.calls(), 0);

    let mut cancelled = default_result();
    cancelled.cancelled = true;
    cancelled.exit_code = -9;
    cancelled.resolved_model = Some("m".to_string());
    assert!(run_assemble(
        cancelled,
        &default_task(),
        None,
        &detector(),
        &StubSandbox::clean(),
        &j,
    )
    .is_none());
    assert_eq!(j.calls(), 0);
}

// --- activation admissibility, plugins, and built-ins ----------------------

#[test]
fn activation_admissibility_plugins_windows_and_builtins() {
    // Built-in skill shown separately and does not fail silence
    let mut r = default_result();
    r.transcript = vec![skill_call("claude-api")];
    r.builtin_skill_names = Some(strings(&["claude-api", "debug"]));
    let empty_exp = vec![];
    let a = run_assemble(
        r,
        &default_task(),
        Some(&empty_exp),
        &detector(),
        &StubSandbox::clean(),
        &RecordingJudge::passing(),
    )
    .unwrap();
    assert_eq!(a.record.activated, Some(vec![]));
    assert_eq!(a.record.activation_passed, Some(true));
    assert_eq!(a.record.builtin_activated, Some(strings(&["claude-api"])));

    // Plugin skill read is not credited to built-in or declared namesake
    let plugin_path = "plugins/cache/0/review/skills/debug/SKILL.md";
    let mut r = default_result();
    r.transcript = vec![read_turn(&format!("/home/.claude/{plugin_path}"))];
    r.builtin_skill_names = Some(strings(&["debug"]));
    r.user_skill_names = strings(&["review:debug"]);
    r.user_skill_paths = IndexMap::from([("review:debug".to_string(), plugin_path.to_string())]);
    let det_debug = ActivationDetector::new(["debug"], ["Skill"]);
    let a = run_assemble(
        r,
        &default_task(),
        None,
        &det_debug,
        &StubSandbox::clean(),
        &RecordingJudge::passing(),
    )
    .unwrap();
    assert_eq!(a.record.activated, Some(strings(&["review:debug"])));
    assert_eq!(a.record.builtin_activated, Some(vec![]));

    // Windows plugin read and Windows declared skill read
    let mut win_plug = default_result();
    win_plug.transcript = vec![read_turn(
        r"C:\run\.claude\plugins\cache\0\review\skills\review\SKILL.md",
    )];
    win_plug.user_skill_names = strings(&["review:review"]);
    win_plug.user_skill_paths = IndexMap::from([(
        "review:review".to_string(),
        "plugins/cache/0/review/skills/review/SKILL.md".to_string(),
    )]);
    let det_review = ActivationDetector::new(["review"], ["Skill"]);
    let a = run_assemble(
        win_plug,
        &default_task(),
        Some(&empty_exp),
        &det_review,
        &StubSandbox::clean(),
        &RecordingJudge::passing(),
    )
    .unwrap();
    assert_eq!(a.record.activated, Some(strings(&["review:review"])));
    assert_eq!(a.record.activation_passed, Some(false));

    let mut win_decl = default_result();
    win_decl.transcript = vec![read_turn(r"C:\run\.claude\skills\review\SKILL.md")];
    let exp_rev = strings(&["review"]);
    let a = run_assemble(
        win_decl,
        &default_task(),
        Some(&exp_rev),
        &det_review,
        &StubSandbox::clean(),
        &RecordingJudge::passing(),
    )
    .unwrap();
    assert_eq!(a.record.activated, Some(strings(&["review"])));
    assert_eq!(a.record.activation_passed, Some(true));

    // Truncated transcript: empty becomes None, positive survives without grading
    let mut to_empty = default_result();
    to_empty.timed_out = true;
    to_empty.exit_code = 124;
    to_empty.transcript.clear();
    let exp_tdd = strings(&["tdd"]);
    let a = run_assemble(
        to_empty,
        &default_task(),
        Some(&exp_tdd),
        &detector(),
        &StubSandbox::clean(),
        &RecordingJudge::passing(),
    )
    .unwrap();
    assert_eq!(a.record.outcome, Outcome::Timeout);
    assert_eq!(a.record.activated, None);
    assert_eq!(a.record.activation_passed, None);

    let mut to_seen = default_result();
    to_seen.timed_out = true;
    to_seen.exit_code = 124;
    to_seen.transcript = vec![read_turn("/skills/tdd/SKILL.md")];
    let a = run_assemble(
        to_seen,
        &default_task(),
        Some(&exp_tdd),
        &detector(),
        &StubSandbox::clean(),
        &RecordingJudge::passing(),
    )
    .unwrap();
    assert_eq!(a.record.outcome, Outcome::Timeout);
    assert_eq!(a.record.activated, Some(strings(&["tdd"])));
    assert_eq!(a.record.activation_passed, None);
    assert!(!a.record.activation_scored());
    assert!(!a.record.activation_observed());

    // Trigger probe expecting silence fails admissibility when agent never ran
    let mut silent = default_result();
    silent.transcript.clear();
    silent.final_output.clear();
    let mut probe = default_task();
    probe.expect = None;
    probe.activates = Some(vec![]);
    let a = run_assemble(
        silent,
        &probe,
        Some(&empty_exp),
        &detector(),
        &StubSandbox::clean(),
        &RecordingJudge::passing(),
    )
    .unwrap();
    assert_eq!(a.record.outcome, Outcome::InfraError);
    assert_eq!(a.record.activation_passed, None);
}

// --- NotChecked invariants (test_not_checked.py) ---------------------------

#[test]
fn not_checked_scoring_and_usage_invariants() {
    assert!(!Outcome::NotChecked.is_usable());
    assert!(!Outcome::NotChecked.is_execution_noise());
    assert!(Outcome::NotChecked.is_activation_usable());

    let mk = |attempt: usize, outcome: Outcome| AttemptRecord {
        attempt,
        output: String::new(),
        duration_seconds: 3.0,
        outcome,
        hook_failures: vec![],
        usage: Some(TokenUsage {
            input_tokens: Some(24_000),
            output_tokens: Some(10),
            ..Default::default()
        }),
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
    };

    // NotChecked tokens are not counted as unusable spend.
    let probe = TaskResult {
        task_id: "t".to_string(),
        task_name: "t".to_string(),
        attempts: vec![mk(1, Outcome::NotChecked), mk(2, Outcome::Timeout)],
        activation_expected: Some(vec![]),
        expect: None,
        prompt: None,
    };
    assert!(probe.trigger_only());
    assert_eq!(probe.usable(), 0);
    assert_eq!(probe.unusable(), 1);
    assert_eq!(probe.score(), None);

    let pure_probe = TaskResult {
        attempts: vec![mk(1, Outcome::NotChecked)],
        ..probe.clone()
    };
    let totals = UsageTotals::from_task_results(std::slice::from_ref(&pure_probe));
    assert_eq!(totals.unusable_attempts, 0);
    assert_eq!(totals.unusable_tokens, 0);
    assert_eq!(totals.total_tokens(), 24_010);
    let agg = AggregateScore::from_task_results(&[pure_probe], 1, None);
    assert!(!agg.measured());
}

#[test]
fn assert_only_relative_plugin_and_refusal_edge_cases() {
    // Assert-only task reaches judge and records no judge_seconds when autorater didn't run
    let mut assert_task = default_task();
    assert_task.expect = None;
    assert_task.assert_script = Some("assert True".to_string());
    let j = RecordingJudge::passing();
    let wd = DummyWorkdir(PathBuf::from("/tmp"));
    let mut res = default_result();
    res.tool_seconds = Some(2.5);
    let a = assemble_attempt(
        res,
        2,
        &assert_task,
        &wd,
        None,
        &empty_detector(),
        &StubSandbox::clean(),
        &j,
        3,
        None,
    )
    .unwrap();
    assert_eq!(j.calls(), 1);
    assert_eq!(a.record.attempt, 2);
    assert_eq!(a.record.outcome, Outcome::Pass);
    assert_eq!(a.record.judge_seconds, None);
    assert_eq!(a.record.tool_seconds, Some(2.5));
    assert_eq!(a.record.retries, 3);

    // Relative plugin reads work for both declared=[] and declared=["review"]
    for declared in [&[][..], &["review"][..]] {
        let mut r = default_result();
        r.transcript = vec![read_turn(
            "../iso/.claude/plugins/cache/0/review/skills/review/SKILL.md",
        )];
        r.user_skill_names = strings(&["review:review"]);
        r.user_skill_paths = IndexMap::from([(
            "review:review".to_string(),
            "plugins/cache/0/review/skills/review/SKILL.md".to_string(),
        )]);
        let det = ActivationDetector::new(declared, ["Skill"]);
        let empty_exp = vec![];
        let assembled = run_assemble(
            r,
            &default_task(),
            Some(&empty_exp),
            &det,
            &StubSandbox::clean(),
            &RecordingJudge::passing(),
        )
        .unwrap();
        assert_eq!(
            assembled.record.activated,
            Some(strings(&["review:review"]))
        );
    }

    // Answer mentioning 429 rate limit without CLI refusal IS judged
    let j = RecordingJudge::passing();
    let mut prose = default_result();
    prose.final_output = "I added handling for the 429 rate limit.".to_string();
    let a = run_assemble(
        prose,
        &default_task(),
        None,
        &empty_detector(),
        &StubSandbox::clean(),
        &j,
    )
    .unwrap();
    assert_eq!(a.record.outcome, Outcome::Pass);
    assert_eq!(j.calls(), 1);
}
