"""Saved-run, scoring, usage, activation, and run-comparison schemas."""

from __future__ import annotations

import hashlib
from collections import Counter
from collections.abc import Callable, Iterable, Iterator
from dataclasses import dataclass, field
from datetime import datetime
from enum import Enum
from typing import TYPE_CHECKING, Annotated, Any, Literal, TypeVar

from pydantic import BaseModel, Field, computed_field, model_validator

from caliper.backends import mcp_server_of

Count = Annotated[int, Field(ge=0)]
Seconds = Annotated[float, Field(ge=0, allow_inf_nan=False)]
Fraction = Annotated[float, Field(ge=0, le=1, allow_inf_nan=False)]
# Pre-#18 runs (era=None) used force-load; compare refuses cross-era diffs (docs/adr/0013).
ERA_INSTALL_AND_DISCOVER = "install-and-discover"
MCP_ABLATION_PREFIX = "mcp:"
HookPhase = Literal["setup", "cleanup"]
EffortSource = Literal["reported", "named", "config"]
_T = TypeVar("_T")

if TYPE_CHECKING:
    from functools import cached_property

    def _computed(fn: Callable[[Any], _T]) -> cached_property[_T]: ...
else:

    def _computed(fn: Callable[[Any], _T]) -> Any:
        return computed_field(property(fn))


def _sum_optional(values: Iterable[int | None]) -> int | None:
    present = [val for val in values if val is not None]
    return sum(present) if present else None


def _mcp_names(names: Iterable[str] | None) -> list[str]:
    pre = MCP_ABLATION_PREFIX
    return [name.removeprefix(pre) for name in names or () if name.startswith(pre)]


# Typed result of a single attempt (docs/adr/0001, docs/CONTEXT.md → Outcome).
class Outcome(str, Enum):
    PASS = "pass"
    TASK_FAIL = "task_fail"
    JUDGE_ERROR = "judge_error"
    INFRA_ERROR = "infra_error"
    TIMEOUT = "timeout"
    CHEAT = "cheat"
    NOT_CHECKED = "not_checked"

    @property
    def is_usable(self) -> bool:
        return self in (Outcome.PASS, Outcome.TASK_FAIL, Outcome.CHEAT)

    @property
    def is_execution_noise(self) -> bool:
        return self in (Outcome.JUDGE_ERROR, Outcome.INFRA_ERROR, Outcome.TIMEOUT)

    @property
    def is_activation_usable(self) -> bool:
        return self not in (Outcome.INFRA_ERROR, Outcome.TIMEOUT)


# Disjoint per-attempt token counts; all optional (docs/adr/0006).
class TokenUsage(BaseModel):
    input_tokens: Count | None = None
    output_tokens: Count | None = None
    cache_read_tokens: Count | None = None
    cache_creation_tokens: Count | None = None

    @_computed
    def total_tokens(self) -> int | None:
        return _sum_optional(getattr(self, name) for name in _TOKEN_FIELDS)

    @classmethod
    def merge(cls, usages: list[TokenUsage | None]) -> TokenUsage | None:
        if not (rows := [usage for usage in usages if usage is not None]):
            return None
        merged = {
            name: _sum_optional(getattr(row, name) for row in rows)
            for name in _TOKEN_FIELDS
        }
        return cls.model_validate(merged)


_TOKEN_FIELDS = tuple(TokenUsage.model_fields)


class FileSnapshot(BaseModel):
    content: str | None = None
    hash: str


class SkillSnapshot(BaseModel):
    name: str = ""
    path: str
    source_kind: str = "path"
    git_repo: str | None = None
    git_sha: str | None = None
    files: dict[str, FileSnapshot] = {}

    @property
    def content_digest(self) -> str:
        pairs = (f"{key}:{snap.hash}" for key, snap in sorted(self.files.items()))
        return hashlib.sha256("\n".join(pairs).encode()).hexdigest()


class TranscriptTurn(BaseModel):
    role: str
    content: str
    tool_name: str | None = None
    tool_input: dict | None = None
    tool_output: str | None = None
    duration_seconds: Seconds | None = None


class HookFailure(BaseModel):
    task_id: str
    attempt: int
    phase: HookPhase
    exit_code: int
    output: str = ""


