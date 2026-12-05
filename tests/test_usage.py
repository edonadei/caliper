from __future__ import annotations

import json
from datetime import datetime, timezone
from pathlib import Path

import pytest
from conftest import ScriptedJudge
from pydantic import ValidationError
from rich.console import Console
from typer.testing import CliRunner

from caliper.activation import ActivationDetector
from caliper.attempt import SetupFailed, assemble_attempt
from caliper.compare import diff_runs
from caliper.harness.base import (
    AttemptResult,
    ConversationTurn,
    ProcessResult,
    RunContext,
)
from caliper.harness.claude_code import ClaudeCodeHarness
from caliper.harness.codex import CodexHarness
from caliper.harness.hermes import HermesHarness
from caliper.harness.pi import PiHarness
from caliper.main import app
from caliper.reporter import print_comparison, print_results
from caliper.sandbox import SpecSandbox
from caliper.schema.results import (
    AggregateScore,
    AttemptRecord,
    Outcome,
    RunMeta,
    RunResults,
    SkillSnapshot,
    TaskResult,
    TokenUsage,
    TranscriptTurn,
    UsageTotals,
)
from caliper.schema.spec import TaskSpec
from caliper.workdir import AttemptWorkdir


def _ctx() -> RunContext:
    return RunContext(
        task_id="task-001",
        attempt=1,
        prompt="hello",
        skill_refs=[],
        model=None,
        timeout=30,
        isolated_home="/tmp/none",
        workdir="/tmp/none/work",
        extra_path=[],
    )


def _proc(stdout: str) -> ProcessResult:
    return ProcessResult(stdout=stdout, stderr="", returncode=0, timed_out=False)


# --------------------------------------------------------------------------
# TokenUsage contract
# --------------------------------------------------------------------------


def test_total_tokens_sums_all_four_disjoint_fields() -> None:
    u = TokenUsage(
        input_tokens=100,
        output_tokens=20,
        cache_read_tokens=5,
        cache_creation_tokens=3,
    )
    assert u.total_tokens == 128


def test_total_tokens_is_none_when_nothing_reported() -> None:
    assert TokenUsage().total_tokens is None


def test_total_tokens_treats_missing_components_as_zero() -> None:
    assert TokenUsage(input_tokens=10, output_tokens=5).total_tokens == 15


# --------------------------------------------------------------------------
# Per-backend usage reading
# --------------------------------------------------------------------------


def test_claude_usage_maps_result_event_directly() -> None:
    stdout = "\n".join(
        [
            json.dumps({"type": "assistant", "message": {"content": []}}),
            json.dumps(
                {
                    "type": "result",
                    "result": "done",
                    "usage": {
                        "input_tokens": 1000,
                        "output_tokens": 200,
                        "cache_read_input_tokens": 50,
                        "cache_creation_input_tokens": 30,
                    },
                }
            ),
        ]
    )
    usage = ClaudeCodeHarness()._read(_proc(stdout), _ctx()).usage
    assert usage == TokenUsage(
        input_tokens=1000,
        output_tokens=200,
        cache_read_tokens=50,
        cache_creation_tokens=30,
    )


def test_claude_usage_none_without_result_event() -> None:
    stdout = json.dumps({"type": "assistant", "message": {"content": []}})
    assert ClaudeCodeHarness()._read(_proc(stdout), _ctx()).usage is None


def test_codex_usage_subtracts_cached_from_input() -> None:
    # OpenAI semantics: input_tokens INCLUDES cached_input_tokens.
    stdout = "\n".join(
        [
            json.dumps({"type": "turn.started"}),
            json.dumps(
                {
                    "type": "turn.completed",
                    "usage": {
                        "input_tokens": 16882,
                        "cached_input_tokens": 1920,
                        "output_tokens": 17,
                        "reasoning_output_tokens": 10,
                    },
                }
            ),
        ]
    )
    usage = CodexHarness()._read(_proc(stdout), _ctx()).usage
    assert usage.input_tokens == 16882 - 1920
    assert usage.cache_read_tokens == 1920
    assert usage.output_tokens == 17
    assert usage.cache_creation_tokens is None
    # Disjoint: total does not double-count the cached tokens.
    assert usage.total_tokens == (16882 - 1920) + 17 + 1920


