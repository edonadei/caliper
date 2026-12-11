use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

use caliper_core::{
    AttemptResult, CliRefusal, ConversationTurn, JudgeResult, Outcome, PlantedTurn, RefusalKind,
    StepResult, TaskSpec, TokenUsage,
};
use caliper_domain::{
    assemble_attempt, is_activation_admissible, is_valid_split_sets, outcome_state_name,
    output_hides_held_out, permits_failure_inspection, reaches_judge, step_hillclimb, step_process,
    verdict_exit_edge, verdict_outcome, ActivationDetector, AttemptEnded, AttemptWorkdirLike, Edge,
    HillclimbEvent, HillclimbState, JudgeLike, JudgeVerdict, ProcessEvent, Sandbox, SetupFailed,
    SplitPartition, TrackedProcessModel, TrackedProcessState, VerdictFacts, VerdictResolution,
    HILLCLIMB_EDGES, HILLCLIMB_MIN_TASKS, PROCESS_EDGES, VERDICT_EDGES,
};
use proptest::prelude::*;
use regex::Regex;
use serde_json::{json, Map, Value};

const SKILL: &str = "my-skill";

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

struct StubSandbox(Vec<String>);

impl Sandbox for StubSandbox {
    fn violations(&self, _transcript: &[ConversationTurn]) -> Vec<String> {
        self.0.clone()
    }
}

struct CountingJudge {
    result: JudgeResult,
    calls: AtomicUsize,
}

impl CountingJudge {
    fn new(verdict: JudgeVerdict) -> Self {
        let mut res = JudgeResult::new(verdict == JudgeVerdict::Pass);
        res.errored = verdict == JudgeVerdict::JudgeError;
        res.autorater_seconds = Some(0.5);
        Self {
            result: res,
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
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
        self.result.clone()
    }
}

fn harness_result(facts: VerdictFacts, loaded: bool) -> AttemptEnded {
    if facts.setup_failed {
        return AttemptEnded::SetupFailed(SetupFailed::new("setup exited 7"));
    }
    let mut transcript = vec![ConversationTurn::new("assistant", "done")];
    if loaded {
        let map: Map<String, Value> = match json!({"skill": SKILL}) {
            Value::Object(m) => m,
            _ => unreachable!(),
        };
        transcript.insert(
            0,
            ConversationTurn {
                role: "tool_use".to_string(),
                content: "[tool: Skill]".to_string(),
                tool_name: Some("Skill".to_string()),
                tool_input: Some(map),
                tool_output: None,
                duration_seconds: None,
            },
        );
    }
    let silent = facts.no_model_call;
    let mut res = AttemptResult::new(
        if silent { vec![] } else { transcript },
        if silent { "" } else { "done" },
        if facts.exit_nonzero { 1 } else { 0 },
        1.0,
    );
    res.timed_out = facts.timed_out;
    res.usage = if silent {
        None
    } else {
        Some(TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(2),
            ..Default::default()
        })
    };
    res.cancelled = facts.cancelled;
    res.refusal = facts
        .refused
        .then(|| CliRefusal::new(RefusalKind::Throttle, "rate limited"));
    AttemptEnded::Ran(res)
}

