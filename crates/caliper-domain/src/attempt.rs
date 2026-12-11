//! Pure attempt verdict assembly and outcome precedence (docs/adr/0001, docs/statecharts.md).

use std::path::{Path, PathBuf};

use caliper_core::{
    AttemptRecord, AttemptResult, ConversationTurn, EffortSource, JudgeResult, Outcome,
    PlantedTurn, StepResult, TaskSpec, TokenUsage, TranscriptTurn,
};

use crate::activation::{check_activation, ActivationDetector};
use crate::sandbox::Sandbox;

/// Indicates that a task's `setup:` lifecycle hook failed before the agent started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupFailed {
    pub reason: String,
}

impl SetupFailed {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

/// How an attempt's pre-grading phase ended: either the agent ran or setup failed.
#[allow(
    clippy::large_enum_variant,
    reason = "constructed once per attempt and never stored in collections"
)]
#[derive(Debug, Clone, PartialEq)]
pub enum AttemptEnded {
    Ran(AttemptResult),
    SetupFailed(SetupFailed),
}

impl From<AttemptResult> for AttemptEnded {
    fn from(result: AttemptResult) -> Self {
        Self::Ran(result)
    }
}

impl From<SetupFailed> for AttemptEnded {
    fn from(failed: SetupFailed) -> Self {
        Self::SetupFailed(failed)
    }
}

/// Persisted [`AttemptRecord`] paired with run-level metadata observed during the attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct AssembledAttempt {
    pub record: AttemptRecord,
    pub judge_model: Option<String>,
    pub resolved_model: Option<String>,
    pub effort: Option<String>,
    pub effort_source: Option<EffortSource>,
    pub loaded_user_customizations: Option<Vec<String>>,
}

/// Pure abstraction over a per-attempt working directory needed by judges.
pub trait AttemptWorkdirLike {
    fn spec_dir(&self) -> &Path;
    fn path(&self) -> PathBuf;
    fn run_python(&self, phase: &str, code: &str) -> Result<StepResult, String>;
}

/// Pure abstraction over a task judge (assertions + optional LLM autorater).
pub trait JudgeLike {
    fn evaluate(
        &self,
        task: &TaskSpec,
        transcript: &[ConversationTurn],
        workdir: &dyn AttemptWorkdirLike,
        history: Option<&[PlantedTurn]>,
    ) -> JudgeResult;
}

/// Pure outcome classification for pre-judge exits in exact `docs/statecharts.md` order.
pub(crate) const fn classify_pre_judge_outcome(
    timed_out: bool,
    exit_code: i32,
    has_refusal: bool,
    salvaged: bool,
    has_final_output: bool,
    has_non_user_turn: bool,
    total_tokens: Option<u64>,
) -> Option<Outcome> {
    if timed_out {
        return Some(Outcome::Timeout);
    }
    if exit_code != 0 {
        return Some(Outcome::InfraError);
    }
    if has_refusal {
        return Some(Outcome::InfraError);
    }
    let parsed = !salvaged && (has_final_output || has_non_user_turn);
    let has_tokens = matches!(total_tokens, Some(n) if n > 0);
    if !parsed && !has_tokens {
        return Some(Outcome::InfraError);
    }
    None
}

/// Check pre-judge exit conditions in exact `docs/statecharts.md` precedence order:
/// 1. Timeout (`timed_out`) -> `Outcome::Timeout`
/// 2. Non-zero exit (`exit_code != 0`) -> `Outcome::InfraError`
/// 3. CLI refusal (`refusal.is_some()`) -> `Outcome::InfraError` (precedes no-model-call, ADR 0030)
/// 4. No observed model call (unparsed and zero/missing tokens) -> `Outcome::InfraError`
pub fn classify_pre_judge(harness: &AttemptResult) -> Option<(Outcome, String)> {
    let has_turns = harness.transcript.iter().any(|turn| turn.role != "user");
    let total_tokens = harness.usage.as_ref().and_then(TokenUsage::total_tokens);
    let outcome = classify_pre_judge_outcome(
        harness.timed_out,
        harness.exit_code,
        harness.refusal.is_some(),
        harness.salvaged,
        !harness.final_output.is_empty(),
        has_turns,
        total_tokens,
    )?;

    if harness.timed_out || harness.exit_code != 0 {
        let evidence = harness
            .error
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("harness exited {}", harness.exit_code));
        return Some((outcome, evidence));
    }

    // Refusal takes precedence over no-model-call (docs/adr/0030).
    if let Some(ref refusal) = harness.refusal {
        return Some((outcome, refusal.message.clone()));
    }

    let fallback =
        "no model call observed: nothing parsed from the agent's stream and no tokens reported";
    let evidence = harness
        .error
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string());
    Some((outcome, evidence))
}

