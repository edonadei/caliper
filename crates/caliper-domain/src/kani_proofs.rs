//! Kani bounded model-checking proofs for `caliper-domain` invariants and state machines.

use caliper_core::{success_rate, CliRefusal, Outcome, RefusalKind};

use crate::activation::check_activation;
use crate::attempt::{apply_activation_admissibility, classify_pre_judge_outcome};
use crate::compare::compare_optional_scores;
use crate::retry::{invoke_through_throttles, FailFastStreak, RetryPolicy};
use crate::state_machine::{
    is_activation_admissible, outcome_state_name, reaches_judge, step_hillclimb, step_process,
    verdict_exit_edge, verdict_outcome, Edge, HillclimbEvent, HillclimbModel, HillclimbState,
    JudgeVerdict, ProcessEvent, SplitPartition, TrackedProcessModel, TrackedProcessState,
    VerdictFacts, VerdictResolution, HILLCLIMB_EDGES, HILLCLIMB_MIN_TASKS, PROCESS_EDGES,
    VERDICT_EDGES,
};

fn any_verdict_facts() -> VerdictFacts {
    VerdictFacts {
        setup_failed: kani::any(),
        cancelled: kani::any(),
        timed_out: kani::any(),
        exit_nonzero: kani::any(),
        refused: kani::any(),
        no_model_call: kani::any(),
        forbidden_read: kani::any(),
        unchecked: kani::any(),
    }
}

fn any_judge_verdict() -> JudgeVerdict {
    match kani::any::<u8>() % 3 {
        0 => JudgeVerdict::Pass,
        1 => JudgeVerdict::TaskFail,
        _ => JudgeVerdict::JudgeError,
    }
}

fn any_outcome() -> Outcome {
    match kani::any::<u8>() % 7 {
        0 => Outcome::Pass,
        1 => Outcome::TaskFail,
        2 => Outcome::JudgeError,
        3 => Outcome::InfraError,
        4 => Outcome::Timeout,
        5 => Outcome::Cheat,
        _ => Outcome::NotChecked,
    }
}

fn any_refusal_kind_opt() -> Option<RefusalKind> {
    match kani::any::<u8>() % 4 {
        0 => None,
        1 => Some(RefusalKind::Throttle),
        2 => Some(RefusalKind::SpendingCap),
        _ => Some(RefusalKind::Config),
    }
}

/// Loop-free byte equality for static statechart names (all <= 10 bytes) without libc `memcmp`.
const fn str_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let len = ab.len();
    if len != bb.len() || len > 10 {
        return false;
    }
    (len == 0 || ab[0] == bb[0])
        && (len <= 1 || ab[1] == bb[1])
        && (len <= 2 || ab[2] == bb[2])
        && (len <= 3 || ab[3] == bb[3])
        && (len <= 4 || ab[4] == bb[4])
        && (len <= 5 || ab[5] == bb[5])
        && (len <= 6 || ab[6] == bb[6])
        && (len <= 7 || ab[7] == bb[7])
        && (len <= 8 || ab[8] == bb[8])
        && (len <= 9 || ab[9] == bb[9])
}

const fn edge_eq(a: Edge, b: Edge) -> bool {
    str_eq(a.0, b.0) && str_eq(a.1, b.1)
}

const fn edge_in_verdict_edges(edge: Edge) -> bool {
    // Assert table size matches VERDICT_EDGES statically (16 edges).
    const _: () = {
        assert!(VERDICT_EDGES.len() == 16);
    };
    edge_eq(VERDICT_EDGES[0], edge)
        || edge_eq(VERDICT_EDGES[1], edge)
        || edge_eq(VERDICT_EDGES[2], edge)
        || edge_eq(VERDICT_EDGES[3], edge)
        || edge_eq(VERDICT_EDGES[4], edge)
        || edge_eq(VERDICT_EDGES[5], edge)
        || edge_eq(VERDICT_EDGES[6], edge)
        || edge_eq(VERDICT_EDGES[7], edge)
        || edge_eq(VERDICT_EDGES[8], edge)
        || edge_eq(VERDICT_EDGES[9], edge)
        || edge_eq(VERDICT_EDGES[10], edge)
        || edge_eq(VERDICT_EDGES[11], edge)
        || edge_eq(VERDICT_EDGES[12], edge)
        || edge_eq(VERDICT_EDGES[13], edge)
        || edge_eq(VERDICT_EDGES[14], edge)
        || edge_eq(VERDICT_EDGES[15], edge)
}

const fn edge_in_process_edges(edge: Edge) -> bool {
    const _: () = {
        assert!(PROCESS_EDGES.len() == 5);
    };
    edge_eq(PROCESS_EDGES[0], edge)
        || edge_eq(PROCESS_EDGES[1], edge)
        || edge_eq(PROCESS_EDGES[2], edge)
        || edge_eq(PROCESS_EDGES[3], edge)
        || edge_eq(PROCESS_EDGES[4], edge)
}