class RunMeta(BaseModel):
    spec: str
    timestamp: datetime
    k: Annotated[int, Field(ge=1)]
    backend: str
    model: str | None = None
    effort: str | None = None
    effort_source: EffortSource | None = None
    era: str | None = None
    ablated: list[str] = []
    mcp_servers: list[str] | None = None
    user_customizations: bool = False
    loaded_user_customizations: list[str] | None = None
    judge_backend: str | None = None
    judge_model: str | None = None
    judge_effort: str | None = None
    judge_prompt_version: str | None = None
    cli_version: str | None = None
    judge_cli_version: str | None = None
    interrupted: bool = False
    hook_failures: list[HookFailure] = []

    @property
    def ablated_skills(self) -> list[str]:
        return [val for val in self.ablated if not val.startswith(MCP_ABLATION_PREFIX)]

    @property
    def ablated_servers(self) -> list[str]:
        return _mcp_names(self.ablated)


class AttemptRecord(BaseModel):
    attempt: int
    output: str
    duration_seconds: Seconds
    outcome: Outcome
    hook_failures: list[HookFailure] = []
    usage: TokenUsage | None = None
    transcript: list[TranscriptTurn] | None = None
    cheat_evidence: list[str] = []
    activated: list[str] | None = None
    activation_passed: bool | None = None
    builtin_activated: list[str] | None = None
    assert_passed: bool | None = None
    assert_evidence: str | None = None
    autorater_passed: bool | None = None
    autorater_reasoning: str | None = None
    autorater_script: str | None = None
    judge_seconds: Seconds | None = None
    # Wall-clock union of top-level tool calls; None = unmeasured (docs/adr/0050).
    tool_seconds: Seconds | None = None
    retries: Count = 0

    @property
    def activation_scored(self) -> bool:
        return self.outcome.is_activation_usable and self.activation_passed is not None

    @property
    def activation_observed(self) -> bool:
        return self.outcome.is_activation_usable and self.activated is not None

    @_computed
    def passed(self) -> bool:
        return self.outcome == Outcome.PASS

    @_computed
    def cheated(self) -> bool:
        return self.outcome == Outcome.CHEAT


# Raw per-attempt success rate over usable attempts (docs/adr/0007).
def success_rate(successes: int, usable: int) -> float | None:
    return successes / usable if usable > 0 else None


def pass_at_k(successes: int, usable: int) -> float | None:
    return None if usable <= 0 else 1.0 - (1.0 - successes / usable) ** usable


def pass_hat_k(successes: int, usable: int) -> float | None:
    return None if usable <= 0 else (successes / usable) ** usable


def rows_in_spec_order(declared: list[str] | None, seen: set[str]) -> list[str]:
    return [*(declared or ()), *sorted(seen - set(declared or ()))]


def _iter_attempts(task_results: list[TaskResult]) -> Iterator[AttemptRecord]:
    return (attempt for task in task_results for attempt in task.attempts)


@dataclass(frozen=True)
class PooledCount:
    successes: int
    usable: int
    tasks: int

    @classmethod
    def of(cls, pairs: list[tuple[int, int]]) -> PooledCount:
        return cls(sum(ok for ok, _ in pairs), sum(tot for _, tot in pairs), len(pairs))

    @property
    def rate(self) -> float | None:
        return success_rate(self.successes, self.usable)


class _OutcomeSummary:
    if TYPE_CHECKING:

        @property
        def outcomes(self) -> list[Outcome]: ...

    @_computed
    def successes(self) -> int:
        return self.outcomes.count(Outcome.PASS)

    @_computed
    def usable(self) -> int:
        return sum(outcome.is_usable for outcome in self.outcomes)

    @_computed
    def unusable(self) -> int:
        return sum(outcome.is_execution_noise for outcome in self.outcomes)

    @_computed
    def score(self) -> float | None:
        return success_rate(self.successes, self.usable)

    @_computed
    def pass_at_k(self) -> float | None:
        return pass_at_k(self.successes, self.usable)

    @_computed
    def pass_hat_k(self) -> float | None:
        return pass_hat_k(self.successes, self.usable)

    @property
    def trigger_only(self) -> bool:
        seen = set(self.outcomes)
        graded = {Outcome.PASS, Outcome.TASK_FAIL}
        return Outcome.NOT_CHECKED in seen and not (seen & graded)


@dataclass
class OutcomeCounts(_OutcomeSummary):
    outcomes: list[Outcome] = field(default_factory=list)

    def add(self, outcome: Outcome) -> None:
        self.outcomes.append(outcome)

    @property
    def completed(self) -> int:
        return len(self.outcomes)

    @property
    def unchecked(self) -> int:
        return self.outcomes.count(Outcome.NOT_CHECKED)

    @property
    def failed(self) -> int:
        return self.usable - self.successes

    @property
    def cheated(self) -> bool:
        return Outcome.CHEAT in self.outcomes