def test_pi_usage_sums_per_assistant_message() -> None:
    def msg_end(inp: int, out: int, cr: int) -> str:
        return json.dumps(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "usage": {
                        "input": inp,
                        "output": out,
                        "cacheRead": cr,
                        "cacheWrite": 0,
                    },
                },
            }
        )

    stdout = "\n".join(
        [
            json.dumps({"type": "message_end", "message": {"role": "user"}}),
            msg_end(100, 10, 5),
            msg_end(200, 20, 0),
        ]
    )
    usage = PiHarness()._read(_proc(stdout), _ctx()).usage
    assert usage.input_tokens == 300
    assert usage.output_tokens == 30
    assert usage.cache_read_tokens == 5


def test_hermes_usage_reads_session_totals() -> None:
    record = {
        "messages": [{"role": "user", "content": "hi"}],
        "input_tokens": 500,
        "output_tokens": 40,
        "cache_read_tokens": 12,
        "cache_write_tokens": 8,
    }
    usage = HermesHarness()._read(_proc(json.dumps(record)), _ctx()).usage
    assert usage == TokenUsage(
        input_tokens=500,
        output_tokens=40,
        cache_read_tokens=12,
        cache_creation_tokens=8,
    )


def test_hermes_usage_none_when_totals_absent() -> None:
    record = {"messages": [{"role": "user", "content": "hi"}]}
    assert HermesHarness()._read(_proc(json.dumps(record)), _ctx()).usage is None


# --------------------------------------------------------------------------
# Failure handling: usage extraction must never sink an attempt
# --------------------------------------------------------------------------


def test_codex_usage_survives_non_numeric_fields() -> None:
    # A malformed payload (string where an int is expected) must not raise out of
    # the guarded path; the whole attempt still resolves with usage=None.
    stdout = json.dumps({"type": "turn.completed", "usage": {"input_tokens": "oops"}})
    assert CodexHarness()._read(_proc(stdout), _ctx()).usage is None


# --------------------------------------------------------------------------
# Aggregation
# --------------------------------------------------------------------------


def _att(outcome: Outcome, dur: float, usage: TokenUsage | None) -> AttemptRecord:
    return AttemptRecord(
        attempt=1, output="", duration_seconds=dur, outcome=outcome, usage=usage
    )


def test_usage_totals_sum_all_attempts_and_break_out_unusable() -> None:
    tasks = [
        TaskResult(
            task_id="task-001",
            task_name="alpha",
            attempts=[
                _att(
                    Outcome.PASS, 10.0, TokenUsage(input_tokens=100, output_tokens=10)
                ),
                _att(
                    Outcome.TIMEOUT, 30.0, TokenUsage(input_tokens=40, output_tokens=0)
                ),
            ],
        )
    ]
    totals = UsageTotals.from_task_results(tasks)
    assert totals.attempts == 2
    assert totals.wall_seconds == 40.0
    assert totals.input_tokens == 140
    assert totals.output_tokens == 10
    assert totals.total_tokens == 150
    assert totals.tokens_reported is True
    # Unusable slice reported separately.
    assert totals.unusable_attempts == 1
    assert totals.unusable_wall_seconds == 30.0
    assert totals.unusable_tokens == 40
    # Average denominator is usable attempts only.
    assert totals.usable_attempts == 1
    assert totals.usable_wall_seconds == 10.0


def test_usage_totals_read_back_from_their_json_keep_the_per_attempt_cost() -> None:
    tasks = [
        TaskResult(
            task_id="task-001",
            task_name="alpha",
            attempts=[_att(Outcome.PASS, 5.0, TokenUsage(input_tokens=400))],
        )
    ]
    totals = UsageTotals.from_task_results(tasks)
    reloaded = UsageTotals.model_validate_json(totals.model_dump_json())
    assert (totals.tokens_per_attempt, reloaded.tokens_per_attempt) == (400, 400)


def test_usage_totals_tokens_unreported_when_no_backend_data() -> None:
    tasks = [
        TaskResult(
            task_id="task-001",
            task_name="alpha",
            attempts=[_att(Outcome.PASS, 5.0, None)],
        )
    ]
    totals = UsageTotals.from_task_results(tasks)
    assert totals.tokens_reported is False
    assert totals.wall_seconds == 5.0  # wall time is always real
    assert totals.tokens_per_attempt is None
    assert totals.wall_per_attempt == 5.0


