"""Schema, usage totals, comparison delta, and terminal rendering for tool time."""

from __future__ import annotations

import io
import json
from datetime import datetime, timezone

import pytest
from pydantic import ValidationError
from rich.console import Console

from caliper.compare import diff_runs
from caliper.reporter import (
    _fmt_tool_duration,
    print_comparison,
    print_results,
    use_console,
)
from caliper.schema.results import (
    AggregateScore,
    AttemptRecord,
    McpUsage,
    Outcome,
    RunMeta,
    RunResults,
    SkillSnapshot,
    TaskResult,
    TokenUsage,
    ToolUsage,
    TranscriptTurn,
    UsageTotals,
)


def _attempt(
    *,
    attempt: int = 1,
    outcome: Outcome = Outcome.PASS,
    dur: float = 10.0,
    tool_seconds: float | None = None,
    judge_seconds: float | None = None,
    usage: TokenUsage | None = None,
    transcript: list[TranscriptTurn] | None = None,
) -> AttemptRecord:
    return AttemptRecord(
        attempt=attempt,
        output="ok",
        duration_seconds=dur,
        outcome=outcome,
        tool_seconds=tool_seconds,
        judge_seconds=judge_seconds,
        usage=usage,
        transcript=transcript,
    )


def _run(
    tasks: list[TaskResult],
    *,
    k: int = 2,
    backend: str = "claude-code",
    mcp_servers: list[str] | None = None,
    ablated: list[str] | None = None,
) -> RunResults:
    return RunResults(
        run=RunMeta(
            spec="demo",
            timestamp=datetime(2026, 7, 1, 12, 0, tzinfo=timezone.utc),
            k=k,
            backend=backend,
            mcp_servers=mcp_servers,
            ablated=ablated or [],
        ),
        skill_snapshots=[SkillSnapshot(name="my-skill", path="/fake/SKILL.md")],
        task_results=tasks,
        aggregate=AggregateScore.from_task_results(tasks, k=k),
    )


def _render_results(
    results: RunResults, *, verbose: bool = False, unicode: bool = True
) -> str:
    buf = io.StringIO()
    with use_console(Console(file=buf, width=160, no_color=True), unicode=unicode):
        print_results(results, verbose=verbose)
    return buf.getvalue()


def _render_comparison(
    a: RunResults, b: RunResults, *, ansi: bool = False, unicode: bool = True
) -> str:
    buf = io.StringIO()
    con = Console(
        file=buf,
        width=160,
        force_terminal=ansi,
        no_color=not ansi,
        color_system="standard" if ansi else None,
    )
    with use_console(con, unicode=unicode):
        print_comparison(diff_runs(a, b))
    return buf.getvalue()


# ---------------------------------------------------------------------------
# Field validation & legacy JSON compatibility
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("value", [None, 0.0, 0.04, 12.5])
def test_attempt_and_turn_accept_valid_tool_durations(value: float | None) -> None:
    turn = TranscriptTurn(
        role="tool_use", content="", tool_name="bash", duration_seconds=value
    )
    att = _attempt(tool_seconds=value, transcript=[turn])
    reloaded = AttemptRecord.model_validate_json(att.model_dump_json())
    assert reloaded.tool_seconds == value
    assert reloaded.transcript is not None
    assert reloaded.transcript[0].duration_seconds == value


@pytest.mark.parametrize(
    "bad", [-0.001, -5.0, float("nan"), float("inf"), float("-inf")]
)
def test_attempt_and_turn_reject_invalid_tool_durations(bad: float) -> None:
    with pytest.raises(ValidationError):
        AttemptRecord(
            attempt=1,
            output="",
            duration_seconds=1.0,
            outcome=Outcome.PASS,
            tool_seconds=bad,
        )
    with pytest.raises(ValidationError):
        TranscriptTurn(role="tool_use", content="", duration_seconds=bad)