const fn edge_in_hillclimb_edges(edge: Edge) -> bool {
    const _: () = {
        assert!(HILLCLIMB_EDGES.len() == 4);
    };
    edge_eq(HILLCLIMB_EDGES[0], edge)
        || edge_eq(HILLCLIMB_EDGES[1], edge)
        || edge_eq(HILLCLIMB_EDGES[2], edge)
        || edge_eq(HILLCLIMB_EDGES[3], edge)
}

/// 1. Attempt verdict precedence, judge reachability, chart edge membership, and activation admissibility.
#[kani::proof]
#[kani::unwind(4)]
fn prove_verdict_precedence_and_admissibility() {
    let facts = any_verdict_facts();
    let judge = any_judge_verdict();
    let skill_loaded: bool = kani::any();
    let expected_asserted: bool = kani::any();

    let resolution = verdict_outcome(facts, judge);
    let edge = verdict_exit_edge(facts, judge);
    let judge_called = reaches_judge(facts);
    let admissible = is_activation_admissible(facts);

    // Every resolved exit edge must belong to VERDICT_EDGES and target the resolved state name.
    assert!(edge_in_verdict_edges(edge));
    assert!(str_eq(edge.1, resolution.as_chart_name()));

    // Exact precedence order matching docs/statecharts.md.
    if facts.setup_failed {
        assert_eq!(resolution, VerdictResolution::Recorded(Outcome::InfraError));
        assert!(edge_eq(edge, ("Setup", "InfraError")));
        assert!(!judge_called);
        assert!(!admissible);
    } else if facts.cancelled {
        assert_eq!(resolution, VerdictResolution::Discarded);
        assert!(edge_eq(edge, ("Agent", "Discarded")));
        assert!(!judge_called);
        assert!(!admissible);
    } else if facts.timed_out {
        assert_eq!(resolution, VerdictResolution::Recorded(Outcome::Timeout));
        assert!(edge_eq(edge, ("Agent", "Timeout")));
        assert!(!judge_called);
        assert!(!admissible);
    } else if facts.exit_nonzero || facts.refused || facts.no_model_call {
        assert_eq!(resolution, VerdictResolution::Recorded(Outcome::InfraError));
        assert!(edge_eq(edge, ("Agent", "InfraError")));
        assert!(!judge_called);
        assert!(!admissible);
    } else if facts.forbidden_read {
        assert_eq!(resolution, VerdictResolution::Recorded(Outcome::Cheat));
        assert!(edge_eq(edge, ("Sandbox", "Cheat")));
        assert!(!judge_called);
        assert!(admissible);
    } else if facts.unchecked {
        assert_eq!(resolution, VerdictResolution::Recorded(Outcome::NotChecked));
        assert!(edge_eq(edge, ("Sandbox", "NotChecked")));
        assert!(!judge_called);
        assert!(admissible);
    } else {
        let expected_outcome = judge.as_outcome();
        assert_eq!(resolution, VerdictResolution::Recorded(expected_outcome));
        assert!(edge_eq(
            edge,
            ("Judge", outcome_state_name(expected_outcome))
        ));
        assert!(judge_called);
        assert!(admissible);
    }

    // Paid judge is called iff no pre-judge, sandbox, or unchecked exit holds.
    assert_eq!(
        judge_called,
        !facts.setup_failed
            && !facts.cancelled
            && !facts.timed_out
            && !facts.exit_nonzero
            && !facts.refused
            && !facts.no_model_call
            && !facts.forbidden_read
            && !facts.unchecked
    );
    assert_eq!(judge_called, str_eq(edge.0, "Judge"));

    // Recorded outcome's activation usability aligns exactly with admissibility.
    if let VerdictResolution::Recorded(outcome) = resolution {
        assert_eq!(outcome.is_activation_usable(), admissible);
    }

    // Activation admissibility semantics (exercising attempt::apply_activation_admissibility).
    let expected_slice: [String; 1] = [String::from("s")];
    let expected = if expected_asserted {
        Some(expected_slice.as_slice())
    } else {
        None
    };

    if facts.setup_failed {
        // Setup failure never runs the agent or detector: no observation, no verdict.
        let (activated, act_passed) = apply_activation_admissibility(false, None, expected);
        assert!(activated.is_none());
        assert!(act_passed.is_none());
    } else if !facts.cancelled {
        // When no model call was observed, the transcript is empty so no skill could load.
        let saw_load = skill_loaded && !facts.no_model_call;
        let raw_observed = if saw_load {
            Some(vec![String::from("s")])
        } else {
            Some(Vec::new())
        };
        let (activated, act_passed) =
            apply_activation_admissibility(admissible, raw_observed, expected);

        if !admissible {
            // Inadmissible exits keep positive observations only (iff skill_loaded && !no_model_call)
            // and never produce an activation verdict.
            assert!(act_passed.is_none());
            if saw_load {
                assert_eq!(activated.as_deref().map(<[String]>::len), Some(1));
            } else {
                assert!(activated.is_none());
            }
        } else {
            // Admissible exits preserve exact observation and exact verdict (when asserted).
            assert_eq!(
                activated.as_deref().map(<[String]>::len),
                Some(usize::from(skill_loaded))
            );
            if expected_asserted {
                assert_eq!(act_passed, Some(skill_loaded));
            } else {
                assert!(act_passed.is_none());
            }
        }
    }
}