fn check_verdict_invariant(facts: VerdictFacts, verdict: JudgeVerdict, loaded: bool) {
    let judge = CountingJudge::new(verdict);
    let task = TaskSpec {
        id: "task-001".to_string(),
        name: "t".to_string(),
        history: None,
        prompt: "go".to_string(),
        expect: (!facts.unchecked).then(|| "it works".to_string()),
        assert_script: None,
        activates: Some(vec![SKILL.to_string()]),
        setup: None,
        cleanup: None,
    };
    let expected_act = [SKILL.to_string()];
    static DETECTOR: OnceLock<ActivationDetector> = OnceLock::new();
    let detector = DETECTOR.get_or_init(|| ActivationDetector::new([SKILL], ["Skill"]));
    let sandbox = StubSandbox(if facts.forbidden_read {
        vec!["/secret".to_string()]
    } else {
        vec![]
    });
    let wd = DummyWorkdir(PathBuf::from("/tmp"));

    let assembled = assemble_attempt(
        harness_result(facts, loaded),
        1,
        &task,
        &wd,
        Some(&expected_act),
        detector,
        &sandbox,
        &judge,
        0,
        None,
    );

    let expected = verdict_outcome(facts, verdict);
    let judged = reaches_judge(facts);
    let exit_edge = verdict_exit_edge(facts, verdict);
    assert!(
        VERDICT_EDGES.contains(&exit_edge),
        "exit edge {exit_edge:?} not in VERDICT_EDGES"
    );
    assert_eq!(exit_edge.1, expected.as_chart_name());
    assert_eq!(judge.calls(), usize::from(judged));

    match expected {
        VerdictResolution::Discarded => {
            assert!(assembled.is_none());
        }
        VerdictResolution::Recorded(exp_outcome) => {
            let record = assembled.expect("expected record").record;
            assert_eq!(record.outcome, exp_outcome);
            assert_eq!(outcome_state_name(record.outcome), expected.as_chart_name());
            assert_eq!(record.judge_seconds.is_some(), judged);

            if facts.setup_failed {
                assert_eq!(record.activated, None);
                assert_eq!(record.activation_passed, None);
            } else if !is_activation_admissible(facts) {
                let saw_load = loaded && !facts.no_model_call;
                assert_eq!(
                    record.activated,
                    if saw_load {
                        Some(vec![SKILL.to_string()])
                    } else {
                        None
                    }
                );
                assert_eq!(record.activation_passed, None);
            } else {
                assert_eq!(
                    record.activated,
                    Some(if loaded {
                        vec![SKILL.to_string()]
                    } else {
                        vec![]
                    })
                );
                assert_eq!(record.activation_passed, Some(loaded));
            }
        }
    }
}