def test_legacy_json_without_tool_time_fields_loads_cleanly() -> None:
    raw_attempt = {
        "attempt": 1,
        "output": "done",
        "duration_seconds": 4.2,
        "outcome": "pass",
        "transcript": [{"role": "tool_use", "content": "", "tool_name": "read"}],
    }
    att = AttemptRecord.model_validate(raw_attempt)
    assert att.tool_seconds is None
    assert att.transcript is not None
    assert att.transcript[0].duration_seconds is None

    legacy_totals = UsageTotals.model_validate({"wall_seconds": 4.2, "attempts": 1})
    assert legacy_totals.tool_seconds == 0.0
    assert legacy_totals.unusable_tool_seconds == 0.0
    assert legacy_totals.tool_timed_attempts == 0
    assert legacy_totals.usable_tool_timed_attempts == 0
    assert legacy_totals.tool_timed_wall_seconds == 0.0
    assert legacy_totals.usable_tool_seconds == 0.0
    assert legacy_totals.tool_per_attempt is None
    assert legacy_totals.tool_share is None


# ---------------------------------------------------------------------------
# UsageTotals derivation & round-trip
# ---------------------------------------------------------------------------


def test_usage_totals_without_tool_times() -> None:
    task = TaskResult(
        task_id="t1",
        task_name="alpha",
        attempts=[_attempt(dur=10.0, tool_seconds=None)],
    )
    totals = UsageTotals.from_task_results([task])
    assert totals.tool_seconds == 0.0
    assert totals.unusable_tool_seconds == 0.0
    assert totals.usable_tool_seconds == 0.0
    assert totals.tool_timed_attempts == 0
    assert totals.usable_tool_timed_attempts == 0
    assert totals.tool_timed_wall_seconds == 0.0
    assert totals.tool_per_attempt is None
    assert totals.tool_share is None


def test_usage_totals_with_all_zero_tool_times() -> None:
    task = TaskResult(
        task_id="t1",
        task_name="alpha",
        attempts=[
            _attempt(attempt=1, dur=10.0, tool_seconds=0.0),
            _attempt(attempt=2, dur=10.0, tool_seconds=0.0),
        ],
    )
    totals = UsageTotals.from_task_results([task])
    assert totals.tool_seconds == 0.0
    assert totals.tool_timed_attempts == 2
    assert totals.usable_tool_timed_attempts == 2
    assert totals.tool_timed_wall_seconds == 20.0
    assert totals.usable_tool_seconds == 0.0
    assert totals.tool_per_attempt == 0.0
    assert totals.tool_share == 0.0


def test_usage_totals_mixed_usable_unusable_and_untimed_attempts() -> None:
    task = TaskResult(
        task_id="t1",
        task_name="alpha",
        attempts=[
            # No token usage: tool time must still be counted.
            _attempt(attempt=1, outcome=Outcome.PASS, dur=10.0, tool_seconds=4.0),
            _attempt(
                attempt=2,
                outcome=Outcome.TASK_FAIL,
                dur=20.0,
                tool_seconds=8.0,
                usage=TokenUsage(input_tokens=100),
            ),
            _attempt(attempt=3, outcome=Outcome.TIMEOUT, dur=30.0, tool_seconds=24.0),
            _attempt(attempt=4, outcome=Outcome.PASS, dur=15.0, tool_seconds=None),
        ],
    )
    totals = UsageTotals.from_task_results([task])
    assert totals.tool_seconds == pytest.approx(36.0)
    assert totals.unusable_tool_seconds == pytest.approx(24.0)
    assert totals.usable_tool_seconds == pytest.approx(12.0)
    assert totals.tool_timed_attempts == 3
    assert totals.usable_tool_timed_attempts == 2
    assert totals.tool_timed_wall_seconds == pytest.approx(60.0)
    assert totals.tool_per_attempt == pytest.approx(6.0)
    assert totals.tool_share == pytest.approx(0.6)

    reloaded = UsageTotals.model_validate_json(totals.model_dump_json())
    assert reloaded.usable_tool_seconds == pytest.approx(12.0)
    assert reloaded.tool_per_attempt == pytest.approx(6.0)
    assert reloaded.tool_share == pytest.approx(0.6)


def test_usage_totals_unusable_only_timed_attempts_have_none_per_attempt() -> None:
    task = TaskResult(
        task_id="t1",
        task_name="alpha",
        attempts=[
            _attempt(attempt=1, outcome=Outcome.PASS, dur=10.0, tool_seconds=None),
            _attempt(
                attempt=2, outcome=Outcome.INFRA_ERROR, dur=20.0, tool_seconds=10.0
            ),
        ],
    )
    totals = UsageTotals.from_task_results([task])
    assert totals.tool_timed_attempts == 1
    assert totals.usable_tool_timed_attempts == 0
    assert totals.usable_tool_seconds == 0.0
    assert totals.tool_per_attempt is None
    assert totals.tool_share == pytest.approx(0.5)


