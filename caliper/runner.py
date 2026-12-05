"""Evaluation runner: attempt scheduling, hooks, cancellation, and result assembly."""

from __future__ import annotations

from collections import Counter
from collections.abc import Callable, Iterable
from concurrent.futures import ThreadPoolExecutor
from contextlib import suppress
from dataclasses import dataclass
from datetime import datetime, timezone
from operator import attrgetter
from pathlib import Path

from caliper import activation, cancel, environment, retry, sandbox, skillfetch, workdir
from caliper.attempt import AssembledAttempt, SetupFailed, assemble_attempt
from caliper.harness.base import HarnessBackend, HarnessConfigurationError
from caliper.harness.mcp import McpPreflightInterrupted
from caliper.judge.base import Judge
from caliper.schema import results as rs
from caliper.schema import spec as sp
from caliper.skillsnapshot import snapshot_skill

_FAIL_FAST_OUTCOMES = {rs.Outcome.INFRA_ERROR, rs.Outcome.TIMEOUT}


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

    refs = env.base.skill_refs
    skill_names = [r.name for r in refs]
    judged = any(t.expect for t in spec.tasks)
    cli_version = harness.cli_version()
    judge_cli_version = judge.cli_version() if judged else None
    spec_dir = spec_path.resolve().parent
    snapshots = [snapshot_skill(r, env.base.forbidden_files) for r in refs]
    box = sandbox.SpecSandbox.from_spec(spec, spec_path)
    detector = activation.ActivationDetector(skill_names, harness.activation_tool_names)
    fatal, hooks = list[Exception](), list[rs.HookFailure]()

    def run_one(task: sp.TaskSpec, num: int) -> AssembledAttempt | None:
        if cancel.requested():
            return None
        failures: list[rs.HookFailure] = []

        def run_hook(wd: workdir.AttemptWorkdir, phase: rs.HookPhase) -> str | None:
            cmd: str | None = getattr(task, phase)
            if not cmd or (step := wd.run_shell(phase, cmd)).ok:
                return None
            fail = rs.HookFailure(
                task_id=task.id,
                attempt=num,
                phase=phase,
                exit_code=step.exit_code,
                output=step.output[-4000:],
            )
            failures.append(fail)
            if (secs := step.timed_out_after) is not None:
                return f"{phase} timed out after {secs}s"
            return f"{phase} exited {step.exit_code}"

        try:
            with workdir.AttemptWorkdir(spec_dir) as wd:
                try:
                    if reason := run_hook(wd, "setup"):
                        ended, retries = SetupFailed(reason), 0
                    elif cancel.requested():
                        return None
                    else:
                        inv = retry.invoke_with_retry(
                            lambda: harness.run(env.context(task, num, wd))
                        )
                        ended, retries = inv.result, inv.retries
                    assembled = assemble_attempt(
                        ended,
                        attempt=num,
                        task=task,
                        workdir=wd,
                        expected_activation=env.expected_activation(task),
                        activation=detector,
                        sandbox=box,
                        judge=judge,
                        retries=retries,
                        history=env.histories.get(task.id),
                    )
                finally:
                    with suppress(workdir.StepCancelled):
                        run_hook(wd, "cleanup")
                    hooks.extend(failures)
        except (McpPreflightInterrupted, workdir.StepCancelled):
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
        items, streak = list[AssembledAttempt](), 0
        for num in nums:
            if (item := run_one(task, num)) is None:
                break
            items.append(item)
            out = item.record.outcome
            if out in _FAIL_FAST_OUTCOMES or not out.is_execution_noise:
                streak = streak + 1 if out in _FAIL_FAST_OUTCOMES else 0
            if fail_fast_unusable and streak >= fail_fast_unusable:
                break
        return items

    def pick(req: str | None, vals, what: str = "model", pfx: str = "") -> str | None:
        counts = Counter(v for v in vals if v)
        if not counts:
            return req
        ranked = sorted(counts, key=lambda val: (-counts[val], val))
        actual = ranked[0]
        if on_warning and len(ranked) > 1:
            mixed = ", ".join(f"{val!r} ×{counts[val]}" for val in ranked)
            on_warning(f"{pfx}Different {what}s ({mixed}); recording {actual!r}.")
        elif on_warning and req and actual != req:
            on_warning(f"{pfx}Requested {what} {req!r}, ran {actual!r}.")
        return actual

    collected: dict[str, list[AssembledAttempt]] = {t.id: [] for t in spec.tasks}
    ks = range(1, k + 1)
    batches = [ks] if fail_fast_unusable > 0 else [(n,) for n in ks]
    jobs = [(t, ns) for ns in batches for t in spec.tasks]
    with ThreadPoolExecutor(max_workers=workers) as pool:
        for tid, fut in [(t.id, pool.submit(run_attempts, t, ns)) for t, ns in jobs]:
            collected[tid].extend(fut.result())

    task_results: list[rs.TaskResult] = []
    for task in sorted(spec.tasks, key=attrgetter("id")):
        recs = sorted((a.record for a in collected[task.id]), key=attrgetter("attempt"))
        res = rs.TaskResult(
            task_id=task.id,
            task_name=task.name,
            attempts=recs,
            activation_expected=env.expected_activation(task),
            expect=task.expect,
            prompt=task.prompt,
        )
        if on_task_done and len(recs) < k:
            on_task_done(res)
        task_results.append(res)

    ran = [a for group in collected.values() for a in group]
    efforts = [(a.effort, a.effort_source) for a in ran if a.effort and a.effort_source]
    effort = pick(harness.effort, (lvl for lvl, _ in efforts), "effort")
    effort_src: rs.EffortSource | None = "named" if harness.effort else None
    if efforts:
        srcs = (src for lvl, src in efforts if lvl == effort)
        effort_src = min(srcs, key=("reported", "named", "config").index)
    customs = [cust for a in ran if (cust := a.loaded_user_customizations) is not None]
    loaded = sorted({name for ns in customs for name in ns}) if customs else None
    hooks.sort(key=lambda fail: (fail.task_id, fail.attempt, fail.phase != "setup"))
    meta = rs.RunMeta(
        spec=sp.spec_name(spec_path),
        timestamp=datetime.now(tz=timezone.utc),
        k=k,
        backend=harness.name,
        model=pick(harness.model, (a.resolved_model for a in ran)),
        effort=effort,
        effort_source=effort_src,
        judge_backend=judge.backend,
        judge_effort=judge.effort,
        judge_model=pick(judge.model, (a.judge_model for a in ran), pfx="Judge: "),
        judge_prompt_version=judge.prompt_version if judged else None,
        cli_version=cli_version,
        judge_cli_version=judge_cli_version,
        era=rs.ERA_INSTALL_AND_DISCOVER,
        ablated=env.ablated,
        mcp_servers=sorted(env.base.mcp_servers or {}),
        user_customizations=env.base.user_customizations,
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
