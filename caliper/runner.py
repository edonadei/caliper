"""Evaluation runner: attempt scheduling, hooks, cancellation, and result assembly."""

from __future__ import annotations

from collections import Counter
from collections.abc import Callable, Iterable
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import suppress
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

from caliper import activation, cancel, environment, retry, sandbox, skillfetch
from caliper.attempt import AssembledAttempt, SetupFailed, assemble_attempt
from caliper.harness.base import HarnessBackend, HarnessConfigurationError
from caliper.harness.mcp import McpPreflightInterrupted
from caliper.judge.base import Judge
from caliper.schema import results as rs
from caliper.schema import spec as sp
from caliper.skillsnapshot import snapshot_skill
from caliper.workdir import AttemptWorkdir, StepCancelled

_FAIL_FAST_OUTCOMES = {rs.Outcome.INFRA_ERROR, rs.Outcome.TIMEOUT}
_EFFORT_ORDER: tuple[rs.EffortSource, ...] = ("reported", "named", "config")


class RunAborted(RuntimeError):
    def __init__(self, cause: Exception, results: rs.RunResults) -> None:
        super().__init__(str(cause))
        self.cause, self.results = cause, results


@dataclass
class AttemptEvent:
    task_id: str
    attempt: int
    outcome: rs.Outcome