def test_per_attempt_cost_is_over_usable_attempts_only() -> None:
    # 1001 + 1000 tokens over two passes, 9000 wasted on a timeout: the
    # timeout's spend is its own line, not averaged in.
    tasks = [
        TaskResult(
            task_id="task-001",
            task_name="alpha",
            attempts=[
                _att(Outcome.PASS, 10.0, TokenUsage(input_tokens=1001)),
                _att(Outcome.PASS, 11.0, TokenUsage(input_tokens=1000)),
                _att(Outcome.TIMEOUT, 60.0, TokenUsage(input_tokens=9000)),
            ],
        )
    ]
    totals = UsageTotals.from_task_results(tasks)
    assert totals.tokens_per_attempt == 1000
    assert totals.wall_per_attempt == 10.5


def test_per_attempt_cost_is_none_without_a_usable_attempt() -> None:
    tasks = [
        TaskResult(
            task_id="task-001",
            task_name="alpha",
            attempts=[_att(Outcome.TIMEOUT, 60.0, TokenUsage(input_tokens=9000))],
        )
    ]
    totals = UsageTotals.from_task_results(tasks)
    assert totals.tokens_per_attempt is None
    assert totals.wall_per_attempt is None


def test_per_attempt_tokens_are_none_when_only_noise_reported_them() -> None:
    # The pass reported nothing; the timeout's 9000 tokens are its own line, so
    # there is no usable figure to divide, not a usable figure of 0.
    tasks = [
        TaskResult(
            task_id="task-001",
            task_name="alpha",
            attempts=[
                _att(Outcome.PASS, 10.0, None),
                _att(Outcome.TIMEOUT, 60.0, TokenUsage(input_tokens=9000)),
            ],
        )
    ]
    totals = UsageTotals.from_task_results(tasks)
    assert totals.tokens_reported is True
    assert totals.tokens_per_attempt is None
    assert totals.wall_per_attempt == 10.0


def test_judge_time_is_averaged_over_the_graded_attempts() -> None:
    graded = _att(Outcome.PASS, 10.0, None)
    graded.judge_seconds = 3.0
    tasks = [
        TaskResult(
            task_id="task-001",
            task_name="alpha",
            attempts=[graded, _att(Outcome.PASS, 10.0, None)],
        )
    ]
    assert UsageTotals.from_task_results(tasks).judge_per_attempt == 3.0
    assert UsageTotals().judge_per_attempt is None


# --------------------------------------------------------------------------
# Compare deltas
# --------------------------------------------------------------------------


def _run(tasks: list[TaskResult], spec: str = "demo", k: int = 2) -> RunResults:
    return RunResults(
        run=RunMeta(
            spec=spec,
            timestamp=datetime(2026, 7, 1, tzinfo=timezone.utc),
            k=k,
            backend="claude-code",
        ),
        skill_snapshots=[SkillSnapshot(path="/fake/SKILL.md")],
        task_results=tasks,
        aggregate=AggregateScore.from_task_results(tasks, k=k),
    )


def _task_with_tokens(name: str, per_attempt_tokens: int, dur: float) -> TaskResult:
    return TaskResult(
        task_id="task-001",
        task_name=name,
        attempts=[
            _att(Outcome.PASS, dur, TokenUsage(input_tokens=per_attempt_tokens)),
            _att(Outcome.PASS, dur, TokenUsage(input_tokens=per_attempt_tokens)),
        ],
    )


def test_compare_populates_usage_and_deltas() -> None:
    a = _run([_task_with_tokens("alpha", 1000, 10.0)])
    b = _run([_task_with_tokens("alpha", 600, 6.0)])
    comp = diff_runs(a, b)

    assert comp.a_usage.total_tokens == 2000
    assert comp.b_usage.total_tokens == 1200
    assert comp.token_delta == -800
    assert comp.wall_delta == -8.0
    # A token/time drop is NOT a regression.
    assert comp.has_regression is False


