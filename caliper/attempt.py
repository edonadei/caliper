"""Pure attempt verdict assembly and outcome precedence (docs/adr/0001)."""

from __future__ import annotations

from dataclasses import asdict, dataclass

from caliper.activation import ActivationDetector, check_activation
from caliper.harness.base import AttemptResult
from caliper.judge.base import Judge
from caliper.sandbox import Sandbox
from caliper.schema.results import AttemptRecord, EffortSource, Outcome, TranscriptTurn
from caliper.schema.spec import PlantedTurn, TaskSpec
from caliper.workdir import AttemptWorkdir


@dataclass(frozen=True)
class SetupFailed:
    reason: str


@dataclass(frozen=True)
class AssembledAttempt:
    record: AttemptRecord
    judge_model: str | None = None
    resolved_model: str | None = None
    effort: str | None = None
    effort_source: EffortSource | None = None
    loaded_user_customizations: list[str] | None = None


def assemble_attempt(
    ended: AttemptResult | SetupFailed,
    *,
    attempt: int,
    task: TaskSpec,
    workdir: AttemptWorkdir,
    expected_activation: list[str] | None,
    activation: ActivationDetector,
    sandbox: Sandbox,
    judge: Judge,
    retries: int = 0,
    history: list[PlantedTurn] | None = None,
) -> AssembledAttempt | None:
    """Grade one attempt (docs/adr/0001, docs/adr/0029), or ``None`` if cancelled."""
    if isinstance(ended, SetupFailed):
        rec = AttemptRecord(
            attempt=attempt,
            output="",
            duration_seconds=0.0,
            outcome=Outcome.INFRA_ERROR,
            assert_evidence=ended.reason,
        )
        return AssembledAttempt(record=rec)
    if ended.cancelled:
        return None

    pre_judge = _classify_pre_judge(ended)
    admissible = pre_judge is None
    turns, user_paths = ended.transcript, ended.user_skill_paths
    observed = activation.detect(
        turns, additional_names=ended.user_skill_names, additional_paths=user_paths
    )
    builtin = activation.detect_builtin(
        turns, ended.builtin_skill_names, plugin_paths=user_paths
    )
    # Truncated transcripts keep positive observations only (docs/CONTEXT.md → Activation admissibility).
    act_pass = check_activation(observed, expected_activation) if admissible else None
    record = AttemptRecord(
        attempt=attempt,
        output=ended.final_output,
        duration_seconds=ended.duration_seconds,
        tool_seconds=ended.tool_seconds,
        outcome=Outcome.NOT_CHECKED,
        usage=ended.usage,
        transcript=[TranscriptTurn(**asdict(turn)) for turn in turns],
        activated=observed if admissible else (observed or None),
        activation_passed=act_pass,
        builtin_activated=builtin if admissible else (builtin or None),
        retries=retries,
    )
    judge_model: str | None = None
    if pre_judge is not None:
        record.outcome, record.assert_evidence = pre_judge
    elif cheat := sandbox.violations(turns):
        record.outcome, record.cheat_evidence = Outcome.CHEAT, cheat
    elif task.expect or task.assert_script:
        verdict = judge.evaluate(
            task=task, transcript=turns, workdir=workdir, history=history
        )
        outcome = Outcome.PASS if verdict.passed else Outcome.TASK_FAIL
        record.outcome = Outcome.JUDGE_ERROR if verdict.errored else outcome
        judge_model = verdict.resolved_model
        record.judge_seconds = verdict.autorater_seconds
        record.assert_passed = verdict.assert_passed
        record.assert_evidence = verdict.assert_evidence
        record.autorater_passed = verdict.autorater_passed
        record.autorater_reasoning = verdict.autorater_reasoning
        record.autorater_script = verdict.autorater_script

    return AssembledAttempt(
        record=record,
        judge_model=judge_model,
        resolved_model=ended.resolved_model,
        effort=ended.effort,
        effort_source=ended.effort_source,
        loaded_user_customizations=ended.loaded_user_customizations,
    )


def _classify_pre_judge(harness: AttemptResult) -> tuple[Outcome, str] | None:
    if harness.timed_out or harness.exit_code != 0:
        outcome = Outcome.TIMEOUT if harness.timed_out else Outcome.INFRA_ERROR
        return outcome, harness.error or f"harness exited {harness.exit_code}"
    # Refusal takes precedence over no-model-call (docs/adr/0030).
    if harness.refusal is not None:
        return Outcome.INFRA_ERROR, harness.refusal.message
    has_turns = any(turn.role != "user" for turn in harness.transcript)
    parsed = not harness.salvaged and (bool(harness.final_output) or has_turns)
    if not parsed and not (harness.usage and harness.usage.total_tokens):
        fallback = "no model call observed: nothing parsed from the agent's stream and no tokens reported"
        return Outcome.INFRA_ERROR, harness.error or fallback
    return None