def run(
    spec: sp.EvalSpec,
    spec_path: Path,
    harness: HarnessBackend,
    judge: Judge,
    k: int = 3,
    workers: int = 4,
    timeout: int = 120,
    ablate: list[str] | None = None,
    on_attempt_done: Callable[[AttemptEvent], None] | None = None,
    on_task_done: Callable[[rs.TaskResult], None] | None = None,
    fail_fast_unusable: int = 0,
    fetcher: skillfetch.SkillFetcher | None = None,
    on_warning: Callable[[str], None] | None = None,
    user_customizations: bool | None = None,
    before_attempts: Callable[[], None] | None = None,
) -> rs.RunResults:
    """Execute `spec` for `k` attempts per task and assemble RunResults (docs/adr/0018)."""
    if k < 1:
        raise ValueError(f"k must be at least 1, not {k}")
    cancel.reset()

    env = environment.resolve_environment(
        spec,
        spec_path,
        harness=harness,
        ablate=list(ablate or []),
        user_customizations=user_customizations,
        timeout=timeout,
        fetcher=fetcher,
        on_warning=on_warning,
    )
    if before_attempts is not None:
        before_attempts()

    skill_names = [r.name for r in env.skill_refs]
    judged = any(t.expect for t in spec.tasks)
    cli_version = harness.cli_version()
    judge_cli_version = judge.cli_version() if judged else None
    snapshots = [snapshot_skill(r, env.forbidden_files) for r in env.skill_refs]
    box = sandbox.SpecSandbox.from_spec(spec, spec_path)
    detector = activation.ActivationDetector(skill_names, harness.activation_tool_names)
    spec_dir = spec_path.resolve().parent
    fatal, hooks = list[Exception](), list[rs.HookFailure]()

    def run_attempt(task: sp.TaskSpec, num: int) -> AssembledAttempt | None:
        if cancel.requested():
            return None
        failures: list[rs.HookFailure] = []

        def run_hook(workdir: AttemptWorkdir, phase: rs.HookPhase) -> str | None:
            cmd = task.setup if phase == "setup" else task.cleanup
            if not cmd or (step := workdir.run_shell(phase, cmd)).ok:
                return None
            failures.append(
                rs.HookFailure(
                    task_id=task.id,
                    attempt=num,
                    phase=phase,
                    exit_code=step.exit_code,
                    output=step.output[-4000:],
                )
            )
            if (secs := step.timed_out_after) is not None:
                return f"{phase} timed out after {secs}s"
            return f"{phase} exited {step.exit_code}"

        try:
            with AttemptWorkdir(spec_dir) as workdir:
                try:
                    if reason := run_hook(workdir, "setup"):
                        ended, retries = SetupFailed(reason), 0
                    elif cancel.requested():
                        return None
                    else:
                        inv = retry.invoke_with_retry(
                            lambda: harness.run(env.context(task, num, workdir))
                        )
                        ended, retries = inv.result, inv.retries
                    assembled = assemble_attempt(
                        ended,
                        attempt=num,
                        task=task,
                        workdir=workdir,
                        expected_activation=env.expected_activation(task),
                        activation=detector,
                        sandbox=box,
                        judge=judge,
                        retries=retries,
                        history=env.histories.get(task.id),
                    )
                finally:
                    with suppress(StepCancelled):
                        run_hook(workdir, "cleanup")
                    hooks.extend(failures)
        except (McpPreflightInterrupted, StepCancelled):
            return None
        except (HarnessConfigurationError, retry.SpendingCapReached) as exc:
            fatal.append(exc)
            cancel.request()
            return None
        if assembled is not None:
            assembled.record.hook_failures.extend(failures)
            if on_attempt_done:
                on_attempt_done(AttemptEvent(task.id, num, assembled.record.outcome))
        return assembled

    def run_attempts(task: sp.TaskSpec, nums: Iterable[int]) -> list[AssembledAttempt]:
        items: list[AssembledAttempt] = []
        streak = 0
        for num in nums:
            if (item := run_attempt(task, num)) is None:
                break
            items.append(item)
            out = item.record.outcome
            if out in _FAIL_FAST_OUTCOMES:
                streak += 1
            elif not out.is_execution_noise:
                streak = 0
            if fail_fast_unusable and streak >= fail_fast_unusable:
                break
        return items

    collected: dict[str, list[AssembledAttempt]] = {t.id: [] for t in spec.tasks}
    jobs = (
        [(t, range(1, k + 1)) for t in spec.tasks]
        if fail_fast_unusable > 0
        else [(t, (n,)) for n in range(1, k + 1) for t in spec.tasks]
    )
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futs = {pool.submit(run_attempts, t, nums): t.id for t, nums in jobs}
        for fut in as_completed(futs):
            collected[futs[fut]].extend(fut.result())

    task_results: list[rs.TaskResult] = []
    for task in sorted(spec.tasks, key=lambda t: t.id):
        records = sorted(
            (a.record for a in collected[task.id]), key=lambda r: r.attempt
        )
        res = rs.TaskResult(
            task_id=task.id,
            task_name=task.name,
            attempts=records,
            activation_expected=env.expected_activation(task),
            expect=task.expect,
            prompt=task.prompt,
        )
        if on_task_done and len(records) < k:
            on_task_done(res)
        task_results.append(res)

    ran = [a for group in collected.values() for a in group]
    efforts = [(a.effort, a.effort_source) for a in ran if a.effort and a.effort_source]
    effort = _pick(harness.effort, (lvl for lvl, _ in efforts), on_warning, "effort")
    effort_src = (
        min((src for lvl, src in efforts if lvl == effort), key=_EFFORT_ORDER.index)
        if efforts
        else ("named" if harness.effort else None)
    )
    customs = [c for a in ran if (c := a.loaded_user_customizations) is not None]
    loaded = sorted({n for ns in customs for n in ns}) if customs else None
    judge_warn = (lambda msg: on_warning(f"Judge: {msg}")) if on_warning else None
    hooks.sort(key=lambda f: (f.task_id, f.attempt, f.phase != "setup"))
    meta = rs.RunMeta(
        spec=sp.spec_name(spec_path),
        timestamp=datetime.now(tz=timezone.utc),
        k=k,
        backend=harness.name,
        model=_pick(harness.model, (a.resolved_model for a in ran), on_warning),
        effort=effort,
        effort_source=effort_src,
        judge_backend=judge.backend,
        judge_effort=judge.effort,
        judge_model=_pick(judge.model, (a.judge_model for a in ran), judge_warn),
        judge_prompt_version=judge.prompt_version if judged else None,
        cli_version=cli_version,
        judge_cli_version=judge_cli_version,
        era=rs.ERA_INSTALL_AND_DISCOVER,
        ablated=env.ablated,
        mcp_servers=sorted(env.mcp_servers or {}),
        user_customizations=env.user_customizations,
        loaded_user_customizations=loaded,
        interrupted=cancel.requested(),
        hook_failures=hooks,
    )
    agg = rs.AggregateScore.from_task_results(task_results, k, declared=skill_names)
    results = rs.RunResults(
        run=meta, skill_snapshots=snapshots, task_results=task_results, aggregate=agg
    )
    if fatal:
        raise RunAborted(fatal[0], results)
    return results


def _pick(
    requested: str | None,
    resolved: Iterable[str | None],
    on_warning: Callable[[str], None] | None,
    what: str = "model",
) -> str | None:
    counts = Counter(v for v in resolved if v)
    if not counts:
        return requested
    ranked = sorted(counts, key=lambda m: (-counts[m], m))
    actual = ranked[0]
    if on_warning:
        if len(ranked) > 1:
            mixed = ", ".join(f"{m!r} ×{counts[m]}" for m in ranked)
            on_warning(f"Different {what}s ({mixed}); recording {actual!r}.")
        elif requested and actual != requested:
            on_warning(f"Requested {what} {requested!r}, ran {actual!r}.")
    return actual