class TaskResult(BaseModel, _OutcomeSummary):
    task_id: str
    task_name: str
    attempts: list[AttemptRecord]
    activation_expected: list[str] | None = None
    expect: str | None = None
    prompt: str | None = None

    @property
    def outcomes(self) -> list[Outcome]:
        return [attempt.outcome for attempt in self.attempts]

    @property
    def counts(self) -> OutcomeCounts:
        return OutcomeCounts(self.outcomes)

    @_computed
    def activation_usable(self) -> int:
        return sum(att.activation_scored for att in self.attempts)

    @_computed
    def activation_successes(self) -> int:
        scored = [att for att in self.attempts if att.activation_scored]
        return sum(bool(att.activation_passed) for att in scored)

    @_computed
    def activation_score(self) -> float | None:
        return success_rate(self.activation_successes, self.activation_usable)

    @property
    def any_cheat(self) -> bool:
        return Outcome.CHEAT in self.outcomes

    def aborted(self, k: int) -> bool:
        return len(self.attempts) < k and self.score is None and not self.trigger_only

    @property
    def usage(self) -> UsageTotals:
        return UsageTotals.from_task_results([self])


class UsageTotals(BaseModel):
    input_tokens: int = 0
    output_tokens: int = 0
    cache_read_tokens: int = 0
    cache_creation_tokens: int = 0
    wall_seconds: float = 0.0
    attempts: int = 0
    tokens_reported: bool = False
    usable_tokens_reported: bool = False
    unusable_tokens: int = 0
    unusable_wall_seconds: float = 0.0
    unusable_attempts: int = 0
    judge_seconds: float = 0.0
    judged_attempts: int = 0
    tool_seconds: float = 0.0
    unusable_tool_seconds: float = 0.0
    tool_timed_attempts: int = 0
    usable_tool_timed_attempts: int = 0
    tool_timed_wall_seconds: float = 0.0
    retries: int = 0
    retried_attempts: int = 0

    @_computed
    def total_tokens(self) -> int:
        return self.prompt_tokens + self.output_tokens

    @_computed
    def prompt_tokens(self) -> int:
        return self.input_tokens + self.cache_read_tokens + self.cache_creation_tokens

    @_computed
    def usable_attempts(self) -> int:
        return self.attempts - self.unusable_attempts

    @_computed
    def usable_wall_seconds(self) -> float:
        return self.wall_seconds - self.unusable_wall_seconds

    @_computed
    def tokens_per_attempt(self) -> int | None:
        if not self.usable_tokens_reported or not self.usable_attempts:
            return None
        return (self.total_tokens - self.unusable_tokens) // self.usable_attempts

    @_computed
    def wall_per_attempt(self) -> float | None:
        return self.usable_wall_seconds / cnt if (cnt := self.usable_attempts) else None

    @_computed
    def judge_per_attempt(self) -> float | None:
        return self.judge_seconds / cnt if (cnt := self.judged_attempts) else None

    @_computed
    def usable_tool_seconds(self) -> float:
        return self.tool_seconds - self.unusable_tool_seconds

    @_computed
    def tool_per_attempt(self) -> float | None:
        return (
            self.usable_tool_seconds / cnt
            if (cnt := self.usable_tool_timed_attempts)
            else None
        )

    @_computed
    def tool_share(self) -> float | None:
        return (
            min(1.0, self.tool_seconds / wall)
            if self.tool_timed_attempts and (wall := self.tool_timed_wall_seconds) > 0
            else None
        )

    @classmethod
    def from_task_results(cls, task_results: list[TaskResult]) -> UsageTotals:
        out = cls()
        for att in _iter_attempts(task_results):
            out.attempts += 1
            out.wall_seconds += att.duration_seconds
            out.retries += att.retries
            out.retried_attempts += bool(att.retries)
            out.judge_seconds += att.judge_seconds or 0.0
            out.judged_attempts += att.judge_seconds is not None
            noise = att.outcome.is_execution_noise
            out.unusable_attempts += noise
            out.unusable_wall_seconds += att.duration_seconds if noise else 0.0
            if att.tool_seconds is not None:
                out.tool_seconds += att.tool_seconds
                out.tool_timed_attempts += 1
                out.tool_timed_wall_seconds += att.duration_seconds
                out.unusable_tool_seconds += att.tool_seconds if noise else 0.0
                out.usable_tool_timed_attempts += not noise
            if (usage := att.usage) is None or usage.total_tokens is None:
                continue
            out.tokens_reported = True
            out.usable_tokens_reported |= not noise
            out.unusable_tokens += usage.total_tokens if noise else 0
            for name in _TOKEN_FIELDS:
                setattr(out, name, getattr(out, name) + (getattr(usage, name) or 0))
        return out