def test_compare_token_rise_is_not_a_regression() -> None:
    a = _run([_task_with_tokens("alpha", 500, 5.0)])
    b = _run([_task_with_tokens("alpha", 900, 9.0)])
    comp = diff_runs(a, b)
    assert comp.token_delta == 800
    assert comp.wall_delta == 8.0
    assert comp.has_regression is False


# --------------------------------------------------------------------------
# Rendering smoke tests
# --------------------------------------------------------------------------


def test_print_results_renders_token_line(capsys) -> None:
    results = _run([_task_with_tokens("alpha", 1_000_000, 12.0)])
    print_results(results)
    out = capsys.readouterr().out
    # Tokens and wall share the cost column; the in/out split is a note.
    assert "cost" in out
    assert "tokens  2.0M in / 0 out" in out


def test_print_results_renders_per_task_tokens_and_wall(capsys) -> None:
    # Each task carries 2 attempts of 1M tokens / 12s → 2M total, 24s wall.
    results = _run([_task_with_tokens("alpha", 1_000_000, 12.0)])
    print_results(results)
    out = capsys.readouterr().out
    row = next(ln for ln in out.splitlines() if "alpha" in ln)
    assert [cell.strip() for cell in row.split("│")[1:-1]] == [
        "alpha",
        "100%  ✓ ✓",
        "2.0M     24s",
    ]


def test_every_run_renders_a_single_report(capsys) -> None:
    # There is no within-run diff any more: an ablated arm is an ordinary saved
    # run, so `run` always renders one report and `compare` does the diffing.
    results = _run([_task_with_tokens("alpha", 1000, 10.0)])
    print_results(results)
    out = capsys.readouterr().out
    assert "compare" not in out
    # One table, summed in its own footer.
    assert sum("Overall" in ln for ln in out.splitlines()) == 1
    assert (
        sum(
            "Task" in ln and "success" in ln and "cost" in ln for ln in out.splitlines()
        )
        == 1
    )


def test_an_ablated_run_names_what_was_removed(capsys) -> None:
    # Its numbers are only readable next to what was removed, and its activation
    # verdicts are blank by design (docs/adr/0015).
    results = _run([_task_with_tokens("alpha", 1000, 10.0)])
    results.run.ablated = ["grilling"]
    print_results(results)
    out = capsys.readouterr().out
    assert "without grilling" in out
    assert "via --ablate" in out
    assert "observed, not scored" in out


def test_an_ablated_run_shows_observations_on_a_passing_task(capsys) -> None:
    # The verdict is withheld but the observation is the point — and a fully
    # passing task earns no failure panel, so the counts must live on the
    # skill axis, where "did the neighbour pick up the work?" is readable.
    passing = TaskResult(
        task_id="task-001",
        task_name="alpha",
        attempts=[
            AttemptRecord(
                attempt=1,
                output="done",
                duration_seconds=3.0,
                outcome=Outcome.PASS,
                activated=["keeper"],
            )
        ],
    )
    results = _run([passing], k=1)
    results.run.ablated = ["subject"]
    results.skill_snapshots = [
        SkillSnapshot(name="keeper", path="/x/keeper/SKILL.md"),
        SkillSnapshot(name="dormant", path="/x/dormant/SKILL.md"),
    ]
    print_results(results)
    out = capsys.readouterr().out
    assert "observed only" in out
    assert "keeper" in out
    assert "1/1" in out
    # A declared-but-silent skill still gets a row: its dormancy is an answer.
    assert "dormant" in out
    assert "0/1" in out


def test_a_server_ablated_run_keeps_its_activation_verdicts(
    capsys, monkeypatch
) -> None:
    # The cells are read by column, so a narrow terminal must not wrap them.
    monkeypatch.setattr("caliper.reporter.console", Console(width=160))
    # A removed server doesn't touch the skill neighbourhood, so the run asserts
    # and scores activation as usual — only the marker says what changed.
    passing = TaskResult(
        task_id="task-001",
        task_name="alpha",
        attempts=[
            AttemptRecord(
                attempt=1,
                output="done",
                duration_seconds=3.0,
                outcome=Outcome.PASS,
                activated=["keeper"],
                activation_passed=True,
            )
        ],
        activation_expected=["keeper"],
    )
    results = _run([passing], k=1)
    results.run.ablated = ["mcp:weather"]
    results.skill_snapshots = [SkillSnapshot(name="keeper", path="/x/keeper/SKILL.md")]
    print_results(results)
    out = capsys.readouterr().out
    assert "without mcp:weather" in out
    assert "via --ablate" in out
    assert "observed, not scored" not in out
    assert "observed only" not in out
    row = next(ln for ln in out.splitlines() if "alpha" in ln)
    overall = next(ln for ln in out.splitlines() if "Overall" in ln)
    assert [cell.strip() for cell in row.split("│")[1:-1]][2] == "100%  ✓"
    assert [cell.strip() for cell in overall.split("│")[1:-1]][2] == "100%  1/1 ✓"