def test_usage_totals_zero_wall_yields_none_tool_share() -> None:
    task = TaskResult(
        task_id="t1",
        task_name="alpha",
        attempts=[_attempt(dur=0.0, tool_seconds=0.0)],
    )
    totals = UsageTotals.from_task_results([task])
    assert totals.tool_timed_attempts == 1
    assert totals.tool_timed_wall_seconds == 0.0
    assert totals.tool_per_attempt == 0.0
    assert totals.tool_share is None


def test_usage_totals_clamps_tool_share_at_one() -> None:
    task = TaskResult(
        task_id="t1",
        task_name="alpha",
        attempts=[_attempt(dur=10.0, tool_seconds=14.5)],
    )
    totals = UsageTotals.from_task_results([task])
    assert totals.tool_share == 1.0


# ---------------------------------------------------------------------------
# McpUsage.tool_seconds
# ---------------------------------------------------------------------------


def test_mcp_usage_positional_five_arg_construction_defaults_tool_seconds() -> None:
    row = McpUsage("docs", True, 1, 2, 3)
    assert row.tool_seconds is None


def test_mcp_usage_aggregates_timed_untimed_and_mixed_servers() -> None:
    t1 = [
        TranscriptTurn(
            role="tool_use",
            content="",
            tool_name="mcp__alpha__search",
            duration_seconds=1.2,
        ),
        # tool_result repeating tool_name + duration must not be double-counted.
        TranscriptTurn(
            role="tool_result",
            content="",
            tool_name="mcp__alpha__search",
            duration_seconds=9.9,
        ),
        TranscriptTurn(
            role="tool_use",
            content="",
            tool_name="mcp__alpha__fetch",
            duration_seconds=None,
        ),
        TranscriptTurn(
            role="tool_use",
            content="",
            tool_name="mcp__beta__ping",
            duration_seconds=None,
        ),
        TranscriptTurn(
            role="tool_use",
            content="",
            tool_name="mcp__zero__noop",
            duration_seconds=0.0,
        ),
    ]
    t2 = [
        TranscriptTurn(
            role="tool_use",
            content="",
            tool_name="mcp__alpha__fetch",
            duration_seconds=0.8,
        )
    ]
    timeout_t = [
        TranscriptTurn(
            role="tool_use",
            content="",
            tool_name="mcp__beta__ping",
            duration_seconds=5.0,
        )
    ]
    task = TaskResult(
        task_id="t1",
        task_name="t",
        attempts=[
            _attempt(attempt=1, outcome=Outcome.PASS, transcript=t1),
            _attempt(attempt=2, outcome=Outcome.PASS, transcript=t2),
            _attempt(attempt=3, outcome=Outcome.TIMEOUT, transcript=timeout_t),
        ],
    )
    res = _run([task], k=3, mcp_servers=["alpha", "beta", "zero", "idle"])
    by_srv = {row.server: row for row in McpUsage.from_run_results(res)}

    assert by_srv["alpha"].calls == 3
    assert by_srv["alpha"].tool_seconds == pytest.approx(2.0)
    assert by_srv["beta"].calls == 1
    assert by_srv["beta"].tool_seconds is None
    assert by_srv["zero"].calls == 1
    assert by_srv["zero"].tool_seconds == 0.0
    assert by_srv["idle"].calls == 0
    assert by_srv["idle"].tool_seconds is None


# ---------------------------------------------------------------------------
# ToolUsage
# ---------------------------------------------------------------------------


def test_tool_usage_empty_and_untimed_only_return_no_rows() -> None:
    empty_run = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="a",
                attempts=[_attempt(transcript=None)],
            )
        ],
        k=1,
    )
    assert ToolUsage.from_run_results(empty_run) == []

    untimed_run = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="a",
                attempts=[
                    _attempt(
                        transcript=[
                            TranscriptTurn(role="assistant", content="hi"),
                            TranscriptTurn(
                                role="tool_use",
                                content="",
                                tool_name="bash",
                                duration_seconds=None,
                            ),
                            TranscriptTurn(
                                role="tool_use",
                                content="",
                                tool_name=None,
                                duration_seconds=1.0,
                            ),
                            TranscriptTurn(
                                role="tool_use",
                                content="",
                                tool_name="",
                                duration_seconds=1.0,
                            ),
                            TranscriptTurn(
                                role="tool_result",
                                content="ok",
                                tool_name="bash",
                                duration_seconds=2.0,
                            ),
                        ]
                    )
                ],
            )
        ],
        k=1,
    )
    assert ToolUsage.from_run_results(untimed_run) == []


