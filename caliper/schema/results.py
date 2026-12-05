"""Saved-run, scoring, usage, activation, and run-comparison schemas."""

from __future__ import annotations

import hashlib
from collections import Counter
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from datetime import datetime
from enum import Enum
from typing import Annotated, Literal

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
_TOKEN_FIELDS = (
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
)


class Outcome(str, Enum):
    """Typed result of a single attempt (docs/adr/0001, docs/CONTEXT.md → Outcome)."""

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


class TokenUsage(BaseModel):
    """Disjoint per-attempt token counts; all optional (docs/adr/0006)."""

    input_tokens: Count | None = None
    output_tokens: Count | None = None
    cache_read_tokens: Count | None = None
    cache_creation_tokens: Count | None = None

    @computed_field
    @property
    def total_tokens(self) -> int | None:
        vals = [
            val for field in _TOKEN_FIELDS if (val := getattr(self, field)) is not None
        ]
        return sum(vals) if vals else None

    @classmethod
    def merge(cls, usages: list[TokenUsage | None]) -> TokenUsage | None:
        reported = [usage for usage in usages if usage is not None]
        if not reported:
            return None
        return cls.model_validate(
            {
                name: sum(vals)
                if (
                    vals := [
                        val
                        for usage in reported
                        if (val := getattr(usage, name)) is not None
                    ]
                )
                else None
                for name in _TOKEN_FIELDS
            }
        )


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
        raw = "\n".join(
            f"{rel}:{snap.hash}" for rel, snap in sorted(self.files.items())
        )
        return hashlib.sha256(raw.encode()).hexdigest()


class TranscriptTurn(BaseModel):
    role: str
    content: str
    tool_name: str | None = None
    tool_input: dict | None = None
    tool_output: str | None = None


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
        return [
            name for name in self.ablated if not name.startswith(MCP_ABLATION_PREFIX)
        ]

    @property
    def ablated_servers(self) -> list[str]:
        prefix = MCP_ABLATION_PREFIX
        return [
            name.removeprefix(prefix)
            for name in self.ablated
            if name.startswith(prefix)
        ]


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
    retries: Count = 0

    @property
    def activation_scored(self) -> bool:
        return self.outcome.is_activation_usable and self.activation_passed is not None

    @property
    def activation_observed(self) -> bool:
        return self.outcome.is_activation_usable and self.activated is not None

    @computed_field
    @property
    def passed(self) -> bool:
        return self.outcome == Outcome.PASS

    @computed_field
    @property
    def cheated(self) -> bool:
        return self.outcome == Outcome.CHEAT


def _div(numerator: float, denominator: int) -> float | None:
    return numerator / denominator if denominator > 0 else None


def success_rate(successes: int, usable: int) -> float | None:
    """Raw per-attempt success rate over usable attempts (docs/adr/0007)."""
    return _div(successes, usable)


def pass_at_k(successes: int, usable: int) -> float | None:
    rate = success_rate(successes, usable)
    return None if rate is None else 1.0 - (1.0 - rate) ** usable


def pass_hat_k(successes: int, usable: int) -> float | None:
    rate = success_rate(successes, usable)
    return None if rate is None else rate**usable


def rows_in_spec_order(declared: list[str] | None, seen: set[str]) -> list[str]:
    names = list(declared or ())
    return names + sorted(seen - set(names))


def mean_rate(rates: list[float]) -> float:
    return sum(rates) / len(rates) if rates else 0.0


def _iter_attempts(task_results: list[TaskResult]) -> Iterator[AttemptRecord]:
    return (attempt for task in task_results for attempt in task.attempts)


@dataclass(frozen=True)
class PooledCount:
    successes: int
    usable: int
    tasks: int

    @classmethod
    def of(cls, pairs: list[tuple[int, int]]) -> PooledCount:
        return cls(
            sum(succ for succ, _ in pairs),
            sum(usable for _, usable in pairs),
            len(pairs),
        )

    @property
    def rate(self) -> float | None:
        return success_rate(self.successes, self.usable)