def test_a_normal_run_has_no_observed_activations_block(capsys) -> None:
    # It is the ablated run's stand-in for the scored table, not a second table
    # every run grows.
    results = _run([_task_with_tokens("alpha", 1000, 10.0)])
    for attempt in results.task_results[0].attempts:
        attempt.activated = ["keeper"]
    results.skill_snapshots = [SkillSnapshot(name="keeper", path="/x/keeper/SKILL.md")]
    print_results(results)
    out = capsys.readouterr().out
    assert "keeper" in out
    assert "observed only" not in out


def test_failure_details_still_show_why_an_attempt_failed(capsys) -> None:
    # The table shows WHICH attempts failed; the panels below show WHY.
    fail = AttemptRecord(
        attempt=2,
        output="no staged changes",
        duration_seconds=3.0,
        outcome=Outcome.TASK_FAIL,
        usage=TokenUsage(input_tokens=100),
        assert_evidence="AssertionError: expected 2 commits, got 1",
    )
    task = TaskResult(
        task_id="task-001",
        task_name="alpha",
        attempts=[_att(Outcome.PASS, 3.0, None), fail, _att(Outcome.PASS, 3.0, None)],
    )
    print_results(_run([task], k=3))
    out = capsys.readouterr().out
    assert "expected 2 commits, got 1" in out


def test_print_results_per_task_tokens_dash_when_unreported(capsys) -> None:
    task = TaskResult(
        task_id="task-001",
        task_name="alpha",
        attempts=[_att(Outcome.PASS, 3.0, None)],
    )
    print_results(_run([task]))
    out = capsys.readouterr().out
    row = next(ln for ln in out.splitlines() if "alpha" in ln)
    assert [cell.strip() for cell in row.split("│")[1:-1]] == [
        "alpha",
        "100%  ✓ ·",
        "—      3s",
    ]


def test_print_comparison_renders_usage_rows(capsys) -> None:
    a = _run([_task_with_tokens("alpha", 1000, 10.0)])
    b = _run([_task_with_tokens("alpha", 600, 6.0)])
    print_comparison(diff_runs(a, b))
    out = capsys.readouterr().out
    tokens = next(ln for ln in out.splitlines() if "Tokens" in ln)
    wall = next(ln for ln in out.splitlines() if "Wall" in ln)
    assert [cell.strip() for cell in tokens.split("│")[1:-1]] == [
        "Tokens",
        "2K  1K each",
        "1K  600 each",
        "-40%",
    ]
    assert [cell.strip() for cell in wall.split("│")[1:-1]] == [
        "Wall",
        "20s  10.0s each",
        "12s  6.0s each",
        "-40%",
    ]


@pytest.mark.parametrize(
    "field",
    ["input_tokens", "output_tokens", "cache_read_tokens", "cache_creation_tokens"],
)
def test_a_negative_token_count_is_refused(field):
    with pytest.raises(ValidationError):
        TokenUsage(**{field: -1})


# --------------------------------------------------------------------------
# Attempt assembly and `caliper report` CLI tool-time integration
# --------------------------------------------------------------------------


def _assemble_for_usage(ended: AttemptResult | SetupFailed):
    return assemble_attempt(
        ended,
        attempt=1,
        task=TaskSpec(id="task-001", name="alpha", prompt="go", expect="it works"),
        workdir=AttemptWorkdir("/tmp"),
        expected_activation=None,
        activation=ActivationDetector([], frozenset()),
        sandbox=SpecSandbox(),
        judge=ScriptedJudge(),
    )