/// Companion proof linking `attempt::classify_pre_judge_outcome` directly to `VerdictFacts` precedence.
#[kani::proof]
fn prove_classify_pre_judge_precedence() {
    let timed_out: bool = kani::any();
    let exit_code: i32 = kani::any();
    let has_refusal: bool = kani::any();
    let salvaged: bool = kani::any();
    let has_final_output: bool = kani::any();
    let has_non_user_turn: bool = kani::any();
    let has_usage: bool = kani::any();
    let token_count: u64 = kani::any();
    let total_tokens = if has_usage { Some(token_count) } else { None };

    let parsed = !salvaged && (has_final_output || has_non_user_turn);
    let has_tokens = has_usage && token_count > 0;
    let no_model_call = !parsed && !has_tokens;

    let facts = VerdictFacts {
        timed_out,
        exit_nonzero: exit_code != 0,
        refused: has_refusal,
        no_model_call,
        ..VerdictFacts::default()
    };

    let pre = classify_pre_judge_outcome(
        timed_out,
        exit_code,
        has_refusal,
        salvaged,
        has_final_output,
        has_non_user_turn,
        total_tokens,
    );

    // Pre-judge passes iff activation is admissible for these facts.
    assert_eq!(pre.is_none(), is_activation_admissible(facts));

    // Exact precedence: Timeout > exit_nonzero > refusal > no_model_call > admissible (None).
    if timed_out {
        assert_eq!(pre, Some(Outcome::Timeout));
    } else if exit_code != 0 || has_refusal || no_model_call {
        assert_eq!(pre, Some(Outcome::InfraError));
    } else {
        assert!(pre.is_none());
    }
}