def test_tool_usage_mixed_sorting_ties_avg_and_timeout_transcript() -> None:
    assert (
        ToolUsage("bash", calls=2, timed_calls=0, total_seconds=0.0).avg_seconds is None
    )

    pass_turns = [
        TranscriptTurn(role="assistant", content="working"),
        TranscriptTurn(
            role="tool_use", content="", tool_name="read", duration_seconds=2.0
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="read", duration_seconds=None
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="edit", duration_seconds=2.0
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="glob", duration_seconds=0.0
        ),
    ]
    timeout_turns = [
        TranscriptTurn(
            role="tool_use", content="", tool_name="bash", duration_seconds=15.0
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="read", duration_seconds=1.0
        ),
    ]
    task = TaskResult(
        task_id="t1",
        task_name="a",
        attempts=[
            _attempt(attempt=1, outcome=Outcome.PASS, transcript=pass_turns),
            _attempt(attempt=2, outcome=Outcome.TIMEOUT, transcript=timeout_turns),
            _attempt(attempt=3, outcome=Outcome.PASS, transcript=None),
        ],
    )
    rows = ToolUsage.from_run_results(_run([task], k=3))
    assert rows == [
        ToolUsage(tool="bash", calls=1, timed_calls=1, total_seconds=15.0),
        ToolUsage(tool="read", calls=3, timed_calls=2, total_seconds=3.0),
        ToolUsage(tool="edit", calls=1, timed_calls=1, total_seconds=2.0),
        ToolUsage(tool="glob", calls=1, timed_calls=1, total_seconds=0.0),
    ]
    assert rows[0].avg_seconds == pytest.approx(15.0)
    assert rows[1].avg_seconds == pytest.approx(1.5)
    assert rows[3].avg_seconds == 0.0

    # Tie-breaker on equal total_seconds is alphabetical by tool name.
    tie_turns = [
        TranscriptTurn(
            role="tool_use", content="", tool_name="zeta", duration_seconds=1.5
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="alpha", duration_seconds=1.5
        ),
    ]
    tie_rows = ToolUsage.from_run_results(
        _run(
            [
                TaskResult(
                    task_id="t1",
                    task_name="a",
                    attempts=[_attempt(transcript=tie_turns)],
                )
            ],
            k=1,
        )
    )
    assert [r.tool for r in tie_rows] == ["alpha", "zeta"]


# ---------------------------------------------------------------------------
# RunComparison.tool_delta
# ---------------------------------------------------------------------------


def _single_task_run(dur: float, tool_seconds: float | None) -> RunResults:
    task = TaskResult(
        task_id="t1",
        task_name="alpha",
        attempts=[
            _attempt(attempt=1, dur=dur, tool_seconds=tool_seconds),
            _attempt(attempt=2, dur=dur, tool_seconds=tool_seconds),
        ],
    )
    return _run([task], k=2)


def test_comparison_tool_delta_present_missing_antisymmetry_and_no_regression() -> None:
    a = _single_task_run(10.0, 3.0)
    b = _single_task_run(20.0, 9.0)
    unreported = _single_task_run(10.0, None)

    fwd = diff_runs(a, b)
    rev = diff_runs(b, a)
    assert fwd.tool_delta == pytest.approx(12.0)
    assert rev.tool_delta == pytest.approx(-12.0)
    assert fwd.has_regression is False
    assert rev.has_regression is False
    assert json.loads(fwd.model_dump_json())["tool_delta"] == pytest.approx(12.0)

    assert diff_runs(unreported, b).tool_delta is None
    assert diff_runs(a, unreported).tool_delta is None
    assert diff_runs(unreported, unreported).tool_delta is None

    zero_a = _single_task_run(10.0, 0.0)
    zero_b = _single_task_run(10.0, 0.0)
    assert diff_runs(zero_a, zero_b).tool_delta == 0.0


