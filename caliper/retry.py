"""Retry throttled invocations and fold them into one attempt (docs/adr/0019, docs/adr/0030)."""

from __future__ import annotations

import random
from collections.abc import Callable
from dataclasses import dataclass, replace
from typing import TypeVar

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


def merge(invocations: list[AttemptResult]) -> AttemptResult:
    """Fold retried invocations: last status, non-salvaged prior turns, summed cost/time."""
    last = invocations[-1]
    if len(invocations) == 1:
        return last
    earlier = [
        turn for inv in invocations[:-1] if not inv.salvaged for turn in inv.transcript
    ]
    return replace(
        last,
        transcript=[*earlier, *last.transcript],
        duration_seconds=sum(inv.duration_seconds for inv in invocations),
        usage=TokenUsage.merge([inv.usage for inv in invocations]),
    )


@dataclass(frozen=True)
class RetriedInvocation:
    result: AttemptResult
    retries: int


def invoke_with_retry(
    invoke: Callable[[], AttemptResult], policy: RetryPolicy | None = None
) -> RetriedInvocation:
    invocations = invoke_through_throttles(
        invoke, lambda result: None if result.timed_out else result.refusal, policy
    )
    return RetriedInvocation(merge(invocations), retries=len(invocations) - 1)


def invoke_through_throttles(
    invoke: Callable[[], _Result],
    refusal_of: Callable[[_Result], CliRefusal | None],
    policy: RetryPolicy | None = None,
) -> list[_Result]:
    policy = policy or RetryPolicy()
    invocations: list[_Result] = []
    for retry_index in range(policy.max_retries + 1):
        result = invoke()
        invocations.append(result)
        refusal = refusal_of(result)
        if refusal is not None and refusal.kind is RefusalKind.SPENDING_CAP:
            raise SpendingCapReached(
                f"Provider spending cap or usage limit reached:\n\n  {refusal.message[:300]}"
            )
        if refusal is None or refusal.kind is not RefusalKind.THROTTLE:
            break
        if retry_index < policy.max_retries and cancel.sleep_unless_stopped(
            policy.delay_for(retry_index)
        ):
            break
    return invocations
