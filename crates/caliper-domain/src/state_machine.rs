//! Pure, Kani-friendly state machine models and edge tables matching `docs/statecharts.md`.

use std::collections::BTreeSet;

use caliper_core::Outcome;

/// Directed `(from, to)` state transition edge as spelled in `docs/statecharts.md`.
pub type Edge = (&'static str, &'static str);

/// Minimum number of measured tasks required to fix a hillclimb train/held-out split.
pub const HILLCLIMB_MIN_TASKS: usize = 8;

/// All edges of the "How an attempt ends" chart in `docs/statecharts.md`.
pub const VERDICT_EDGES: &[Edge] = &[
    ("[*]", "Setup"),
    ("Setup", "InfraError"),
    ("Setup", "Discarded"),
    ("Setup", "Agent"),
    ("Agent", "Agent"),
    ("Agent", "RunAborted"),
    ("Agent", "Discarded"),
    ("Agent", "Timeout"),
    ("Agent", "InfraError"),
    ("Agent", "Sandbox"),
    ("Sandbox", "Cheat"),
    ("Sandbox", "NotChecked"),
    ("Sandbox", "Judge"),
    ("Judge", "JudgeError"),
    ("Judge", "TaskFail"),
    ("Judge", "Pass"),
];

/// All edges of the "A tracked agent process" chart in `docs/statecharts.md`.
pub const PROCESS_EDGES: &[Edge] = &[
    ("[*]", "Live"),
    ("[*]", "Killed"),
    ("Live", "Finished"),
    ("Live", "Killed"),
    ("Finished", "Finished"),
];

/// All edges of the "A hillclimb's held-out tasks" chart in `docs/statecharts.md`.
pub const HILLCLIMB_EDGES: &[Edge] = &[
    ("[*]", "Unsplit"),
    ("Unsplit", "Unsplit"),
    ("Unsplit", "Split"),
    ("Split", "Split"),
];

/// Format an [`Outcome`] in the PascalCase state spelling used in `docs/statecharts.md`.
pub const fn outcome_state_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Pass => "Pass",
        Outcome::TaskFail => "TaskFail",
        Outcome::JudgeError => "JudgeError",
        Outcome::InfraError => "InfraError",
        Outcome::Timeout => "Timeout",
        Outcome::Cheat => "Cheat",
        Outcome::NotChecked => "NotChecked",
    }
}

// ---------------------------------------------------------------------------
// 1. How an attempt ends (attempt verdict precedence)
// ---------------------------------------------------------------------------

/// All boolean facts that can hold simultaneously for one attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VerdictFacts {
    pub setup_failed: bool,
    pub cancelled: bool,
    pub timed_out: bool,
    pub exit_nonzero: bool,
    pub refused: bool,
    pub no_model_call: bool,
    pub forbidden_read: bool,
    pub unchecked: bool,
}

/// Judge outcome when an attempt reaches the `Judge` state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JudgeVerdict {
    Pass,
    TaskFail,
    JudgeError,
}

impl JudgeVerdict {
    pub const fn as_outcome(self) -> Outcome {
        match self {
            Self::Pass => Outcome::Pass,
            Self::TaskFail => Outcome::TaskFail,
            Self::JudgeError => Outcome::JudgeError,
        }
    }
}

/// Terminal resolution of one attempt: either discarded (cancelled) or recorded with an [`Outcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictResolution {
    Discarded,
    Recorded(Outcome),
}

impl VerdictResolution {
    pub const fn as_chart_name(self) -> &'static str {
        match self {
            Self::Discarded => "Discarded",
            Self::Recorded(outcome) => outcome_state_name(outcome),
        }
    }
}

/// Resolve an attempt's terminal state in exact `caliper/attempt.py` & `docs/statecharts.md` order.
pub const fn verdict_outcome(facts: VerdictFacts, judge: JudgeVerdict) -> VerdictResolution {
    if facts.setup_failed {
        return VerdictResolution::Recorded(Outcome::InfraError);
    }
    if facts.cancelled {
        return VerdictResolution::Discarded;
    }
    if facts.timed_out {
        return VerdictResolution::Recorded(Outcome::Timeout);
    }
    if facts.exit_nonzero || facts.refused || facts.no_model_call {
        return VerdictResolution::Recorded(Outcome::InfraError);
    }
    if facts.forbidden_read {
        return VerdictResolution::Recorded(Outcome::Cheat);
    }
    if facts.unchecked {
        return VerdictResolution::Recorded(Outcome::NotChecked);
    }
    VerdictResolution::Recorded(judge.as_outcome())
}

