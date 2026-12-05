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
    observed = activation.detect(
        ended.transcript,
        additional_names=ended.user_skill_names,
        additional_paths=ended.user_skill_paths,
    )
    builtin = activation.detect_builtin(
        ended.transcript, ended.builtin_skill_names, plugin_paths=ended.user_skill_paths
    )
    # Truncated transcripts keep positive observations only (docs/CONTEXT.md → Activation admissibility).
    activated = observed if pre_judge is None else (observed or None)
    builtin = builtin if pre_judge is None else (builtin or None)
    activation_passed = (
        check_activation(observed, expected_activation) if pre_judge is None else None
    )

    def with_outcome(
        outcome: Outcome,
        judge_model: str | None = None,
        judge_seconds: float | None = None,
        **verdict,
    ) -> AssembledAttempt:
        return AssembledAttempt(
            record=AttemptRecord(
                attempt=attempt,
                output=ended.final_output,
                duration_seconds=ended.duration_seconds,
                outcome=outcome,
                usage=ended.usage,
                transcript=[
                    TranscriptTurn(**asdict(turn)) for turn in ended.transcript
                ],
                activated=activated,
                activation_passed=activation_passed,
                builtin_activated=builtin,
                judge_seconds=judge_seconds,
                retries=retries,
                **verdict,
            ),
            judge_model=judge_model,
            resolved_model=ended.resolved_model,
            effort=ended.effort,
            effort_source=ended.effort_source,
            loaded_user_customizations=ended.loaded_user_customizations,
        )

    if pre_judge is not None:
        return with_outcome(pre_judge[0], assert_evidence=pre_judge[1])
    if cheat_violations := sandbox.violations(ended.transcript):
        return with_outcome(Outcome.CHEAT, cheat_evidence=cheat_violations)
    if not (task.expect or task.assert_script):
        return with_outcome(Outcome.NOT_CHECKED)

    verdict = judge.evaluate(
        task=task, transcript=ended.transcript, workdir=workdir, history=history
    )
    outcome = (
        Outcome.JUDGE_ERROR
        if verdict.errored
        else (Outcome.PASS if verdict.passed else Outcome.TASK_FAIL)
    )
    return with_outcome(
        outcome,
        judge_model=verdict.resolved_model,
        judge_seconds=verdict.autorater_seconds,
        assert_passed=verdict.assert_passed,
        assert_evidence=verdict.assert_evidence,
        autorater_passed=verdict.autorater_passed,
        autorater_reasoning=verdict.autorater_reasoning,
        autorater_script=verdict.autorater_script,
    )


def _classify_pre_judge(harness: AttemptResult) -> tuple[Outcome, str] | None:
    exited = f"harness exited {harness.exit_code}"
    if harness.timed_out:
        return Outcome.TIMEOUT, harness.error or exited
    if harness.exit_code != 0:
        return Outcome.INFRA_ERROR, harness.error or exited
    # Refusal takes precedence over no-model-call (docs/adr/0030).
    if harness.refusal is not None:
        return Outcome.INFRA_ERROR, harness.refusal.message
    parsed = not harness.salvaged and (
        bool(harness.final_output)
        or any(turn.role != "user" for turn in harness.transcript)
    )
    if not parsed and not (harness.usage and harness.usage.total_tokens):
        fallback = "no model call observed: nothing parsed from the agent's stream and no tokens reported"
        return Outcome.INFRA_ERROR, harness.error or fallback
    return None