/// Exhaustively check all 2^8 * 3 * 2 = 1536 combinations of `(VerdictFacts, JudgeVerdict, loaded)`.
#[test]
fn exhaustive_attempt_verdict_matches_assemble_attempt() {
    for mask in 0u16..256 {
        let facts = VerdictFacts {
            setup_failed: (mask & (1 << 0)) != 0,
            cancelled: (mask & (1 << 1)) != 0,
            timed_out: (mask & (1 << 2)) != 0,
            exit_nonzero: (mask & (1 << 3)) != 0,
            refused: (mask & (1 << 4)) != 0,
            no_model_call: (mask & (1 << 5)) != 0,
            forbidden_read: (mask & (1 << 6)) != 0,
            unchecked: (mask & (1 << 7)) != 0,
        };
        for verdict in [
            JudgeVerdict::Pass,
            JudgeVerdict::TaskFail,
            JudgeVerdict::JudgeError,
        ] {
            for loaded in [false, true] {
                check_verdict_invariant(facts, verdict, loaded);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum VerdictAction {
    Happen(u8),
    Judge(JudgeVerdict),
    SkillLoads,
}

fn verdict_action_strategy() -> impl Strategy<Value = VerdictAction> {
    prop_oneof![
        (0u8..8u8).prop_map(VerdictAction::Happen),
        Just(VerdictAction::Judge(JudgeVerdict::Pass)),
        Just(VerdictAction::Judge(JudgeVerdict::TaskFail)),
        Just(VerdictAction::Judge(JudgeVerdict::JudgeError)),
        Just(VerdictAction::SkillLoads),
    ]
}

#[derive(Debug, Clone, Copy)]
enum ProcessAction {
    ExitOwn,
    Kill,
    LeaveTrack,
}

fn process_action_strategy() -> impl Strategy<Value = ProcessAction> {
    prop_oneof![
        Just(ProcessAction::ExitOwn),
        Just(ProcessAction::Kill),
        Just(ProcessAction::LeaveTrack),
    ]
}

proptest! {
    /// Stateful AttemptVerdictMachine matching `tests/test_state_machines.py`.
    #[test]
    fn attempt_verdict_machine_sequences(
        actions in prop::collection::vec(verdict_action_strategy(), 1..=16)
    ) {
        let mut facts = VerdictFacts::default();
        let mut verdict = JudgeVerdict::Pass;
        let mut loaded = false;

        for action in actions {
            match action {
                VerdictAction::Happen(0) => facts.setup_failed = true,
                VerdictAction::Happen(1) => facts.cancelled = true,
                VerdictAction::Happen(2) => facts.timed_out = true,
                VerdictAction::Happen(3) => facts.exit_nonzero = true,
                VerdictAction::Happen(4) => facts.refused = true,
                VerdictAction::Happen(5) => facts.no_model_call = true,
                VerdictAction::Happen(6) => facts.forbidden_read = true,
                VerdictAction::Happen(_) => facts.unchecked = true,
                VerdictAction::Judge(v) => verdict = v,
                VerdictAction::SkillLoads => loaded = true,
            }
            check_verdict_invariant(facts, verdict, loaded);
        }
    }

    /// Stateful TrackedProcessModel invariants matching `TestTrackedProcess`.
    #[test]
    fn tracked_process_model_invariants(
        stop_requested in any::<bool>(),
        is_cleanup in any::<bool>(),
        tagged in any::<bool>(),
        actions in prop::collection::vec(process_action_strategy(), 0..=16),
    ) {
        let mut model = TrackedProcessModel::spawn(stop_requested, is_cleanup, tagged);
        let init_edge: Edge = ("[*]", model.state.as_chart_name());
        prop_assert!(PROCESS_EDGES.contains(&init_edge));
        if stop_requested && !is_cleanup {
            prop_assert_eq!(model.state, TrackedProcessState::Killed);
            prop_assert!(!model.tool_alive);
        } else {
            prop_assert_eq!(model.state, TrackedProcessState::Live);
            prop_assert!(model.tool_alive);
        }

        let mut ever_finished = false;
        let mut ever_killed = model.was_killed();
        for action in actions {
            match action {
                ProcessAction::ExitOwn => {
                    if let Some(edge) = model.exit_own() {
                        prop_assert!(PROCESS_EDGES.contains(&edge));
                        ever_finished = true;
                    }
                }
                ProcessAction::Kill => {
                    if let Some(edge) = model.kill() {
                        prop_assert!(PROCESS_EDGES.contains(&edge));
                        if model.was_killed() {
                            ever_killed = true;
                        }
                    }
                }
                ProcessAction::LeaveTrack => {
                    let prev_killed = model.was_killed();
                    model.leave_track();
                    prop_assert_eq!(model.was_killed(), prev_killed);
                }
            }
            if ever_finished {
                prop_assert_eq!(model.state, TrackedProcessState::Finished);
                prop_assert!(!model.was_killed());
            }
            if ever_killed {
                prop_assert_eq!(model.state, TrackedProcessState::Killed);
                prop_assert!(!model.tool_alive);
            }
        }
    }
}

#[test]
fn tracked_process_step_function_matches_chart_edges() {
    assert_eq!(
        step_process(
            TrackedProcessState::Init,
            ProcessEvent::Spawn {
                stop_requested: false,
                is_cleanup: false,
            }
        ),
        Some(TrackedProcessState::Live)
    );
    assert_eq!(
        step_process(
            TrackedProcessState::Init,
            ProcessEvent::Spawn {
                stop_requested: true,
                is_cleanup: false,
            }
        ),
        Some(TrackedProcessState::Killed)
    );
    assert_eq!(
        step_process(
            TrackedProcessState::Init,
            ProcessEvent::Spawn {
                stop_requested: true,
                is_cleanup: true,
            }
        ),
        Some(TrackedProcessState::Live)
    );
    assert_eq!(
        step_process(TrackedProcessState::Live, ProcessEvent::ExitOwn),
        Some(TrackedProcessState::Finished)
    );
    assert_eq!(
        step_process(TrackedProcessState::Live, ProcessEvent::Kill),
        Some(TrackedProcessState::Killed)
    );
    assert_eq!(
        step_process(TrackedProcessState::Finished, ProcessEvent::Kill),
        Some(TrackedProcessState::Finished)
    );
    assert_eq!(
        step_process(TrackedProcessState::Killed, ProcessEvent::ExitOwn),
        None
    );
}

#[test]
fn hillclimb_state_machine_and_non_interference() {
    // Refused below 8 measured tasks
    let t_low = step_hillclimb(
        HillclimbState::Unsplit,
        HillclimbEvent::Split {
            measured_tasks: HILLCLIMB_MIN_TASKS - 1,
        },
    )
    .unwrap();
    assert_eq!(t_low.next, HillclimbState::Unsplit);
    assert!(!t_low.accepted);

    // Accepted at >= 8 measured tasks
    let t_ok = step_hillclimb(
        HillclimbState::Unsplit,
        HillclimbEvent::Split {
            measured_tasks: HILLCLIMB_MIN_TASKS,
        },
    )
    .unwrap();
    assert_eq!(t_ok.next, HillclimbState::Split);
    assert!(t_ok.accepted);

    // Second split refused, stays Split
    let t_again = step_hillclimb(
        HillclimbState::Split,
        HillclimbEvent::Split { measured_tasks: 12 },
    )
    .unwrap();
    assert_eq!(t_again.next, HillclimbState::Split);
    assert!(!t_again.accepted);

    // Rerun, Failures, Scores accepted in Split, disallowed in Unsplit
    for ev in [
        HillclimbEvent::Rerun,
        HillclimbEvent::Failures,
        HillclimbEvent::Scores,
    ] {
        assert_eq!(step_hillclimb(HillclimbState::Unsplit, ev), None);
        let tr = step_hillclimb(HillclimbState::Split, ev).unwrap();
        assert_eq!(tr.next, HillclimbState::Split);
        assert!(tr.accepted);
    }

    // Bitmask partition & non-interference
    let part = SplitPartition {
        train_mask: 0b0000_0000_1111_1100,
        held_out_mask: 0b0000_0011_0000_0011,
    };
    let measured = part.train_mask | part.held_out_mask;
    assert!(part.is_valid(measured));
    assert!(part.permits_task_inspection(2));
    assert!(!part.permits_task_inspection(0));
    assert!(part.is_non_interfering(part.train_mask));
    assert!(!part.is_non_interfering(part.train_mask | 1));

    // Set-level helpers
    let train: BTreeSet<String> = (0..6).map(|i| format!("t-{i}")).collect();
    let held_out: BTreeSet<String> = (6..8).map(|i| format!("t-{i}")).collect();
    let measured_set: BTreeSet<String> = train.union(&held_out).cloned().collect();
    assert!(is_valid_split_sets(&train, &held_out, &measured_set));
    assert!(permits_failure_inspection(&train, "t-0"));
    assert!(!permits_failure_inspection(&train, "t-6"));
    let ho_names: Vec<String> = held_out.iter().cloned().collect();
    let ho_markers: Vec<String> = held_out
        .iter()
        .map(|n| format!("<<only-in-{n}>>"))
        .collect();
    assert!(output_hides_held_out(
        "train failures for t-0 and t-1",
        &ho_names,
        &ho_markers
    ));
    assert!(!output_hides_held_out(
        "leaked <<only-in-t-6>>",
        &ho_names,
        &ho_markers
    ));
}

#[test]
fn verdict_chart_reaches_every_outcome_and_discarded() {
    let mut reached: BTreeSet<&str> = BTreeSet::new();
    for mask in 0u16..256 {
        let facts = VerdictFacts {
            setup_failed: (mask & (1 << 0)) != 0,
            cancelled: (mask & (1 << 1)) != 0,
            timed_out: (mask & (1 << 2)) != 0,
            exit_nonzero: (mask & (1 << 3)) != 0,
            refused: (mask & (1 << 4)) != 0,
            no_model_call: (mask & (1 << 5)) != 0,
            forbidden_read: (mask & (1 << 6)) != 0,
            unchecked: (mask & (1 << 7)) != 0,
        };
        for verdict in [
            JudgeVerdict::Pass,
            JudgeVerdict::TaskFail,
            JudgeVerdict::JudgeError,
        ] {
            reached.insert(verdict_outcome(facts, verdict).as_chart_name());
        }
    }
    let mut expected: BTreeSet<&str> = Outcome::ALL.into_iter().map(outcome_state_name).collect();
    expected.insert("Discarded");
    assert_eq!(reached, expected);
}

#[test]
fn exported_edge_tables_match_docs_statecharts_md() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let text = fs::read_to_string(root.join("docs").join("statecharts.md"))
        .expect("read docs/statecharts.md");

    let block_re = Regex::new(r"(?s)```mermaid\r?\n(.*?)```").unwrap();
    let edge_re = Regex::new(r"(?m)^\s*(\[\*\]|\w+)\s*-->\s*(\[\*\]|\w+)").unwrap();

    let charts: Vec<BTreeSet<(String, String)>> = block_re
        .captures_iter(&text)
        .map(|cap| {
            let block = &cap[1];
            edge_re
                .captures_iter(block)
                .map(|m| (m[1].to_string(), m[2].to_string()))
                .collect()
        })
        .collect();
    assert_eq!(
        charts.len(),
        3,
        "expected 3 mermaid charts in statecharts.md"
    );

    let to_set = |edges: &[Edge]| -> BTreeSet<(String, String)> {
        edges
            .iter()
            .map(|&(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };

    assert_eq!(charts[0], to_set(VERDICT_EDGES));
    assert_eq!(charts[1], to_set(PROCESS_EDGES));
    assert_eq!(charts[2], to_set(HILLCLIMB_EDGES));
}

#[test]
fn hillclimb_bitmask_model_and_partition_invariants() {
    use caliper_domain::state_machine::{HillclimbModel, SplitPartition};

    assert_eq!(TrackedProcessState::Init.as_chart_name(), "[*]");
    assert_eq!(HillclimbState::Unsplit.as_chart_name(), "Unsplit");
    assert_eq!(HillclimbState::Split.as_chart_name(), "Split");

    assert_eq!(SplitPartition::held_out_target(0), 0);
    assert_eq!(SplitPartition::held_out_target(1), 0);
    assert_eq!(SplitPartition::held_out_target(9), 3);

    // Invalid partitions rejected: <8 tasks, out-of-mask bits, wrong count.
    assert!(SplitPartition::try_from_masks(0b111_1111, 0b11).is_none());
    let nine_mask: u64 = (1u64 << 9) - 1;
    assert!(SplitPartition::try_from_masks(nine_mask, 1u64 << 10).is_none());
    assert!(SplitPartition::try_from_masks(nine_mask, 0b11).is_none());

    let held_out = 0b111u64;
    let part = SplitPartition::try_from_masks(nine_mask, held_out).unwrap();
    assert!(part.is_valid(nine_mask));
    assert!(!part.permits_task_inspection(0));
    assert!(part.permits_task_inspection(3));
    assert!(part.is_non_interfering(part.train_mask));
    assert!(!part.is_non_interfering(held_out));

    let mut model = HillclimbModel::default();
    assert!(model.failures_exposed_mask(nine_mask).is_none());
    assert!(model.scores_exposed_mask().is_none());
    assert!(model.command(HillclimbEvent::Scores).is_none());
    assert!(model
        .command(HillclimbEvent::Split { measured_tasks: 9 })
        .is_none());

    // Refused small split and invalid candidate stay Unsplit.
    assert_eq!(
        model.try_split(0b1111, 0b1),
        (("Unsplit", "Unsplit"), false)
    );
    assert_eq!(
        model.try_split(nine_mask, 0b1),
        (("Unsplit", "Unsplit"), false)
    );

    // Valid split transitions Unsplit -> Split; subsequent split refused and frozen.
    assert_eq!(
        model.try_split(nine_mask, held_out),
        (("Unsplit", "Split"), true)
    );
    assert_eq!(
        model.try_split(nine_mask, 0b111000),
        (("Split", "Split"), false)
    );
    assert_eq!(model.partition, Some(part));
    assert_eq!(
        model.command(HillclimbEvent::Failures),
        Some((("Split", "Split"), true))
    );
    assert_eq!(
        model.failures_exposed_mask(nine_mask),
        Some(part.train_mask)
    );
    assert_eq!(model.scores_exposed_mask(), Some(0));
}