/// Return the exact terminal exit edge taken in `VERDICT_EDGES` for `(facts, judge)`.
pub const fn verdict_exit_edge(facts: VerdictFacts, judge: JudgeVerdict) -> Edge {
    if facts.setup_failed {
        return ("Setup", "InfraError");
    }
    if facts.cancelled {
        return ("Agent", "Discarded");
    }
    if facts.timed_out {
        return ("Agent", "Timeout");
    }
    if facts.exit_nonzero || facts.refused || facts.no_model_call {
        return ("Agent", "InfraError");
    }
    if facts.forbidden_read {
        return ("Sandbox", "Cheat");
    }
    if facts.unchecked {
        return ("Sandbox", "NotChecked");
    }
    ("Judge", outcome_state_name(judge.as_outcome()))
}

/// Whether the attempt reaches the paid judge (no earlier exit holds).
pub const fn reaches_judge(facts: VerdictFacts) -> bool {
    !facts.setup_failed
        && !facts.cancelled
        && !facts.timed_out
        && !facts.exit_nonzero
        && !facts.refused
        && !facts.no_model_call
        && !facts.forbidden_read
        && !facts.unchecked
}

/// Whether the agent got a fair shot so activation is admissible for scoring
/// (`docs/CONTEXT.md → Activation admissibility`).
pub const fn is_activation_admissible(facts: VerdictFacts) -> bool {
    !facts.setup_failed
        && !facts.cancelled
        && !facts.timed_out
        && !facts.exit_nonzero
        && !facts.refused
        && !facts.no_model_call
}

// ---------------------------------------------------------------------------
// 2. A tracked agent process
// ---------------------------------------------------------------------------

/// Lifecycle state of an agent process registered with cancellation tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackedProcessState {
    Init,
    Live,
    Finished,
    Killed,
}

impl TrackedProcessState {
    pub const fn as_chart_name(self) -> &'static str {
        match self {
            Self::Init => "[*]",
            Self::Live => "Live",
            Self::Finished => "Finished",
            Self::Killed => "Killed",
        }
    }

    pub const fn was_killed(self) -> bool {
        matches!(self, Self::Killed)
    }
}

/// Transition events for [`TrackedProcessState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessEvent {
    /// Spawned and entered `track(cancel_if_requested = !is_cleanup)`.
    Spawn {
        stop_requested: bool,
        is_cleanup: bool,
    },
    /// Exited on its own with any exit code.
    ExitOwn,
    /// Explicitly killed by a timeout or a run stop.
    Kill,
}

/// Pure single-step transition function for a tracked agent process.
///
/// Every `Some(next)` transition corresponds directly to an edge in [`PROCESS_EDGES`].
pub const fn step_process(
    state: TrackedProcessState,
    event: ProcessEvent,
) -> Option<TrackedProcessState> {
    match (state, event) {
        (
            TrackedProcessState::Init,
            ProcessEvent::Spawn {
                stop_requested: true,
                is_cleanup: false,
            },
        ) => Some(TrackedProcessState::Killed),
        (TrackedProcessState::Init, ProcessEvent::Spawn { .. }) => Some(TrackedProcessState::Live),
        (TrackedProcessState::Live, ProcessEvent::ExitOwn) => Some(TrackedProcessState::Finished),
        (TrackedProcessState::Live, ProcessEvent::Kill) => Some(TrackedProcessState::Killed),
        (TrackedProcessState::Finished, ProcessEvent::Kill) => Some(TrackedProcessState::Finished),
        _ => None,
    }
}

/// Pure model of one tracked agent process and its spawned descendant tool process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackedProcessModel {
    pub state: TrackedProcessState,
    pub tracked: bool,
    pub tagged: bool,
    pub tool_alive: bool,
}

impl TrackedProcessModel {
    /// Spawn a process into tracking under `stop_requested`, `is_cleanup`, and `tagged`.
    pub const fn spawn(stop_requested: bool, is_cleanup: bool, tagged: bool) -> Self {
        let state = match step_process(
            TrackedProcessState::Init,
            ProcessEvent::Spawn {
                stop_requested,
                is_cleanup,
            },
        ) {
            Some(s) => s,
            None => TrackedProcessState::Live,
        };
        let tool_alive = !matches!(state, TrackedProcessState::Killed);
        Self {
            state,
            tracked: true,
            tagged,
            tool_alive,
        }
    }

    /// Process exits on its own; only valid while `Live`.
    pub fn exit_own(&mut self) -> Option<Edge> {
        let next = step_process(self.state, ProcessEvent::ExitOwn)?;
        let edge = (self.state.as_chart_name(), next.as_chart_name());
        self.state = next;
        Some(edge)
    }