/// 2. Tracked agent process state machine over symbolic multi-step event sequences.
#[kani::proof]
#[kani::unwind(7)]
fn prove_tracked_process_state_machine() {
    // Part A: Exhaustive symbolic check of single-step transition table `step_process`.
    let state = match kani::any::<u8>() % 4 {
        0 => TrackedProcessState::Init,
        1 => TrackedProcessState::Live,
        2 => TrackedProcessState::Finished,
        _ => TrackedProcessState::Killed,
    };
    let event = match kani::any::<u8>() % 3 {
        0 => ProcessEvent::Spawn {
            stop_requested: kani::any(),
            is_cleanup: kani::any(),
        },
        1 => ProcessEvent::ExitOwn,
        _ => ProcessEvent::Kill,
    };
    if let Some(next) = step_process(state, event) {
        let edge: Edge = (state.as_chart_name(), next.as_chart_name());
        assert!(edge_in_process_edges(edge));
        if state == TrackedProcessState::Finished {
            assert_eq!(next, TrackedProcessState::Finished);
        }
        assert_ne!(state, TrackedProcessState::Killed);
    }

    // Part B: 5-step symbolic execution over spawn / exit / kill / stop_request / leave_track.
    let mut model: Option<TrackedProcessModel> = None;
    let mut stop_requested = false;
    let mut ever_finished = false;
    let mut ever_killed = false;
    let mut killed_while_reachable = false;

    for _ in 0..5 {
        let action = kani::any::<u8>() % 5;
        let mut emitted_edge: Option<Edge> = None;

        match action {
            // 0: Spawn (only if not yet spawned)
            0 => {
                if model.is_none() {
                    let is_cleanup: bool = kani::any();
                    let tagged: bool = kani::any();
                    let spawned = TrackedProcessModel::spawn(stop_requested, is_cleanup, tagged);
                    emitted_edge = Some(("[*]", spawned.state.as_chart_name()));
                    if stop_requested && !is_cleanup {
                        assert_eq!(spawned.state, TrackedProcessState::Killed);
                        assert!(spawned.was_killed());
                        assert!(!spawned.tool_alive);
                        ever_killed = true;
                        killed_while_reachable = true;
                    } else {
                        assert_eq!(spawned.state, TrackedProcessState::Live);
                        assert!(!spawned.was_killed());
                        assert!(spawned.tool_alive);
                    }
                    model = Some(spawned);
                }
            }
            // 1: ExitOwn
            1 => {
                if let Some(ref mut proc_model) = model {
                    if let Some(edge) = proc_model.exit_own() {
                        emitted_edge = Some(edge);
                        assert_eq!(proc_model.state, TrackedProcessState::Finished);
                        ever_finished = true;
                    }
                }
            }
            // 2: Kill (timeout or direct kill)
            2 => {
                if let Some(ref mut proc_model) = model {
                    let reachable = proc_model.tracked || proc_model.tagged;
                    let prev_state = proc_model.state;
                    if let Some(edge) = proc_model.kill() {
                        emitted_edge = Some(edge);
                        if prev_state == TrackedProcessState::Live {
                            assert_eq!(proc_model.state, TrackedProcessState::Killed);
                            ever_killed = true;
                            killed_while_reachable = true;
                        } else if prev_state == TrackedProcessState::Finished {
                            assert_eq!(proc_model.state, TrackedProcessState::Finished);
                            if reachable {
                                killed_while_reachable = true;
                            }
                        }
                    }
                }
            }
            // 3: StopRequest (sets run-wide stop flag; kills process if currently tracked or tagged)
            3 => {
                stop_requested = true;
                if let Some(ref mut proc_model) = model {
                    if proc_model.tracked || proc_model.tagged {
                        let prev_state = proc_model.state;
                        if let Some(edge) = proc_model.kill() {
                            emitted_edge = Some(edge);
                            if prev_state == TrackedProcessState::Live {
                                ever_killed = true;
                            }
                            killed_while_reachable = true;
                        }
                    }
                }
            }
            // 4: LeaveTrack (clears active tracking while preserving was_killed)
            _ => {
                if let Some(ref mut proc_model) = model {
                    let prev_state = proc_model.state;
                    let prev_killed = proc_model.was_killed();
                    proc_model.leave_track();
                    assert!(!proc_model.tracked);
                    assert_eq!(proc_model.state, prev_state);
                    assert_eq!(proc_model.was_killed(), prev_killed);
                }
            }
        }

        if let Some(edge) = emitted_edge {
            assert!(edge_in_process_edges(edge));
        }

        // Global invariants checked after every single step.
        if let Some(proc_model) = model {
            // was_killed holds iff state == Killed.
            assert_eq!(
                proc_model.was_killed(),
                proc_model.state == TrackedProcessState::Killed
            );
            // Finished NEVER transitions to Killed on subsequent kill/stop (stays an observation).
            if ever_finished {
                assert_eq!(proc_model.state, TrackedProcessState::Finished);
                assert!(!proc_model.was_killed());
            }
            // Killed is absorbing and always guarantees tool_alive == false.
            if ever_killed {
                assert_eq!(proc_model.state, TrackedProcessState::Killed);
                assert!(proc_model.was_killed());
                assert!(!proc_model.tool_alive);
            }
            // Tool process is dead whenever killed or killed while tracked/tagged.
            if proc_model.was_killed() || killed_while_reachable {
                assert!(!proc_model.tool_alive);
            }
        }
    }
}