def test_assemble_attempt_forwards_tool_seconds_and_turn_durations() -> None:
    turns = [
        ConversationTurn(
            role="tool_use",
            content="[tool: bash]",
            tool_name="bash",
            tool_input={"cmd": "pytest"},
            duration_seconds=2.5,
        ),
        ConversationTurn(
            role="tool_result", content="ok", tool_name="bash", tool_output="ok"
        ),
        ConversationTurn(
            role="tool_use",
            content="[tool: read]",
            tool_name="read",
            duration_seconds=0.75,
        ),
        ConversationTurn(role="assistant", content="done"),
    ]
    assembled = _assemble_for_usage(
        AttemptResult(
            transcript=turns,
            final_output="done",
            exit_code=0,
            duration_seconds=10.0,
            tool_seconds=3.25,
        )
    )
    assert assembled is not None
    rec = assembled.record
    assert rec.outcome is Outcome.PASS
    assert rec.tool_seconds == pytest.approx(3.25)
    assert rec.transcript is not None
    assert all(isinstance(t, TranscriptTurn) for t in rec.transcript)
    assert [(t.role, t.tool_name, t.duration_seconds) for t in rec.transcript] == [
        ("tool_use", "bash", 2.5),
        ("tool_result", "bash", None),
        ("tool_use", "read", 0.75),
        ("assistant", None, None),
    ]

    # Zero tool time stays 0.0 (measured zero), while None stays None (unreported).
    for value in (0.0, None):
        res = _assemble_for_usage(
            AttemptResult(
                transcript=[ConversationTurn(role="assistant", content="done")],
                final_output="done",
                exit_code=0,
                duration_seconds=2.0,
                tool_seconds=value,
            )
        )
        assert res is not None
        assert res.record.tool_seconds == value

    # Pre-judge failure still preserves partial tool timing for unusable accounting.
    timed_out = _assemble_for_usage(
        AttemptResult(
            transcript=[
                ConversationTurn(
                    role="tool_use",
                    content="[tool: bash]",
                    tool_name="bash",
                    duration_seconds=4.5,
                )
            ],
            final_output="",
            exit_code=124,
            duration_seconds=30.0,
            timed_out=True,
            error="timeout",
            tool_seconds=4.5,
        )
    )
    assert timed_out is not None
    assert timed_out.record.outcome is Outcome.TIMEOUT
    assert timed_out.record.tool_seconds == pytest.approx(4.5)
    assert timed_out.record.transcript is not None
    assert timed_out.record.transcript[0].duration_seconds == pytest.approx(4.5)


def test_assemble_attempt_setup_failed_leaves_tool_seconds_none() -> None:
    assembled = _assemble_for_usage(SetupFailed("setup hook exited 1"))
    assert assembled is not None
    assert assembled.record.outcome is Outcome.INFRA_ERROR
    assert assembled.record.tool_seconds is None
    assert assembled.record.transcript is None


def _write_tool_time_run(tmp_path: Path) -> Path:
    attempts = [
        AttemptRecord(
            attempt=1,
            output="passed",
            duration_seconds=20.0,
            outcome=Outcome.PASS,
            tool_seconds=8.0,
            usage=TokenUsage(input_tokens=500, output_tokens=50),
            transcript=[
                TranscriptTurn(
                    role="tool_use",
                    content="[tool: bash]",
                    tool_name="bash",
                    duration_seconds=5.5,
                ),
                TranscriptTurn(
                    role="tool_result", content="ok", tool_name="bash", tool_output="ok"
                ),
                TranscriptTurn(
                    role="tool_use",
                    content="[tool: read]",
                    tool_name="read",
                    duration_seconds=2.5,
                ),
                TranscriptTurn(role="assistant", content="passed"),
            ],
        ),
        AttemptRecord(
            attempt=2,
            output="failed",
            duration_seconds=10.0,
            outcome=Outcome.TASK_FAIL,
            tool_seconds=4.0,
            transcript=[
                TranscriptTurn(
                    role="tool_use",
                    content="[tool: bash]",
                    tool_name="bash",
                    duration_seconds=4.0,
                ),
                TranscriptTurn(role="assistant", content="failed"),
            ],
        ),
        AttemptRecord(
            attempt=3,
            output="",
            duration_seconds=30.0,
            outcome=Outcome.TIMEOUT,
            tool_seconds=18.0,
            transcript=[
                TranscriptTurn(
                    role="tool_use",
                    content="[tool: bash]",
                    tool_name="bash",
                    duration_seconds=18.0,
                )
            ],
        ),
        AttemptRecord(
            attempt=4,
            output="legacy-ish",
            duration_seconds=15.0,
            outcome=Outcome.PASS,
            tool_seconds=None,
            transcript=[
                TranscriptTurn(
                    role="tool_use",
                    content="[tool: read]",
                    tool_name="read",
                    duration_seconds=None,
                ),
                TranscriptTurn(role="assistant", content="legacy-ish"),
            ],
        ),
    ]
    results = _run(
        [TaskResult(task_id="task-001", task_name="alpha", attempts=attempts)], k=4
    )
    path = tmp_path / "run.json"
    path.write_text(results.model_dump_json(indent=2), encoding="utf-8")
    return path