    /// Kill the process (and its descendant tool if reachable via tracking or process tag).
    pub fn kill(&mut self) -> Option<Edge> {
        let prev = self.state;
        let next = step_process(prev, ProcessEvent::Kill)?;
        let edge = (prev.as_chart_name(), next.as_chart_name());
        self.state = next;
        match prev {
            TrackedProcessState::Live => {
                self.tool_alive = false;
            }
            TrackedProcessState::Finished => {
                if self.tracked || self.tagged {
                    self.tool_alive = false;
                }
            }
            TrackedProcessState::Init | TrackedProcessState::Killed => {}
        }
        Some(edge)
    }

    /// Leave the tracking guard; registries forget the process while `was_killed` stays intact.
    pub fn leave_track(&mut self) {
        self.tracked = false;
    }

    pub const fn was_killed(&self) -> bool {
        self.state.was_killed()
    }
}

// ---------------------------------------------------------------------------
// 3. A hillclimb's held-out tasks
// ---------------------------------------------------------------------------

/// Phase of a hillclimb train / held-out split (`docs/statecharts.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HillclimbState {
    Unsplit,
    Split,
}

impl HillclimbState {
    pub const fn as_chart_name(self) -> &'static str {
        match self {
            Self::Unsplit => "Unsplit",
            Self::Split => "Split",
        }
    }
}

/// Commands that act on a hillclimb split state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HillclimbEvent {
    /// `climb.py split` on a run with `measured_tasks` measured tasks.
    Split { measured_tasks: usize },
    /// Re-run the spec after a split is fixed.
    Rerun,
    /// Query `climb.py failures` (train tasks only).
    Failures,
    /// Query `climb.py scores`.
    Scores,
}

/// Outcome of applying one [`HillclimbEvent`] to a [`HillclimbState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HillclimbTransition {
    pub next: HillclimbState,
    /// Whether the command succeeded (`false` for a refused split).
    pub accepted: bool,
}

/// Pure single-step transition function for the hillclimb held-out boundary state machine.
pub const fn step_hillclimb(
    state: HillclimbState,
    event: HillclimbEvent,
) -> Option<HillclimbTransition> {
    match (state, event) {
        (HillclimbState::Unsplit, HillclimbEvent::Split { measured_tasks }) => {
            if measured_tasks >= HILLCLIMB_MIN_TASKS {
                Some(HillclimbTransition {
                    next: HillclimbState::Split,
                    accepted: true,
                })
            } else {
                Some(HillclimbTransition {
                    next: HillclimbState::Unsplit,
                    accepted: false,
                })
            }
        }
        (HillclimbState::Split, HillclimbEvent::Split { .. }) => Some(HillclimbTransition {
            next: HillclimbState::Split,
            accepted: false,
        }),
        (
            HillclimbState::Split,
            HillclimbEvent::Rerun | HillclimbEvent::Failures | HillclimbEvent::Scores,
        ) => Some(HillclimbTransition {
            next: HillclimbState::Split,
            accepted: true,
        }),
        (HillclimbState::Unsplit, _) => None,
    }
}

/// Allocation-free bitmask representation of a train / held-out split (up to 64 tasks)
/// for symbolic Kani verification of held-out non-interference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitPartition {
    pub train_mask: u64,
    pub held_out_mask: u64,
}

impl SplitPartition {
    /// Held-out count `round(n / 3)` used by `climb.py split` for `n >= HILLCLIMB_MIN_TASKS`.
    pub const fn held_out_target(measured_tasks: usize) -> usize {
        if measured_tasks <= 1 {
            0
        } else {
            (measured_tasks + 1) / 3
        }
    }

    /// Construct a valid partition from `measured_mask` and a chosen `held_out_mask` subset
    /// containing `round(n / 3)` tasks (`n >= HILLCLIMB_MIN_TASKS`), or `None` if invalid.
    pub const fn try_from_masks(measured_mask: u64, held_out_mask: u64) -> Option<Self> {
        let n = measured_mask.count_ones() as usize;
        if n < HILLCLIMB_MIN_TASKS {
            return None;
        }
        if (held_out_mask & !measured_mask) != 0 {
            return None;
        }
        if (held_out_mask.count_ones() as usize) != Self::held_out_target(n) {
            return None;
        }
        Some(Self {
            train_mask: measured_mask & !held_out_mask,
            held_out_mask,
        })
    }