/// 3. Hillclimb held-out boundary state machine, split immutability, and non-interference.
#[kani::proof]
#[kani::unwind(6)]
fn prove_hillclimb_held_out_non_interference() {
    let mut hc = HillclimbModel::new();

    // While Unsplit, Rerun / Failures / Scores are disallowed and expose nothing.
    assert!(step_hillclimb(HillclimbState::Unsplit, HillclimbEvent::Rerun).is_none());
    assert!(step_hillclimb(HillclimbState::Unsplit, HillclimbEvent::Failures).is_none());
    assert!(step_hillclimb(HillclimbState::Unsplit, HillclimbEvent::Scores).is_none());
    assert!(hc.command(HillclimbEvent::Rerun).is_none());
    assert!(hc.command(HillclimbEvent::Failures).is_none());
    assert!(hc.command(HillclimbEvent::Scores).is_none());
    assert!(hc.failures_exposed_mask(kani::any()).is_none());
    assert!(hc.scores_exposed_mask().is_none());

    // Phase 1: Symbolic split attempt with arbitrary measured_mask.
    let measured_mask: u64 = kani::any();
    let n = measured_mask.count_ones() as usize;
    let candidate_ho: u64 = kani::any();

    if n < HILLCLIMB_MIN_TASKS {
        // Fewer than 8 measured tasks must be refused and remain Unsplit.
        let (edge, accepted) = hc.try_split(measured_mask, candidate_ho);
        assert!(!accepted);
        assert!(edge_eq(edge, ("Unsplit", "Unsplit")));
        assert!(edge_in_hillclimb_edges(edge));
        assert_eq!(hc.state, HillclimbState::Unsplit);
        assert!(hc.partition.is_none());
        return;
    }

    // With >= 8 measured tasks, choose ANY valid ~1/3 held-out subset (models any shuffle/seed).
    let target_ho = SplitPartition::held_out_target(n);
    // Mathematical properties of round(n / 3) for all n in 8..=64:
    // non-empty (>= 3), strictly less than n (train >= 5), and within 1/3 of n.
    assert!(target_ho >= 3);
    assert!(n - target_ho >= 5);
    assert!(3 * target_ho + 1 >= n && 3 * target_ho <= n + 1);

    kani::assume((candidate_ho & !measured_mask) == 0);
    kani::assume(candidate_ho.count_ones() as usize == target_ho);

    let (split_edge, accepted) = hc.try_split(measured_mask, candidate_ho);
    assert!(accepted);
    assert!(edge_eq(split_edge, ("Unsplit", "Split")));
    assert!(edge_in_hillclimb_edges(split_edge));
    assert_eq!(hc.state, HillclimbState::Split);

    let initial_part = hc.partition.expect("accepted split fixes partition");
    assert!(initial_part.is_valid(measured_mask));
    // Disjoint, covers all measured tasks, both halves non-empty, held-out is ~1/3.
    assert_eq!(initial_part.train_mask & initial_part.held_out_mask, 0);
    assert_eq!(
        initial_part.train_mask | initial_part.held_out_mask,
        measured_mask
    );
    assert_ne!(initial_part.held_out_mask, 0);
    assert_ne!(initial_part.train_mask, 0);
    assert_eq!(initial_part.held_out_mask.count_ones() as usize, target_ho);

    // Phase 2: Subsequent arbitrary commands (including repeated split attempts) keep Split
    // and leave the partition bit-for-bit unchanged.
    for _ in 0..4 {
        let (edge, ok, is_split) = match kani::any::<u8>() % 4 {
            0 => {
                let m2: u64 = kani::any();
                let ho2: u64 = kani::any();
                let (e, ok) = hc.try_split(m2, ho2);
                (e, ok, true)
            }
            1 => {
                let (e, ok) = hc.command(HillclimbEvent::Rerun).unwrap();
                (e, ok, false)
            }
            2 => {
                let (e, ok) = hc.command(HillclimbEvent::Failures).unwrap();
                (e, ok, false)
            }
            _ => {
                let (e, ok) = hc.command(HillclimbEvent::Scores).unwrap();
                (e, ok, false)
            }
        };
        assert_eq!(ok, !is_split);
        assert!(edge_in_hillclimb_edges(edge));
        assert_eq!(hc.state, HillclimbState::Split);
        assert_eq!(hc.partition, Some(initial_part));
    }

    // Phase 3: Non-interference of `failures` and `scores` visibility predicates.
    let requested_mask: u64 = kani::any();
    let exposed_failures = hc.failures_exposed_mask(requested_mask).unwrap();
    let exposed_scores = hc.scores_exposed_mask().unwrap();
    assert!(initial_part.is_non_interfering(exposed_failures));
    assert!(initial_part.is_non_interfering(exposed_scores));

    let task_index: u32 = kani::any();
    if task_index < 64 && (initial_part.held_out_mask & (1u64 << task_index)) != 0 {
        assert!(!initial_part.permits_task_inspection(task_index));
    }
    if initial_part.permits_task_inspection(task_index) {
        assert!(task_index < 64);
        assert_eq!(initial_part.held_out_mask & (1u64 << task_index), 0);
        assert_ne!(initial_part.train_mask & (1u64 << task_index), 0);
    }

    // Conversely, exposing any held-out bit MUST fail non-interference.
    let probe_mask: u64 = kani::any();
    assert_eq!(
        initial_part.is_non_interfering(probe_mask),
        (probe_mask & initial_part.held_out_mask) == 0
    );
}

static THROTTLE_REFUSAL: CliRefusal = CliRefusal {
    kind: RefusalKind::Throttle,
    message: String::new(),
    login: false,
};
static SPENDING_CAP_REFUSAL: CliRefusal = CliRefusal {
    kind: RefusalKind::SpendingCap,
    message: String::new(),
    login: false,
};
static CONFIG_REFUSAL: CliRefusal = CliRefusal {
    kind: RefusalKind::Config,
    message: String::new(),
    login: false,
};

fn static_refusal<'a>(kind: &'a Option<RefusalKind>) -> Option<&'a CliRefusal> {
    match kind {
        None => None,
        Some(RefusalKind::Throttle) => Some(&THROTTLE_REFUSAL),
        Some(RefusalKind::SpendingCap) => Some(&SPENDING_CAP_REFUSAL),
        Some(RefusalKind::Config) => Some(&CONFIG_REFUSAL),
    }
}