# ---------------------------------------------------------------------------
# Reporter: _fmt_tool_duration, print_results, _task_panel, print_comparison
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("seconds", "expected"),
    [
        (0.0, "0.00s"),
        (0.04, "0.04s"),
        (0.094, "0.09s"),
        (0.1, "0.1s"),
        (2.34, "2.3s"),
        (59.9, "59.9s"),
        (59.94, "59.9s"),
        (59.95, "1m 0s"),
        (59.96, "1m 0s"),
        (60.0, "1m 0s"),
        (125.0, "2m 5s"),
        (3660.0, "1h 1m"),
    ],
)
def test_fmt_tool_duration_tiers(seconds: float, expected: str) -> None:
    assert _fmt_tool_duration(seconds) == expected


def test_print_results_renders_tool_time_note_in_order_and_hides_when_unreported() -> (
    None
):
    task = TaskResult(
        task_id="t1",
        task_name="alpha",
        attempts=[
            _attempt(
                attempt=1,
                dur=20.0,
                tool_seconds=10.0,
                judge_seconds=2.0,
                usage=TokenUsage(input_tokens=500, output_tokens=50),
            ),
            _attempt(
                attempt=2,
                dur=20.0,
                tool_seconds=6.0,
                judge_seconds=4.0,
                usage=TokenUsage(input_tokens=500, output_tokens=50),
            ),
        ],
    )
    out = _render_results(_run([task], k=2))
    assert "tool time  16s · 8.0s per attempt · 40% of wall  part of wall" in out
    assert out.index("tokens") < out.index("tool time") < out.index("judge time")

    unreported = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="alpha",
                attempts=[_attempt(dur=10.0, tool_seconds=None)],
            )
        ],
        k=1,
    )
    out_none = _render_results(unreported)
    assert "tool time" not in out_none
    assert "part of wall" not in out_none


def test_print_results_tool_time_note_omits_per_attempt_for_unusable_only_and_share_for_zero_wall() -> (
    None
):
    unusable_only = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="alpha",
                attempts=[
                    _attempt(
                        attempt=1,
                        outcome=Outcome.TIMEOUT,
                        dur=20.0,
                        tool_seconds=10.0,
                    )
                ],
            )
        ],
        k=1,
    )
    out = _render_results(unusable_only)
    assert "tool time  10s · 50% of wall  part of wall" in out
    assert "per attempt" not in out.split("tool time", 1)[1].splitlines()[0]

    zero_wall = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="alpha",
                attempts=[_attempt(attempt=1, dur=0.0, tool_seconds=0.0)],
            )
        ],
        k=1,
    )
    out_zero = _render_results(zero_wall)
    assert "tool time  0s · 0.0s per attempt  part of wall" in out_zero
    assert "% of wall" not in out_zero


def test_task_panel_shows_attempt_tool_seconds_when_reported() -> None:
    task = TaskResult(
        task_id="t1",
        task_name="alpha",
        attempts=[
            _attempt(
                attempt=1,
                outcome=Outcome.TASK_FAIL,
                dur=12.4,
                tool_seconds=4.5,
                usage=TokenUsage(input_tokens=2000),
            ),
            _attempt(
                attempt=2,
                outcome=Outcome.PASS,
                dur=8.0,
                tool_seconds=None,
            ),
        ],
    )
    out = _render_results(_run([task], k=2))
    assert "12.4s (4.5s tools) · 2K tokens" in out
    attempt2 = next(ln for ln in out.splitlines() if "attempt 2" in ln)
    assert "8.0s" in attempt2
    assert "tools)" not in attempt2


