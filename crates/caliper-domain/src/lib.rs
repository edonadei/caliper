//! Pure Caliper domain logic: activation, comparison, refusals, sandbox, retry, attempt assembly, and state machines.
#![forbid(unsafe_code)]

pub mod activation;
pub mod attempt;
pub mod compare;
pub mod refusal;
pub mod retry;
pub mod sandbox;
pub mod state_machine;

#[cfg(kani)]
mod kani_proofs;

pub use activation::{check_activation, ActivationDetector};
pub use attempt::{
    assemble_attempt, classify_pre_judge, AssembledAttempt, AttemptEnded, AttemptWorkdirLike,
    JudgeLike, SetupFailed,
};
pub use compare::{compare_optional_scores, diff_runs, IncomparableRunsError};
pub use refusal::{
    classify, CliRefusal, ConfigSignal, DiagnoseFn, RefusalKind, SignalMarkers, AUTH_MARKERS,
};
pub use retry::{
    invoke_through_throttles, invoke_with_retry, merge, FailFastStreak, RetriedInvocation,
    RetryPolicy, SpendingCapReached,
};
pub use sandbox::{Sandbox, SpecSandbox};
pub use state_machine::{
    is_activation_admissible, is_valid_split_sets, outcome_state_name, output_hides_held_out,
    permits_failure_inspection, reaches_judge, step_hillclimb, step_process, verdict_exit_edge,
    verdict_outcome, Edge, HillclimbEvent, HillclimbModel, HillclimbState, HillclimbTransition,
    JudgeVerdict, ProcessEvent, SplitPartition, TrackedProcessModel, TrackedProcessState,
    VerdictFacts, VerdictResolution, HILLCLIMB_EDGES, HILLCLIMB_MIN_TASKS, PROCESS_EDGES,
    VERDICT_EDGES,
};