/// 4a. Retry policy bounds, spending-cap immediate abort, backoff interruption, and non-throttle stop.
#[kani::proof]
#[kani::unwind(7)]
fn prove_retry_policy_bounds_and_spending_cap() {
    let max_retries: usize = kani::any();
    kani::assume(max_retries <= 4);

    let kinds: [Option<RefusalKind>; 5] = [
        any_refusal_kind_opt(),
        any_refusal_kind_opt(),
        any_refusal_kind_opt(),
        any_refusal_kind_opt(),
        any_refusal_kind_opt(),
    ];
    let sleep_interrupted: [bool; 4] = [kani::any(), kani::any(), kani::any(), kani::any()];

    // Zero-delay policy keeps this harness focused on retry/stop/cap control flow
    // (jittered exponential floating-point delay bounds are proved in `prove_retry_delay_bounds`).
    let policy = RetryPolicy::new(max_retries, 0.0, 0.0);

    let mut calls: usize = 0;
    let mut sleeps: usize = 0;
    let outcome = invoke_through_throttles(
        || {
            let idx = calls;
            calls += 1;
            kinds[idx]
        },
        static_refusal,
        Some(policy),
        |_delay| {
            let sleep_idx = sleeps;
            sleeps += 1;
            sleep_interrupted[sleep_idx]
        },
    );

    // Every invocation before the last must have been an uninterrupted Throttle.
    assert!(calls >= 1);
    assert!(calls <= max_retries + 1);
    assert!(sleeps <= max_retries);
    for i in 0..(calls - 1) {
        assert_eq!(kinds[i], Some(RefusalKind::Throttle));
        assert!(!sleep_interrupted[i]);
    }

    match &outcome {
        Err(_cap) => {
            // SpendingCap must abort immediately on its first occurrence with no further call or sleep.
            assert_eq!(kinds[calls - 1], Some(RefusalKind::SpendingCap));
            assert_eq!(sleeps, calls - 1);
        }
        Ok(runs) => {
            assert_eq!(runs.len(), calls);
            let retries = runs.len() - 1;
            assert!(retries <= max_retries);

            let last_kind = kinds[calls - 1];
            assert_ne!(last_kind, Some(RefusalKind::SpendingCap));

            match last_kind {
                None | Some(RefusalKind::Config) => {
                    // Non-throttle stops immediately without sleeping after it.
                    assert_eq!(sleeps, calls - 1);
                    if calls == 1 {
                        assert_eq!(retries, 0);
                    }
                }
                Some(RefusalKind::Throttle) => {
                    // A final Throttle ended either because max_retries were exhausted
                    // or because sleep_unless_stopped returned true during backoff.
                    let exhausted = calls == max_retries + 1;
                    let interrupted = calls <= max_retries && sleep_interrupted[calls - 1];
                    assert!(exhausted || interrupted);
                    if interrupted {
                        assert_eq!(sleeps, calls);
                    } else {
                        assert_eq!(sleeps, max_retries);
                    }
                }
                Some(RefusalKind::SpendingCap) => unreachable!(),
            }
        }
    }

    // Direct check for first-invocation non-throttle (None or Config): always 1 call, 0 retries, 0 sleeps.
    if matches!(kinds[0], None | Some(RefusalKind::Config)) {
        assert_eq!(calls, 1);
        assert_eq!(sleeps, 0);
    }
    // Direct check for first-invocation SpendingCap: immediate Err on call 1, 0 sleeps.
    if kinds[0] == Some(RefusalKind::SpendingCap) {
        assert!(outcome.is_err());
        assert_eq!(calls, 1);
        assert_eq!(sleeps, 0);
    }
}

/// 4b. Deterministic jittered exponential backoff bounds for `RetryPolicy::delay_for_with_sample`.
#[kani::proof]
fn prove_retry_delay_bounds() {
    // Exact dyadic grid: base delays in [0.0, 16.0] (step 0.5s, incl. default 2.0s),
    // jitter in [0.0, 1.0] (step 0.25, incl. default 0.25), and unit samples u in [0.0, 1.0]
    // (step 1/32, incl. endpoints 0.0 and 1.0) across retry indices 0..=6.
    let base_halves: u8 = kani::any();
    let jitter_quarters: u8 = kani::any();
    let sample_num: u8 = kani::any();
    let sample2_num: u8 = kani::any();
    let retry_index: usize = kani::any();

    kani::assume(base_halves <= 32);
    kani::assume(jitter_quarters <= 4);
    kani::assume(sample_num <= 32);
    kani::assume(sample2_num >= sample_num && sample2_num <= 32);
    kani::assume(retry_index <= 6);

    let base_delay_seconds = f64::from(base_halves) * 0.5;
    let jitter = f64::from(jitter_quarters) * 0.25;
    let sample = f64::from(sample_num) / 32.0;
    let sample2 = f64::from(sample2_num) / 32.0;

    let policy = RetryPolicy::new(6, base_delay_seconds, jitter);
    let delay = policy.delay_for_with_sample(retry_index, sample);
    let expected_base = base_delay_seconds * (1u64 << retry_index) as f64;
    let expected_upper = expected_base * (1.0 + jitter);

    assert!(delay.is_finite());
    assert!(delay >= 0.0);
    assert!(delay >= expected_base);
    assert!(delay <= expected_upper);

    // Exact exponential growth of the base (u = 0.0) across consecutive retries.
    let base0 = policy.delay_for_with_sample(retry_index, 0.0);
    let base1 = policy.delay_for_with_sample(retry_index + 1, 0.0);
    assert_eq!(base0, expected_base);
    assert_eq!(base1, 2.0 * base0);

    // Monotonicity in unit sample `u in [0.0, 1.0]`.
    let delay2 = policy.delay_for_with_sample(retry_index, sample2);
    assert!(delay <= delay2);
}