def test_report_json_exposes_tool_time_totals_and_transcript_durations(
    tmp_path: Path,
) -> None:
    path = _write_tool_time_run(tmp_path)
    result = CliRunner().invoke(app, ["report", str(path), "--format", "json"])
    assert result.exit_code == 0, result.output

    data = json.loads(result.output)
    totals = data["usage_totals"]
    assert totals["tool_seconds"] == pytest.approx(30.0)
    assert totals["usable_tool_seconds"] == pytest.approx(12.0)
    assert totals["unusable_tool_seconds"] == pytest.approx(18.0)
    assert totals["tool_timed_attempts"] == 3
    assert totals["usable_tool_timed_attempts"] == 2
    assert totals["tool_timed_wall_seconds"] == pytest.approx(60.0)
    assert totals["tool_per_attempt"] == pytest.approx(6.0)
    assert totals["tool_share"] == pytest.approx(0.5)

    attempts = data["task_results"][0]["attempts"]
    assert [att["tool_seconds"] for att in attempts] == [8.0, 4.0, 18.0, None]
    assert [t["duration_seconds"] for t in attempts[0]["transcript"]] == [
        5.5,
        None,
        2.5,
        None,
    ]
    assert [t["duration_seconds"] for t in attempts[1]["transcript"]] == [4.0, None]
    assert [t["duration_seconds"] for t in attempts[2]["transcript"]] == [18.0]
    assert [t["duration_seconds"] for t in attempts[3]["transcript"]] == [None, None]


def test_report_cli_renders_tool_time_and_verbose_tools_breakdown(
    tmp_path: Path, monkeypatch
) -> None:
    monkeypatch.setattr("caliper.reporter.console", Console(width=160, no_color=True))
    path = _write_tool_time_run(tmp_path)
    cli = CliRunner()

    quiet = cli.invoke(app, ["report", str(path)])
    assert quiet.exit_code == 0, quiet.output
    assert "tool time" in quiet.output
    assert "30s" in quiet.output
    assert "6.0s per attempt" in quiet.output
    assert "50% of wall" in quiet.output
    assert "part of wall" in quiet.output
    assert "10.0s (4.0s tools)" in quiet.output
    assert "30.0s (18.0s tools)" in quiet.output
    assert "per-call sums, from transcripts" not in quiet.output

    verbose = cli.invoke(app, ["report", str(path), "--verbose"])
    assert verbose.exit_code == 0, verbose.output
    assert "tool time" in verbose.output
    assert "Tools" in verbose.output
    assert "per-call sums, from transcripts" in verbose.output
    bash_row = next(
        ln for ln in verbose.output.splitlines() if "bash" in ln and "│" in ln
    )
    read_row = next(
        ln for ln in verbose.output.splitlines() if "read" in ln and "│" in ln
    )
    assert [c.strip() for c in bash_row.split("│")[1:-1]] == [
        "bash",
        "3",
        "27.5s",
        "9.2s",
    ]
    assert [c.strip() for c in read_row.split("│")[1:-1]] == [
        "read",
        "1/2",
        "2.5s",
        "2.5s",
    ]
    assert verbose.output.index(bash_row) < verbose.output.index(read_row)
    assert "20.0s (8.0s tools)" in verbose.output
    attempt4 = next(ln for ln in verbose.output.splitlines() if "attempt 4" in ln)
    assert "15.0s" in attempt4
    assert "tools)" not in attempt4