def test_mcp_servers_table_adds_time_column_only_when_any_server_timed() -> None:
    timed_turns = [
        TranscriptTurn(
            role="tool_use",
            content="",
            tool_name="mcp__docs__get",
            duration_seconds=0.04,
        ),
        TranscriptTurn(
            role="tool_use",
            content="",
            tool_name="mcp__mail__list",
            duration_seconds=None,
        ),
    ]
    timed_run = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="alpha",
                attempts=[_attempt(transcript=timed_turns)],
            )
        ],
        k=1,
        mcp_servers=["docs", "mail"],
        ablated=["mcp:removed"],
    )
    out_timed = _render_results(timed_run)
    header = next(
        ln for ln in out_timed.splitlines() if "Server" in ln and "calls" in ln
    )
    assert [c.strip() for c in header.split("│")[1:-1]] == [
        "Server",
        "called in",
        "calls",
        "time",
    ]
    docs_row = next(ln for ln in out_timed.splitlines() if "docs" in ln and "│" in ln)
    mail_row = next(ln for ln in out_timed.splitlines() if "mail" in ln and "│" in ln)
    rem_row = next(ln for ln in out_timed.splitlines() if "removed" in ln and "│" in ln)
    assert [c.strip() for c in docs_row.split("│")[1:-1]][3] == "0.04s"
    assert [c.strip() for c in mail_row.split("│")[1:-1]][3] == "—"
    assert [c.strip() for c in rem_row.split("│")[1:-1]][3] == ""

    untimed_turns = [
        TranscriptTurn(
            role="tool_use",
            content="",
            tool_name="mcp__docs__get",
            duration_seconds=None,
        )
    ]
    untimed_run = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="alpha",
                attempts=[_attempt(transcript=untimed_turns)],
            )
        ],
        k=1,
        mcp_servers=["docs"],
    )
    out_untimed = _render_results(untimed_run)
    u_header = next(
        ln for ln in out_untimed.splitlines() if "Server" in ln and "calls" in ln
    )
    assert [c.strip() for c in u_header.split("│")[1:-1]] == [
        "Server",
        "called in",
        "calls",
    ]


def test_verbose_tools_table_renders_slowest_first_and_respects_flags() -> None:
    turns = [
        TranscriptTurn(
            role="tool_use", content="", tool_name="bash", duration_seconds=3.0
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="bash", duration_seconds=1.0
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="read", duration_seconds=0.05
        ),
    ]
    res = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="alpha",
                attempts=[_attempt(transcript=turns)],
            )
        ],
        k=1,
    )

    out_quiet = _render_results(res, verbose=False)
    assert "per-call sums, from transcripts" not in out_quiet

    out_verbose = _render_results(res, verbose=True)
    assert "Tools  per-call sums, from transcripts · slowest first" in out_verbose
    header = next(ln for ln in out_verbose.splitlines() if "Tool" in ln and "avg" in ln)
    assert [c.strip() for c in header.split("│")[1:-1]] == [
        "Tool",
        "calls",
        "total",
        "avg",
    ]
    bash_row = next(ln for ln in out_verbose.splitlines() if "bash" in ln and "│" in ln)
    read_row = next(ln for ln in out_verbose.splitlines() if "read" in ln and "│" in ln)
    assert [c.strip() for c in bash_row.split("│")[1:-1]] == [
        "bash",
        "2",
        "4.0s",
        "2.0s",
    ]
    assert [c.strip() for c in read_row.split("│")[1:-1]] == [
        "read",
        "1",
        "0.05s",
        "0.05s",
    ]
    assert out_verbose.index("bash") < out_verbose.index("read")

    # ASCII fallback uses `-` instead of `·`.
    out_ascii = _render_results(res, verbose=True, unicode=False)
    assert "Tools  per-call sums, from transcripts - slowest first" in out_ascii

    # No Tools table when verbose=True but no timed tools exist.
    no_tools = _run(
        [TaskResult(task_id="t1", task_name="alpha", attempts=[_attempt()])], k=1
    )
    assert "per-call sums, from transcripts" not in _render_results(
        no_tools, verbose=True
    )


def test_verbose_tools_table_shows_timed_of_total_calls_only_when_partial() -> None:
    turns = [
        TranscriptTurn(
            role="tool_use", content="", tool_name="bash", duration_seconds=1.0
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="bash", duration_seconds=2.0
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="bash", duration_seconds=3.0
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="read", duration_seconds=2.4
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="read", duration_seconds=None
        ),
        TranscriptTurn(
            role="tool_use", content="", tool_name="read", duration_seconds=None
        ),
    ]
    res = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="alpha",
                attempts=[_attempt(transcript=turns)],
            )
        ],
        k=1,
    )
    out = _render_results(res, verbose=True)
    bash_row = next(ln for ln in out.splitlines() if "bash" in ln and "│" in ln)
    read_row = next(ln for ln in out.splitlines() if "read" in ln and "│" in ln)
    assert [c.strip() for c in bash_row.split("│")[1:-1]] == [
        "bash",
        "3",
        "6.0s",
        "2.0s",
    ]
    assert [c.strip() for c in read_row.split("│")[1:-1]] == [
        "read",
        "1/3",
        "2.4s",
        "2.4s",
    ]