/// 4c. Fail-fast streak machine counts attempts (not inner retry invocations).
#[kani::proof]
#[kani::unwind(8)]
fn prove_fail_fast_counts_attempts_not_invocations() {
    // Part A: General symbolic outcome stream with threshold in 0..=4 and k in 1..=6.
    let threshold: usize = kani::any();
    let k: usize = kani::any();
    kani::assume(threshold <= 4);
    kani::assume((1..=6).contains(&k));

    let mut tracker = FailFastStreak::new(threshold);
    let mut attempts_run: usize = 0;
    let mut expected_streak: usize = 0;
    let mut stopped_early = false;

    for _ in 0..k {
        let outcome = any_outcome();
        let prev_streak = tracker.streak();
        let tripped = tracker.record(outcome);
        attempts_run += 1;

        match outcome {
            Outcome::InfraError | Outcome::Timeout => {
                expected_streak += 1;
                assert_eq!(tracker.streak(), prev_streak + 1);
            }
            Outcome::JudgeError => {
                // JudgeError leaves the fail-fast streak strictly unchanged.
                assert_eq!(tracker.streak(), prev_streak);
            }
            Outcome::Pass | Outcome::TaskFail | Outcome::Cheat | Outcome::NotChecked => {
                // Non-noise outcomes reset the streak to 0 and never trip fail-fast.
                expected_streak = 0;
                assert_eq!(tracker.streak(), 0);
                assert!(!tripped);
            }
        }

        assert_eq!(tracker.streak(), expected_streak);
        assert_eq!(tripped, threshold > 0 && expected_streak >= threshold);

        if tripped {
            // Stops strictly at threshold, never overshooting.
            assert_eq!(tracker.streak(), threshold);
            stopped_early = true;
            break;
        }
    }

    if threshold == 0 {
        assert!(!stopped_early);
        assert_eq!(attempts_run, k);
    } else if stopped_early {
        assert_eq!(tracker.streak(), threshold);
        assert!(attempts_run >= threshold);
        assert!(attempts_run <= k);
    } else {
        assert_eq!(attempts_run, k);
        assert!(tracker.streak() < threshold);
    }

    // Part B: Composing real `invoke_through_throttles` (max_retries=2 => 3 spawns per throttled
    // attempt) with `FailFastStreak` proves retries within one attempt count as 1 attempt.
    let ff_threshold: usize = kani::any();
    kani::assume((1..=3).contains(&ff_threshold));
    let ff_k: usize = 4;

    let policy = RetryPolicy::new(2, 0.0, 0.0);
    let mut ff = FailFastStreak::new(ff_threshold);
    let mut total_attempts: usize = 0;
    let mut total_invocations: usize = 0;

    for _ in 0..ff_k {
        let runs = invoke_through_throttles(
            || {
                total_invocations += 1;
                Some(RefusalKind::Throttle)
            },
            static_refusal,
            Some(policy),
            |_| false,
        )
        .expect("throttles do not raise spending cap");
        // Each throttled attempt ran max_retries + 1 = 3 invocations, folded into 1 InfraError attempt.
        assert_eq!(runs.len(), 3);
        total_attempts += 1;
        if ff.record(Outcome::InfraError) {
            break;
        }
    }

    assert_eq!(total_attempts, ff_threshold);
    assert_eq!(total_invocations, ff_threshold * 3);
}