class TaskScore(BaseModel):
    task_id: str
    task_name: str
    k: Count
    successes: Count
    score: Fraction | None


class SkillActivationStats(BaseModel):
    skill: str
    total: Count = 0
    expected: Count
    fired: Count
    hits: Count

    @_computed
    def recall(self) -> float | None:
        return success_rate(self.hits, self.expected)

    @_computed
    def precision(self) -> float | None:
        return success_rate(self.hits, self.fired)

    @_computed
    def opportunities(self) -> int:
        return max(self.total - self.expected, 0)

    @_computed
    def unwanted(self) -> int:
        return self.fired - self.hits

    @_computed
    def unwanted_rate(self) -> float | None:
        return success_rate(self.unwanted, self.opportunities)


class AggregateScore(BaseModel):
    avg_score: Fraction
    scored_tasks: Count = 0
    per_task: list[TaskScore]
    avg_activation_score: Fraction | None = None
    activation_tasks: Count = 0
    activation_asserted: Count = 0
    activation_per_skill: list[SkillActivationStats] = []

    @classmethod
    def from_task_results(
        cls, task_results: list[TaskResult], k: int, declared: list[str] | None = None
    ) -> AggregateScore:
        """Build execution and activation scoreboards (docs/adr/0007, docs/adr/0014)."""
        per_task = [
            TaskScore(
                task_id=row.task_id,
                task_name=row.task_name,
                k=k,
                successes=row.successes,
                score=row.score,
            )
            for row in task_results
        ]
        scored = [row.score for row in per_task if row.score is not None]
        act = [val for row in task_results if (val := row.activation_score) is not None]
        asserted = [row for row in task_results if row.activation_expected is not None]
        pairs = [
            (set(row.activation_expected or ()), set(att.activated or ()))
            for row in asserted
            for att in row.attempts
            if att.activation_scored
        ]
        expected = Counter(name for wanted, _ in pairs for name in wanted)
        fired = Counter(name for _, seen in pairs for name in seen)
        hits = Counter(name for wanted, seen in pairs for name in wanted & seen)
        per_skill = [
            SkillActivationStats(
                skill=name,
                total=len(pairs),
                expected=expected[name],
                fired=fired[name],
                hits=hits[name],
            )
            for name in rows_in_spec_order(declared, set(expected) | set(fired))
        ]
        return cls(
            avg_score=sum(scored) / len(scored) if scored else 0.0,
            scored_tasks=len(scored),
            per_task=per_task,
            avg_activation_score=sum(act) / len(act) if act else None,
            activation_tasks=len(act),
            activation_asserted=len(asserted),
            activation_per_skill=per_skill,
        )

    @model_validator(mode="before")
    def _legacy_scored_tasks(cls, data: object) -> object:
        if not isinstance(data, dict) or "scored_tasks" in data:
            return data
        scores = [
            row.get("score") if isinstance(row, dict) else getattr(row, "score", None)
            for row in (data.get("per_task") or ())
        ]
        return {**data, "scored_tasks": sum(score is not None for score in scores)}

    @property
    def measured(self) -> bool:
        return self.scored_tasks > 0


# Unasserted activation counts per skill (docs/adr/0015).
@dataclass(frozen=True)
class ObservedActivation:
    skill: str
    fired: int
    observed: int

    @classmethod
    def _tally(cls, tasks: list[TaskResult], attr: str) -> tuple[Counter[str], int]:
        ok = [att for att in _iter_attempts(tasks) if att.outcome.is_activation_usable]
        sets = [val for att in ok if (val := getattr(att, attr)) is not None]
        return Counter(name for names in sets for name in names), len(sets)

    @classmethod
    def from_task_results(
        cls, tasks: list[TaskResult], declared: list[str] | None = None
    ) -> list[ObservedActivation]:
        fired, obs = cls._tally(tasks, "activated")
        names = rows_in_spec_order(declared, set(fired))
        return [cls(name, fired[name], obs) for name in names]

    @classmethod
    def builtin_from_task_results(
        cls, tasks: list[TaskResult]
    ) -> list[ObservedActivation]:
        fired, obs = cls._tally(tasks, "builtin_activated")
        order = sorted(fired, key=lambda name: (-fired[name], name))
        return [cls(name, fired[name], obs) for name in order]


