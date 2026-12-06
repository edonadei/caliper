"""Retry throttled invocations and fold them into one attempt (docs/adr/0019, docs/adr/0030)."""

from __future__ import annotations

import random
from collections.abc import Callable
from dataclasses import dataclass, replace
from typing import NamedTuple, TypeVar

from caliper import cancel
from caliper.harness.base import AttemptResult
from caliper.harness.refusal import CliRefusal, RefusalKind
from caliper.schema.results import TokenUsage

_Result = TypeVar("_Result")


class SpendingCapReached(RuntimeError):
    """Account budget exhausted — fatal for the run, not retried."""


@dataclass(frozen=True)
class RetryPolicy:
    max_retries: int = 2
    base_delay_seconds: float = 2.0
    jitter: float = 0.25

    def delay_for(self, retry_index: int) -> float:
        base = self.base_delay_seconds * (2**retry_index)
        return base * (1 + random.random() * self.jitter)


def merge(runs: list[AttemptResult]) -> AttemptResult:
    """Fold retried invocations: last status, non-salvaged prior turns, summed cost/time."""
    if len(runs) == 1:
        return runs[0]
    earlier = [turn for run in runs[:-1] if not run.salvaged for turn in run.transcript]
    tools = [run.tool_seconds for run in runs if run.tool_seconds is not None]
    return replace(
        runs[-1],
        transcript=[*earlier, *runs[-1].transcript],
        duration_seconds=sum(run.duration_seconds for run in runs),
        tool_seconds=sum(tools) if tools else None,
        usage=TokenUsage.merge([run.usage for run in runs]),
    )


class RetriedInvocation(NamedTuple):
    result: AttemptResult
    retries: int


def invoke_with_retry(
    invoke: Callable[[], AttemptResult], policy: RetryPolicy | None = None
) -> RetriedInvocation:
    runs = invoke_through_throttles(
        invoke, lambda res: None if res.timed_out else res.refusal, policy
    )
    return RetriedInvocation(merge(runs), len(runs) - 1)


def invoke_through_throttles(
    invoke: Callable[[], _Result],
    refusal_of: Callable[[_Result], CliRefusal | None],
    policy: RetryPolicy | None = None,
) -> list[_Result]:
    policy = policy or RetryPolicy()
    sleep = cancel.sleep_unless_stopped
    runs: list[_Result] = []
    for attempt in range(policy.max_retries + 1):
        runs.append(result := invoke())
        refusal = refusal_of(result)
        if refusal and refusal.kind is RefusalKind.SPENDING_CAP:
            msg = f"Provider spending cap or usage limit reached:\n\n  {refusal.message[:300]}"
            raise SpendingCapReached(msg)
        if not refusal or refusal.kind is not RefusalKind.THROTTLE:
            break
        if attempt < policy.max_retries and sleep(policy.delay_for(attempt)):
            break
    return runs