/// Apply activation admissibility rules (`docs/CONTEXT.md → Activation admissibility`).
///
/// Inadmissible attempts (truncated transcripts) keep positive observations only and
/// never emit an activation verdict; admissible attempts keep the exact observation and verdict.
pub(crate) fn apply_activation_admissibility(
    admissible: bool,
    observed: Option<Vec<String>>,
    expected: Option<&[String]>,
) -> (Option<Vec<String>>, Option<bool>) {
    if admissible {
        let act_pass = check_activation(observed.as_deref(), expected);
        (observed, act_pass)
    } else {
        (observed.filter(|v| !v.is_empty()), None)
    }
}

/// Grade one attempt (docs/adr/0001, docs/adr/0029), or return `None` if cancelled.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors Python assemble_attempt seam signature directly"
)]
pub fn assemble_attempt(
    ended: impl Into<AttemptEnded>,
    attempt: usize,
    task: &TaskSpec,
    workdir: &dyn AttemptWorkdirLike,
    expected_activation: Option<&[String]>,
    activation: &ActivationDetector,
    sandbox: &dyn Sandbox,
    judge: &dyn JudgeLike,
    retries: usize,
    history: Option<&[PlantedTurn]>,
) -> Option<AssembledAttempt> {
    let ended = match ended.into() {
        AttemptEnded::SetupFailed(failed) => {
            let record = AttemptRecord {
                attempt,
                output: String::new(),
                duration_seconds: 0.0,
                outcome: Outcome::InfraError,
                hook_failures: Vec::new(),
                usage: None,
                transcript: None,
                cheat_evidence: Vec::new(),
                activated: None,
                activation_passed: None,
                builtin_activated: None,
                assert_passed: None,
                assert_evidence: Some(failed.reason),
                autorater_passed: None,
                autorater_reasoning: None,
                autorater_script: None,
                judge_seconds: None,
                tool_seconds: None,
                retries: 0,
            };
            return Some(AssembledAttempt {
                record,
                judge_model: None,
                resolved_model: None,
                effort: None,
                effort_source: None,
                loaded_user_customizations: None,
            });
        }
        AttemptEnded::Ran(result) => result,
    };

    if ended.cancelled {
        return None;
    }

    let pre_judge = classify_pre_judge(&ended);
    let admissible = pre_judge.is_none();
    let turns = &ended.transcript;
    let user_names =
        (!ended.user_skill_names.is_empty()).then_some(ended.user_skill_names.as_slice());
    let user_paths = (!ended.user_skill_paths.is_empty()).then_some(&ended.user_skill_paths);

    let observed = activation.detect(turns, user_names, user_paths);
    let builtin =
        activation.detect_builtin(turns, ended.builtin_skill_names.as_deref(), user_paths);

    // Truncated transcripts keep positive observations only (docs/CONTEXT.md → Activation admissibility).
    let (activated, act_pass) =
        apply_activation_admissibility(admissible, observed, expected_activation);
    let (builtin_activated, _) = apply_activation_admissibility(admissible, builtin, None);

    let mut record = AttemptRecord {
        attempt,
        output: ended.final_output,
        duration_seconds: ended.duration_seconds,
        outcome: Outcome::NotChecked,
        hook_failures: Vec::new(),
        usage: ended.usage,
        transcript: Some(turns.iter().map(TranscriptTurn::from).collect()),
        cheat_evidence: Vec::new(),
        activated,
        activation_passed: act_pass,
        builtin_activated,
        assert_passed: None,
        assert_evidence: None,
        autorater_passed: None,
        autorater_reasoning: None,
        autorater_script: None,
        judge_seconds: None,
        tool_seconds: ended.tool_seconds,
        retries,
    };

    let mut judge_model = None;
    let has_expect = task.expect.as_deref().is_some_and(|s| !s.is_empty());
    let has_assert = task.assert_script.as_deref().is_some_and(|s| !s.is_empty());

    if let Some((outcome, evidence)) = pre_judge {
        record.outcome = outcome;
        record.assert_evidence = Some(evidence);
    } else {
        let cheat = sandbox.violations(turns);
        if !cheat.is_empty() {
            record.outcome = Outcome::Cheat;
            record.cheat_evidence = cheat;
        } else if has_expect || has_assert {
            let verdict = judge.evaluate(task, turns, workdir, history);
            record.outcome = if verdict.errored {
                Outcome::JudgeError
            } else if verdict.passed {
                Outcome::Pass
            } else {
                Outcome::TaskFail
            };
            judge_model = verdict.resolved_model;
            record.judge_seconds = verdict.autorater_seconds;
            record.assert_passed = verdict.assert_passed;
            record.assert_evidence = verdict.assert_evidence;
            record.autorater_passed = verdict.autorater_passed;
            record.autorater_reasoning = verdict.autorater_reasoning;
            record.autorater_script = verdict.autorater_script;
        }
    }

    Some(AssembledAttempt {
        record,
        judge_model,
        resolved_model: ended.resolved_model,
        effort: ended.effort,
        effort_source: ended.effort_source,
        loaded_user_customizations: ended.loaded_user_customizations,
    })
}