@dataclass
class OutcomeCounts:
    outcomes: list[Outcome] = field(default_factory=list)

    def add(self, outcome: Outcome) -> None:
        self.outcomes.append(outcome)

    @property
    def completed(self) -> int:
        return len(self.outcomes)

    @property
    def successes(self) -> int:
        return self.outcomes.count(Outcome.PASS)

    @property
    def usable(self) -> int:
        return sum(outcome.is_usable for outcome in self.outcomes)

    @property
    def unusable(self) -> int:
        return sum(outcome.is_execution_noise for outcome in self.outcomes)

    @property
    def unchecked(self) -> int:
        return self.outcomes.count(Outcome.NOT_CHECKED)

    @property
    def failed(self) -> int:
        return self.usable - self.successes

    @property
    def cheated(self) -> bool:
        return Outcome.CHEAT in self.outcomes

    @property
    def score(self) -> float | None:
        return success_rate(self.successes, self.usable)

    @property
    def pass_at_k(self) -> float | None:
        return pass_at_k(self.successes, self.usable)

    @property
    def pass_hat_k(self) -> float | None:
        return pass_hat_k(self.successes, self.usable)

    @property
    def trigger_only(self) -> bool:
        return Outcome.NOT_CHECKED in self.outcomes and not (
            {Outcome.PASS, Outcome.TASK_FAIL} & set(self.outcomes)
        )


class TaskResult(BaseModel):
    task_id: str
    task_name: str
    attempts: list[AttemptRecord]
    activation_expected: list[str] | None = None
    expect: str | None = None
    prompt: str | None = None

    @property
    def counts(self) -> OutcomeCounts:
        return OutcomeCounts([attempt.outcome for attempt in self.attempts])

    @computed_field
    @property
    def successes(self) -> int:
        return self.counts.successes

    @computed_field
    @property
    def unusable(self) -> int:
        return self.counts.unusable

    @computed_field
    @property
    def usable(self) -> int:
        return self.counts.usable

    @computed_field
    @property
    def score(self) -> float | None:
        return self.counts.score

    @computed_field
    @property
    def pass_at_k(self) -> float | None:
        return self.counts.pass_at_k

    @computed_field
    @property
    def pass_hat_k(self) -> float | None:
        return self.counts.pass_hat_k

    @computed_field
    @property
    def activation_usable(self) -> int:
        return sum(att.activation_scored for att in self.attempts)

    @computed_field
    @property
    def activation_successes(self) -> int:
        return sum(
            att.activation_scored and bool(att.activation_passed)
            for att in self.attempts
        )

    @computed_field
    @property
    def activation_score(self) -> float | None:
        return success_rate(self.activation_successes, self.activation_usable)

    @property
    def trigger_only(self) -> bool:
        return self.counts.trigger_only

    @property
    def any_cheat(self) -> bool:
        return self.counts.cheated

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
    retries: int = 0
    retried_attempts: int = 0

    @computed_field
    @property
    def total_tokens(self) -> int:
        return self.prompt_tokens + self.output_tokens

    @computed_field
    @property
    def prompt_tokens(self) -> int:
        return self.input_tokens + self.cache_read_tokens + self.cache_creation_tokens

    @computed_field
    @property
    def usable_attempts(self) -> int:
        return self.attempts - self.unusable_attempts

    @computed_field
    @property
    def usable_wall_seconds(self) -> float:
        return self.wall_seconds - self.unusable_wall_seconds

    @computed_field
    @property
    def tokens_per_attempt(self) -> int | None:
        if not self.usable_tokens_reported or not self.usable_attempts:
            return None
        return (self.total_tokens - self.unusable_tokens) // self.usable_attempts

    @computed_field
    @property
    def wall_per_attempt(self) -> float | None:
        return _div(self.usable_wall_seconds, self.usable_attempts)

    @computed_field
    @property
    def judge_per_attempt(self) -> float | None:
        return _div(self.judge_seconds, self.judged_attempts)

    @classmethod
    def from_task_results(cls, task_results: list[TaskResult]) -> UsageTotals:
        totals = cls()
        for att in _iter_attempts(task_results):
            totals.attempts += 1
            totals.wall_seconds += att.duration_seconds
            totals.retries += att.retries
            totals.retried_attempts += bool(att.retries)
            if att.judge_seconds is not None:
                totals.judge_seconds += att.judge_seconds
                totals.judged_attempts += 1
            noise = att.outcome.is_execution_noise
            if noise:
                totals.unusable_attempts += 1
                totals.unusable_wall_seconds += att.duration_seconds
            if (usage := att.usage) is None or usage.total_tokens is None:
                continue
            totals.tokens_reported = True
            totals.usable_tokens_reported |= not noise
            for name in _TOKEN_FIELDS:
                setattr(
                    totals, name, getattr(totals, name) + (getattr(usage, name) or 0)
                )
            if noise:
                totals.unusable_tokens += usage.total_tokens
        return totals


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

    @computed_field
    @property
    def recall(self) -> float | None:
        return success_rate(self.hits, self.expected)

    @computed_field
    @property
    def precision(self) -> float | None:
        return success_rate(self.hits, self.fired)

    @computed_field
    @property
    def opportunities(self) -> int:
        return max(self.total - self.expected, 0)

    @computed_field
    @property
    def unwanted(self) -> int:
        return self.fired - self.hits

    @computed_field
    @property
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
                task_id=task.task_id,
                task_name=task.task_name,
                k=k,
                successes=task.successes,
                score=task.score,
            )
            for task in task_results
        ]
        scored = [row.score for row in per_task if row.score is not None]
        act = [
            task.activation_score
            for task in task_results
            if task.activation_score is not None
        ]
        expected: Counter[str] = Counter()
        fired: Counter[str] = Counter()
        hits: Counter[str] = Counter()
        scored_acts = [
            (set(task.activation_expected), set(att.activated or ()))
            for task in task_results
            if task.activation_expected is not None
            for att in task.attempts
            if att.activation_scored
        ]
        for wanted, observed in scored_acts:
            expected.update(wanted)
            fired.update(observed)
            hits.update(wanted & observed)
        per_skill = [
            SkillActivationStats(
                skill=name,
                total=len(scored_acts),
                expected=expected[name],
                fired=fired[name],
                hits=hits[name],
            )
            for name in rows_in_spec_order(declared, set(expected) | set(fired))
        ]
        return cls(
            avg_score=mean_rate(scored),
            scored_tasks=len(scored),
            per_task=per_task,
            avg_activation_score=mean_rate(act) if act else None,
            activation_tasks=len(act),
            activation_asserted=sum(
                task.activation_expected is not None for task in task_results
            ),
            activation_per_skill=per_skill,
        )

    @model_validator(mode="before")
    @classmethod
    def _count_scored_tasks_of_a_legacy_run(cls, data: object) -> object:
        if not isinstance(data, dict) or "scored_tasks" in data:
            return data
        scored = sum(
            (row.get("score") if isinstance(row, dict) else getattr(row, "score", None))
            is not None
            for row in (data.get("per_task") or ())
        )
        return {**data, "scored_tasks": scored}

    @property
    def measured(self) -> bool:
        return self.scored_tasks > 0