@dataclass(frozen=True)
class McpUsage:
    server: str
    declared: bool
    used: int
    observed: int
    calls: int
    tool_seconds: float | None = None

    @classmethod
    def from_run_results(cls, results: RunResults) -> list[McpUsage]:
        decl = list(results.run.mcp_servers or ())
        user = _mcp_names(results.run.loaded_user_customizations)
        servers = list(dict.fromkeys([*decl, *user]))
        used, calls, obs = Counter[str](), Counter[str](), 0
        seconds: dict[str, float] = {}
        for att in _iter_attempts(results.task_results):
            if att.transcript is None or not att.outcome.is_activation_usable:
                continue
            obs += 1
            # Count tool_use only: some harnesses repeat tool_name on tool_result.
            seen: set[str] = set()
            for turn in att.transcript:
                tool = turn.tool_name if turn.role == "tool_use" else None
                if tool and (srv := mcp_server_of(tool, servers, results.run.backend)):
                    calls[srv] += 1
                    seen.add(srv)
                    if turn.duration_seconds is not None:
                        seconds[srv] = seconds.get(srv, 0.0) + turn.duration_seconds
            used.update(seen)
        return [
            cls(srv, srv in decl, used[srv], obs, calls[srv], seconds.get(srv))
            for srv in servers
        ]


# Per-call sums across all transcripts, including timeouts (docs/adr/0050).
@dataclass(frozen=True)
class ToolUsage:
    tool: str
    calls: int
    timed_calls: int
    total_seconds: float

    @property
    def avg_seconds(self) -> float | None:
        return self.total_seconds / self.timed_calls if self.timed_calls else None

    @classmethod
    def from_run_results(cls, results: RunResults) -> list[ToolUsage]:
        calls, timed = Counter[str](), Counter[str]()
        totals: dict[str, float] = {}
        for att in _iter_attempts(results.task_results):
            if att.transcript is None:
                continue
            for turn in att.transcript:
                if turn.role != "tool_use" or not turn.tool_name:
                    continue
                calls[turn.tool_name] += 1
                if turn.duration_seconds is not None:
                    timed[turn.tool_name] += 1
                    totals[turn.tool_name] = (
                        totals.get(turn.tool_name, 0.0) + turn.duration_seconds
                    )
        rows = [
            cls(tool, calls[tool], count, totals[tool]) for tool, count in timed.items()
        ]
        return sorted(rows, key=lambda row: (-row.total_seconds, row.tool))


class RunResults(BaseModel):
    run: RunMeta
    skill_snapshots: list[SkillSnapshot] = []
    task_results: list[TaskResult]
    aggregate: AggregateScore

    @property
    def usage(self) -> UsageTotals:
        return UsageTotals.from_task_results(self.task_results)

    @property
    def trigger_only(self) -> bool:
        return bool(self.task_results) and all(
            row.trigger_only for row in self.task_results
        )

    @property
    def pooled_success(self) -> PooledCount:
        tasks = [row for row in self.task_results if row.score is not None]
        return PooledCount.of([(row.successes, row.usable) for row in tasks])

    @property
    def pooled_activation(self) -> PooledCount:
        tasks = [row for row in self.task_results if row.activation_score is not None]
        pairs = [(row.activation_successes, row.activation_usable) for row in tasks]
        return PooledCount.of(pairs)

    @property
    def noise_counts(self) -> dict[Outcome, int]:
        outcomes = (att.outcome for att in _iter_attempts(self.task_results))
        counts = Counter(out for out in outcomes if out.is_execution_noise)
        return dict(sorted(counts.items(), key=lambda kv: kv[0].value))


class TaskComparison(BaseModel):
    task_name: str
    a_score: float | None
    b_score: float | None
    delta: float | None
    regression: bool
    a_outcomes: list[Outcome]
    b_outcomes: list[Outcome]
    a_activation: float | None = None
    b_activation: float | None = None
    activation_delta: float | None = None
    activation_regression: bool = False

    @property
    def a_counts(self) -> OutcomeCounts:
        return OutcomeCounts(list(self.a_outcomes))

    @property
    def b_counts(self) -> OutcomeCounts:
        return OutcomeCounts(list(self.b_outcomes))

    @property
    def probe(self) -> bool:
        return self.a_counts.trigger_only and self.b_counts.trigger_only