def test_print_comparison_tools_row_green_red_zero_and_hidden() -> None:
    a = _single_task_run(20.0, 10.0)
    b = _single_task_run(20.0, 5.0)
    out_down = _render_comparison(a, b)
    wall_ln = next(ln for ln in out_down.splitlines() if "Wall" in ln and "│" in ln)
    tools_ln = next(ln for ln in out_down.splitlines() if "Tools" in ln and "│" in ln)
    assert out_down.index(wall_ln) < out_down.index(tools_ln)
    assert [c.strip() for c in tools_ln.split("│")[1:-1]] == [
        "Tools",
        "20s  10.0s each",
        "10s  5.0s each",
        "-50%",
    ]

    # ANSI color check: drop is green (\x1b[32m), rise is red (\x1b[31m).
    ansi_down = _render_comparison(a, b, ansi=True)
    tools_down_ansi = next(ln for ln in ansi_down.splitlines() if "Tools" in ln)
    assert "\x1b[32m-50%\x1b[0m" in tools_down_ansi

    ansi_up = _render_comparison(b, a, ansi=True)
    tools_up_ansi = next(ln for ln in ansi_up.splitlines() if "Tools" in ln)
    assert "\x1b[31m+100%\x1b[0m" in tools_up_ansi

    # 0s -> Ns shows sub-second-aware absolute red delta (+12.0s, +0.4s, +0.03s).
    zero = _single_task_run(10.0, 0.0)
    twelve = _single_task_run(10.0, 6.0)
    ansi_zero = _render_comparison(zero, twelve, ansi=True)
    tools_zero_ansi = next(ln for ln in ansi_zero.splitlines() if "Tools" in ln)
    assert "\x1b[31m+12.0s\x1b[0m" in tools_zero_ansi

    sub_sec = _single_task_run(10.0, 0.2)  # 0.4s total across k=2
    ansi_sub = _render_comparison(zero, sub_sec, ansi=True)
    tools_sub_ansi = next(ln for ln in ansi_sub.splitlines() if "Tools" in ln)
    assert "\x1b[31m+0.4s\x1b[0m" in tools_sub_ansi
    assert "+0s" not in tools_sub_ansi

    tiny = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="alpha",
                attempts=[_attempt(attempt=1, dur=10.0, tool_seconds=0.03)],
            )
        ],
        k=1,
    )
    zero_one = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="alpha",
                attempts=[_attempt(attempt=1, dur=10.0, tool_seconds=0.0)],
            )
        ],
        k=1,
    )
    ansi_tiny = _render_comparison(zero_one, tiny, ansi=True)
    tools_tiny_ansi = next(ln for ln in ansi_tiny.splitlines() if "Tools" in ln)
    assert "\x1b[31m+0.03s\x1b[0m" in tools_tiny_ansi

    out_zero_eq = _render_comparison(zero, zero)
    tools_zero_eq = next(
        ln for ln in out_zero_eq.splitlines() if "Tools" in ln and "│" in ln
    )
    assert [c.strip() for c in tools_zero_eq.split("│")[1:-1]][3] == "—"

    # Unusable-only side omits "each" while keeping the row.
    unusable_a = _run(
        [
            TaskResult(
                task_id="t1",
                task_name="alpha",
                attempts=[
                    _attempt(
                        attempt=1, outcome=Outcome.TIMEOUT, dur=20.0, tool_seconds=10.0
                    )
                ],
            )
        ],
        k=1,
    )
    out_unusable = _render_comparison(unusable_a, b)
    tools_un = next(
        ln for ln in out_unusable.splitlines() if "Tools" in ln and "│" in ln
    )
    assert [c.strip() for c in tools_un.split("│")[1:-1]] == [
        "Tools",
        "10s",
        "10s  5.0s each",
        "—",
    ]

    # Hidden if either side (or both) is unreported.
    unreported = _single_task_run(10.0, None)
    assert "Tools" not in _render_comparison(unreported, b)
    assert "Tools" not in _render_comparison(a, unreported)
    assert "Tools" not in _render_comparison(unreported, unreported)