@dataclass(frozen=True)
class ObservedActivation:
    """Unasserted activation counts per skill (docs/adr/0015)."""

    skill: str
    fired: int
    observed: int

    @staticmethod
    def _count(
        tasks: list[TaskResult], get: Callable[[AttemptRecord], list[str] | None]
    ) -> tuple[Counter[str], int]:
        sets = [
            names
            for att in _iter_attempts(tasks)
            if att.outcome.is_activation_usable and (names := get(att)) is not None
        ]
        return Counter(name for names in sets for name in names), len(sets)

    @classmethod
    def from_task_results(
        cls, task_results: list[TaskResult], declared: list[str] | None = None
    ) -> list[ObservedActivation]:
        fired, observed = cls._count(task_results, lambda att: att.activated)
        return [
            cls(name, fired[name], observed)
            for name in rows_in_spec_order(declared, set(fired))
        ]

    @classmethod
    def builtin_from_task_results(
        cls, task_results: list[TaskResult]
    ) -> list[ObservedActivation]:
        fired, observed = cls._count(task_results, lambda att: att.builtin_activated)
        return [
            cls(name, count, observed)
            for name, count in sorted(fired.items(), key=lambda kv: (-kv[1], kv[0]))
        ]


@dataclass(frozen=True)
class McpUsage:
    server: str
    declared: bool
    used: int
    observed: int
    calls: int

    @classmethod
    def from_run_results(cls, results: RunResults) -> list[McpUsage]:
        declared = list(results.run.mcp_servers or ())
        prefix = MCP_ABLATION_PREFIX
        user = [
            name.removeprefix(prefix)
            for name in (results.run.loaded_user_customizations or ())
            if name.startswith(prefix)
        ]
        servers = list(dict.fromkeys([*declared, *user]))
        used: Counter[str] = Counter()
        calls: Counter[str] = Counter()
        observed = 0
        for att in _iter_attempts(results.task_results):
            if att.transcript is None or not att.outcome.is_activation_usable:
                continue
            observed += 1
            # Count tool_use only: some harnesses repeat tool_name on tool_result.
            called = [
                srv
                for turn in att.transcript
                if turn.role == "tool_use"
                and turn.tool_name
                and (srv := mcp_server_of(turn.tool_name, servers, results.run.backend))
                is not None
            ]
            calls.update(called)
            used.update(set(called))
        return [
            cls(srv, srv in declared, used[srv], observed, calls[srv])
            for srv in servers
        ]