# Neighbourhood member whose text differs between runs (docs/CONTEXT.md → Skill drift).
class SkillDriftRecord(BaseModel):
    name: str
    source_kind: str
    a_ref: str
    b_ref: str

    @property
    def message(self) -> str:
        ref = f"{self.a_ref} → {self.b_ref}"
        git = f"git source, {ref}; pin `ref:` to hold it fixed"
        detail = git if self.source_kind == "git" else f"path, {ref}"
        return f"{self.name} changed between runs — {detail}"


class RunComparison(BaseModel):
    a: RunMeta
    b: RunMeta
    a_label: str | None = None
    b_label: str | None = None
    a_skills: list[str] = []
    b_skills: list[str] = []
    matched: list[TaskComparison]
    unmatched_a: list[str]
    unmatched_b: list[str]
    k_mismatch: bool
    spec_mismatch: bool
    neighbourhood_mismatch: bool = False
    mcp_mismatch: bool = False
    user_customizations_mismatch: bool = False
    cross_backend_user_customizations: bool = False
    judge_mismatch: bool = False
    skill_drift: list[SkillDriftRecord] = []
    warnings: list[str]
    a_usage: UsageTotals
    b_usage: UsageTotals

    @property
    def comparable(self) -> list[TaskComparison]:
        return [tc for tc in self.matched if None not in (tc.a_score, tc.b_score)]

    @property
    def activation_comparable(self) -> list[TaskComparison]:
        return [
            tc for tc in self.matched if None not in (tc.a_activation, tc.b_activation)
        ]

    def _avg(self, items: list[TaskComparison], attr: str) -> float | None:
        vals: list[float] = [getattr(tc, attr) for tc in items]
        return sum(vals) / len(vals) if vals else None

    @_computed
    def a_matched_avg(self) -> float:
        return self._avg(self.comparable, "a_score") or 0.0

    @_computed
    def b_matched_avg(self) -> float:
        return self._avg(self.comparable, "b_score") or 0.0

    @_computed
    def aggregate_delta(self) -> float:
        return self.b_matched_avg - self.a_matched_avg

    def _pooled(self, attr: str) -> PooledCount:
        counts = [getattr(tc, attr) for tc in self.comparable]
        return PooledCount.of([(cnt.successes, cnt.usable) for cnt in counts])

    @property
    def a_pooled(self) -> PooledCount:
        return self._pooled("a_counts")

    @property
    def b_pooled(self) -> PooledCount:
        return self._pooled("b_counts")

    @_computed
    def a_matched_activation_avg(self) -> float | None:
        return self._avg(self.activation_comparable, "a_activation")

    @_computed
    def b_matched_activation_avg(self) -> float | None:
        return self._avg(self.activation_comparable, "b_activation")

    @_computed
    def aggregate_activation_delta(self) -> float | None:
        a_avg, b_avg = self.a_matched_activation_avg, self.b_matched_activation_avg
        return None if a_avg is None or b_avg is None else b_avg - a_avg

    @_computed
    def regressions(self) -> list[str]:
        return [tc.task_name for tc in self.matched if tc.regression]

    @_computed
    def has_regression(self) -> bool:
        return bool(self.regressions)

    @_computed
    def activation_regressions(self) -> list[str]:
        return [tc.task_name for tc in self.matched if tc.activation_regression]

    @_computed
    def has_activation_regression(self) -> bool:
        return bool(self.activation_regressions)

    @_computed
    def unmeasured(self) -> list[str]:
        return [
            tc.task_name
            for tc in self.matched
            if not tc.probe and None in (tc.a_score, tc.b_score)
        ]

    @_computed
    def token_delta(self) -> int:
        return self.b_usage.total_tokens - self.a_usage.total_tokens

    @_computed
    def wall_delta(self) -> float:
        return self.b_usage.wall_seconds - self.a_usage.wall_seconds

    # Cost delta only; None unless both sides timed, never a regression (docs/adr/0050).
    @_computed
    def tool_delta(self) -> float | None:
        if not (self.a_usage.tool_timed_attempts and self.b_usage.tool_timed_attempts):
            return None
        return self.b_usage.tool_seconds - self.a_usage.tool_seconds