/// 5a. Comparison delta antisymmetry, regression strictness, self-comparison, and None safety.
#[kani::proof]
fn prove_task_comparison_regression_and_antisymmetry() {
    // Part A: All arbitrary finite IEEE 754 scores in [0.0, 1.0] (or None).
    let a_some: bool = kani::any();
    let b_some: bool = kani::any();
    let a_raw: f64 = kani::any();
    let b_raw: f64 = kani::any();

    let a_score = if a_some {
        kani::assume(a_raw.is_finite() && (0.0..=1.0).contains(&a_raw));
        Some(a_raw)
    } else {
        None
    };
    let b_score = if b_some {
        kani::assume(b_raw.is_finite() && (0.0..=1.0).contains(&b_raw));
        Some(b_raw)
    } else {
        None
    };

    let (delta_ab, reg_ab) = compare_optional_scores(a_score, b_score);
    let (delta_ba, reg_ba) = compare_optional_scores(b_score, a_score);

    match (a_score, b_score) {
        (Some(a), Some(b)) => {
            let dab = delta_ab.expect("both Some yields Some delta");
            let dba = delta_ba.expect("both Some yields Some delta");
            assert!(dab.is_finite() && dba.is_finite());
            assert!((-1.0..=1.0).contains(&dab));
            assert_eq!(dab, -dba);
            assert_eq!(reg_ab, b < a);
            assert_eq!(reg_ba, a < b);
            // Regression is strictly asymmetric.
            assert!(!(reg_ab && reg_ba));
            if a == b {
                assert_eq!(dab, 0.0);
                assert!(!reg_ab);
            }
        }
        _ => {
            // None on either side produces None delta and never flags regression.
            assert!(delta_ab.is_none());
            assert!(delta_ba.is_none());
            assert!(!reg_ab);
            assert!(!reg_ba);
        }
    }

    // Self-comparison always has delta 0.0 (when Some) or None, and never flags regression.
    let (self_delta, self_reg) = compare_optional_scores(a_score, a_score);
    assert!(!self_reg);
    match a_score {
        Some(_) => {
            assert_eq!(self_delta, Some(0.0));
        }
        None => {
            assert!(self_delta.is_none());
        }
    }

    // Part B: Rational scores produced by `caliper_core::success_rate` (0 <= s <= u <= 5).
    let u_a: usize = kani::any();
    let s_a: usize = kani::any();
    let u_b: usize = kani::any();
    let s_b: usize = kani::any();
    kani::assume(u_a <= 5 && s_a <= u_a);
    kani::assume(u_b <= 5 && s_b <= u_b);

    let ra = success_rate(s_a, u_a);
    let rb = success_rate(s_b, u_b);
    let (r_delta, r_reg) = compare_optional_scores(ra, rb);
    if u_a > 0 && u_b > 0 {
        assert!(r_delta.is_some());
        assert_eq!(r_reg, s_b * u_a < s_a * u_b);
    } else {
        assert!(r_delta.is_none());
        assert!(!r_reg);
    }
}

fn pick_skill_name(idx: u8) -> &'static str {
    match idx {
        0 => "a",
        1 => "b",
        _ => "c",
    }
}

fn build_symbolic_skill_slice() -> ([String; 3], usize, u8) {
    let len: usize = kani::any();
    kani::assume(len <= 3);
    let i0: u8 = kani::any::<u8>() % 3;
    let i1: u8 = kani::any::<u8>() % 3;
    let i2: u8 = kani::any::<u8>() % 3;

    let mut mask: u8 = 0;
    if len >= 1 {
        mask |= 1u8 << i0;
    }
    if len >= 2 {
        mask |= 1u8 << i1;
    }
    if len >= 3 {
        mask |= 1u8 << i2;
    }

    let arr = [
        String::from(pick_skill_name(i0)),
        String::from(pick_skill_name(i1)),
        String::from(pick_skill_name(i2)),
    ];
    (arr, len, mask)
}

/// 5b. `check_activation` is `None` iff either side is `None`, and exact order-/duplicate-insensitive set equality otherwise.
#[kani::proof]
#[kani::unwind(5)]
fn prove_check_activation_exact_set_equality() {
    let obs_present: bool = kani::any();
    let exp_present: bool = kani::any();

    let (obs_arr, obs_len, obs_mask) = build_symbolic_skill_slice();
    let (exp_arr, exp_len, exp_mask) = build_symbolic_skill_slice();

    let obs = if obs_present {
        Some(&obs_arr[..obs_len])
    } else {
        None
    };
    let exp = if exp_present {
        Some(&exp_arr[..exp_len])
    } else {
        None
    };

    let res = check_activation(obs, exp);

    // Since (obs, exp) ranges universally over all optional lists of length 0..=3 (any order,
    // any duplicates) over {"a", "b", "c"}, proving exact equivalence to (obs_mask == exp_mask)
    // proves: None iff either side is None, order independence, duplicate insensitivity,
    // symmetry, and reflexivity.
    if !obs_present || !exp_present {
        assert!(res.is_none());
    } else {
        assert_eq!(res, Some(obs_mask == exp_mask));
    }
}