class RunResults(BaseModel):
    run: RunMeta
    skill_snapshots: list[SkillSnapshot] = []
    task_results: list[TaskResult]
    aggregate: AggregateScore

    @property
    def usage(self) -> UsageTotals:
        return UsageTotals.from_task_results(self.task_results)

    @property
    def pooled_success(self) -> PooledCount:
        pairs = [
            (task.successes, task.usable)
            for task in self.task_results
            if task.score is not None
        ]
        return PooledCount.of(pairs)

    @property
    def pooled_activation(self) -> PooledCount:
        pairs = [
            (task.activation_successes, task.activation_usable)
            for task in self.task_results
            if task.activation_score is not None
        ]
        return PooledCount.of(pairs)

    @property
    def noise_counts(self) -> dict[Outcome, int]:
        counts = Counter(
            att.outcome
            for att in _iter_attempts(self.task_results)
            if att.outcome.is_execution_noise
        )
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


class SkillDriftRecord(BaseModel):
    """Neighbourhood member whose text differs between runs (docs/CONTEXT.md → Skill drift)."""

    name: str
    source_kind: str
    a_ref: str
    b_ref: str

    @property
    def message(self) -> str:
        detail = (
            f"git source, {self.a_ref} → {self.b_ref}; pin `ref:` to hold it fixed"
            if self.source_kind == "git"
            else f"path, {self.a_ref} → {self.b_ref}"
        )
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

    def _avg(self, items: list[TaskComparison], attr: str) -> float:
        return mean_rate(
            [val for tc in items if (val := getattr(tc, attr)) is not None]
        )

    @computed_field
    @property
    def a_matched_avg(self) -> float:
        return self._avg(self.comparable, "a_score")

    @computed_field
    @property
    def b_matched_avg(self) -> float:
        return self._avg(self.comparable, "b_score")

    @computed_field
    @property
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

    @computed_field
    @property
    def a_matched_activation_avg(self) -> float | None:
        both = self.activation_comparable
        return self._avg(both, "a_activation") if both else None

    @computed_field
    @property
    def b_matched_activation_avg(self) -> float | None:
        both = self.activation_comparable
        return self._avg(both, "b_activation") if both else None

    @computed_field
    @property
    def aggregate_activation_delta(self) -> float | None:
        a_avg, b_avg = self.a_matched_activation_avg, self.b_matched_activation_avg
        return None if a_avg is None or b_avg is None else b_avg - a_avg

    @computed_field
    @property
    def regressions(self) -> list[str]:
        return [tc.task_name for tc in self.matched if tc.regression]

    @computed_field
    @property
    def has_regression(self) -> bool:
        return bool(self.regressions)

    @computed_field
    @property
    def activation_regressions(self) -> list[str]:
        return [tc.task_name for tc in self.matched if tc.activation_regression]

    @computed_field
    @property
    def has_activation_regression(self) -> bool:
        return bool(self.activation_regressions)

    @computed_field
    @property
    def unmeasured(self) -> list[str]:
        return [
            tc.task_name
            for tc in self.matched
            if not tc.probe and None in (tc.a_score, tc.b_score)
        ]

    @computed_field
    @property
    def token_delta(self) -> int:
        return self.b_usage.total_tokens - self.a_usage.total_tokens

    @computed_field
    @property
    def wall_delta(self) -> float:
        return self.b_usage.wall_seconds - self.a_usage.wall_seconds