    /// True iff `train_mask` and `held_out_mask` are disjoint, cover `measured_mask` exactly,
    /// and meet the minimum measured task count.
    pub const fn is_valid(self, measured_mask: u64) -> bool {
        (self.train_mask & self.held_out_mask) == 0
            && (self.train_mask | self.held_out_mask) == measured_mask
            && (measured_mask.count_ones() as usize) >= HILLCLIMB_MIN_TASKS
    }

    /// True iff `failures --task <task_index>` is permitted for `task_index` (must be in `train`).
    pub const fn permits_task_inspection(self, task_index: u32) -> bool {
        task_index < 64 && (self.train_mask & (1u64 << task_index)) != 0
    }

    /// Non-interference predicate: true iff no held-out task bit is included in `exposed_mask`.
    pub const fn is_non_interfering(self, exposed_mask: u64) -> bool {
        (exposed_mask & self.held_out_mask) == 0
    }
}

/// Allocation-free stateful model of the hillclimb held-out boundary (`docs/statecharts.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HillclimbModel {
    pub state: HillclimbState,
    pub partition: Option<SplitPartition>,
}

impl Default for HillclimbModel {
    fn default() -> Self {
        Self::new()
    }
}

impl HillclimbModel {
    pub const fn new() -> Self {
        Self {
            state: HillclimbState::Unsplit,
            partition: None,
        }
    }

    /// Attempt `climb.py split` on `measured_mask` using `candidate_held_out` (~1/3 subset).
    ///
    /// Returns `(edge, accepted)`. Once `Split`, any subsequent split is refused and leaves
    /// `self.partition` bit-for-bit unchanged.
    pub fn try_split(&mut self, measured_mask: u64, candidate_held_out: u64) -> (Edge, bool) {
        let prev = self.state;
        let measured_tasks = measured_mask.count_ones() as usize;
        let tr = step_hillclimb(prev, HillclimbEvent::Split { measured_tasks })
            .expect("Split is always defined for Unsplit and Split");
        if tr.accepted {
            if let Some(part) = SplitPartition::try_from_masks(measured_mask, candidate_held_out) {
                self.state = tr.next;
                self.partition = Some(part);
                return ((prev.as_chart_name(), self.state.as_chart_name()), true);
            }
            return ((prev.as_chart_name(), prev.as_chart_name()), false);
        }
        self.state = tr.next;
        ((prev.as_chart_name(), self.state.as_chart_name()), false)
    }

    /// Apply a non-split command (`Rerun`, `Failures`, or `Scores`). Disallowed while `Unsplit`
    /// or for `Split` (use [`Self::try_split`] instead).
    pub fn command(&mut self, event: HillclimbEvent) -> Option<(Edge, bool)> {
        if matches!(event, HillclimbEvent::Split { .. }) {
            return None;
        }
        let prev = self.state;
        let tr = step_hillclimb(prev, event)?;
        self.state = tr.next;
        Some((
            (prev.as_chart_name(), self.state.as_chart_name()),
            tr.accepted,
        ))
    }

    /// Task bitmask exposed by `climb.py failures` (train tasks only).
    pub const fn failures_exposed_mask(&self, requested_mask: u64) -> Option<u64> {
        match self.partition {
            Some(part) => Some(requested_mask & part.train_mask),
            None => None,
        }
    }

    /// Task bitmask whose per-task details are exposed by `climb.py scores` (never held-out).
    pub const fn scores_exposed_mask(&self) -> Option<u64> {
        match self.partition {
            Some(_) => Some(0),
            None => None,
        }
    }
}

/// Set-level validity check for a hillclimb split over named tasks.
pub fn is_valid_split_sets(
    train: &BTreeSet<String>,
    held_out: &BTreeSet<String>,
    measured: &BTreeSet<String>,
) -> bool {
    if measured.len() < HILLCLIMB_MIN_TASKS {
        return false;
    }
    if !train.is_disjoint(held_out) {
        return false;
    }
    train.len() + held_out.len() == measured.len()
        && train.is_subset(measured)
        && held_out.is_subset(measured)
}

/// Set-level check for `failures --task <task_name>`: only train tasks are permitted.
pub fn permits_failure_inspection(train: &BTreeSet<String>, task_name: &str) -> bool {
    train.contains(task_name)
}

/// Non-interference check on rendered hillclimb command output: no held-out task name or
/// private marker string may appear in `output`.
pub fn output_hides_held_out(
    output: &str,
    held_out_names: &[String],
    held_out_markers: &[String],
) -> bool {
    held_out_names
        .iter()
        .chain(held_out_markers.iter())
        .all(|needle| !output.contains(needle.as_str()))
}
