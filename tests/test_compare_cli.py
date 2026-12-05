"""``caliper compare``'s run *addressing* — which saved file each argument means.

A bare spec name resolves to that spec's **latest** run, so naming one twice
resolves to a single file. Since an ablated control arm and the full run are two
runs of the same spec, that is now an easy mistake to make — and a run diffed
against itself renders a clean table of zeros with no guard tripped.
"""

from __future__ import annotations

import json
import re
from datetime import datetime, timezone
from pathlib import Path

import pytest
from rich.console import Console
from typer.testing import CliRunner

from caliper.main import app
from caliper.schema.results import (
    ERA_INSTALL_AND_DISCOVER,
    AggregateScore,
    AttemptRecord,
    Outcome,
    RunMeta,
    RunResults,
    SkillSnapshot,
    TaskResult,
    TokenUsage,
)

runner = CliRunner()


def _write_run(
    root: Path,
    spec: str,
    ts: datetime,
    *,
    ablated: list[str],
    skills: list[str],
    attempt: AttemptRecord | None = None,
    expected: list[str] | None = None,
) -> Path:
    results = RunResults(
        run=RunMeta(
            spec=spec,
            timestamp=ts,
            k=1,
            backend="claude-code",
            era=ERA_INSTALL_AND_DISCOVER,
            ablated=ablated,
        ),
        skill_snapshots=[
            SkillSnapshot(name=n, path=f"/x/{n}/SKILL.md") for n in skills
        ],
        task_results=[
            TaskResult(
                task_id="task-001",
                task_name="alpha",
                attempts=[
                    attempt
                    or AttemptRecord(
                        attempt=1, output="", duration_seconds=1.0, outcome=Outcome.PASS
                    )
                ],
                activation_expected=expected,
            )
        ],
        aggregate=AggregateScore(avg_score=1.0, scored_tasks=1, per_task=[]),
    )
    out_dir = root / ".caliper" / "results" / spec
    out_dir.mkdir(parents=True, exist_ok=True)
    path = out_dir / f"{ts.strftime('%Y-%m-%dT%H-%M-%SZ')}.json"
    path.write_text(json.dumps(results.model_dump(mode="json")))
    return path


def _two_runs(root: Path) -> tuple[Path, Path]:
    """An ablation pair: the control arm, then the full run, same spec."""
    ablated = _write_run(
        root,
        "demo",
        datetime(2026, 8, 4, 10, 0, tzinfo=timezone.utc),
        ablated=["my-skill"],
        skills=["keeper"],
    )
    full = _write_run(
        root,
        "demo",
        datetime(2026, 8, 4, 10, 30, tzinfo=timezone.utc),
        ablated=[],
        skills=["keeper", "my-skill"],
    )
    return ablated, full


def test_one_spec_name_twice_is_refused(monkeypatch, tmp_path) -> None:
    # Both sides take the same latest-run tie-break, so this is a run diffed
    # against itself: every delta zero, no guard tripped, nothing to suspect.
    _two_runs(tmp_path)
    monkeypatch.chdir(tmp_path)
    result = runner.invoke(app, ["compare", "demo", "demo"])
    assert result.exit_code == 1
    assert "same run" in result.output
    assert "2026-08-04T10-30-00Z" in result.output


def test_two_spellings_of_one_file_are_refused(monkeypatch, tmp_path) -> None:
    # The check is on the resolved path, not the argument string: a spec name
    # and an explicit path to the run it resolves to are the same file.
    _, full = _two_runs(tmp_path)
    monkeypatch.chdir(tmp_path)
    result = runner.invoke(app, ["compare", str(full), "demo"])
    assert result.exit_code == 1
    assert "same run" in result.output


def test_an_ablation_pair_addressed_by_path_compares(monkeypatch, tmp_path) -> None:
    # The workflow the refusal is protecting: control arm by path, latest by name.
    ablated, _ = _two_runs(tmp_path)
    monkeypatch.chdir(tmp_path)
    result = runner.invoke(app, ["compare", str(ablated), "demo"])
    assert result.exit_code == 0, result.output
    assert "without my-skill" in result.output
    assert "with my-skill" in result.output


def test_two_distinct_runs_of_one_spec_still_compare(monkeypatch, tmp_path) -> None:
    # Same skill over time is a documented use (docs/CONTEXT.md → Run
    # comparison); only the *same file twice* is refused.
    ablated, full = _two_runs(tmp_path)
    monkeypatch.chdir(tmp_path)
    result = runner.invoke(app, ["compare", str(ablated), str(full)])
    assert result.exit_code == 0, result.output


def test_list_names_which_run_was_the_control_arm(monkeypatch, tmp_path) -> None:
    # `compare` needs the older side addressed by path, so an agent in a later
    # session has to be able to tell the control arm from the full run without
    # opening every results file.
    _two_runs(tmp_path)
    monkeypatch.chdir(tmp_path)
    result = runner.invoke(app, ["list", "demo"])
    assert result.exit_code == 0, result.output
    assert "ablated" in result.output
    assert "my-skill" in result.output


def test_an_unreadable_side_is_diagnosed_not_swallowed(monkeypatch, tmp_path) -> None:
    """A corrupt file on either side is diagnosed, not rendered as a diff.

    Covers the load path itself. It does *not* pin the fact that the loads
    happen before ``compare_cmd``'s ``try`` — with the narrow
    ``except IncomparableRunsError`` there today, both arrangements pass. That
    hoist is defence against widening the clause later, and the reason lives in
    a comment beside it.
    """
    ablated, full = _two_runs(tmp_path)
    full.write_text("not json at all")
    monkeypatch.chdir(tmp_path)

    result = runner.invoke(app, ["compare", str(ablated), str(full)])

    assert result.exit_code == 1
    assert "parsing results" in result.output


@pytest.mark.parametrize(
    "argv",
    [
        ["report", "demo", "--format", "xml"],
        ["compare", "a", "b", "-f", "yaml"],
        ["list", "demo", "--format", "bogus"],
    ],
)
def test_an_unknown_format_is_refused_as_bad_input(argv) -> None:
    result = runner.invoke(app, argv)

    # CI forces color, so typer's error panel arrives with ANSI codes in it.
    output = re.sub(r"\x1b\[[0-9;]*m", "", result.output)
    # Exit 1, not click's 2: to CI, 2 means the eval could not run.
    assert result.exit_code == 1
    assert "Invalid value for '--format'" in output


def test_json_carries_the_numbers_the_table_prints(monkeypatch, tmp_path) -> None:
    # The table is a shell over the comparison; a number it prints that the
    # JSON lacks would leave an agent on --format json reading less.
    def side(minute: int, outcome: Outcome, fired: bool) -> Path:
        # One attempt of 1000 tokens, asserting it activates `mine`.
        attempt = AttemptRecord(
            attempt=1,
            output="",
            duration_seconds=4.0,
            outcome=outcome,
            usage=TokenUsage(input_tokens=1000),
            activated=["mine"] if fired else [],
            activation_passed=fired,
            judge_seconds=2.0,
        )
        ts = datetime(2026, 8, 4, 10, minute, tzinfo=timezone.utc)
        return _write_run(
            tmp_path,
            "demo",
            ts,
            ablated=[],
            skills=["mine"],
            attempt=attempt,
            expected=["mine"],
        )

    a = side(0, Outcome.PASS, True)
    b = side(30, Outcome.TASK_FAIL, False)
    monkeypatch.chdir(tmp_path)
    result = runner.invoke(app, ["compare", str(a), str(b), "--format", "json"])
    assert result.exit_code == 0, result.output

    data = json.loads(result.output)
    for side in ("a_usage", "b_usage"):
        assert data[side]["tokens_per_attempt"] == 1000
        assert data[side]["wall_per_attempt"] == 4.0
        assert data[side]["judge_per_attempt"] == 2.0
    assert data["a_matched_activation_avg"] == 1.0
    assert data["b_matched_activation_avg"] == 0.0
    assert data["aggregate_activation_delta"] == -1.0
    assert data["regressions"] == ["alpha"]
    assert data["activation_regressions"] == ["alpha"]
    assert data["unmeasured"] == []
    assert data["has_regression"] is True
    assert data["aggregate_delta"] == -1.0


def test_report_reads_the_run_it_is_named_and_verbose_shows_a_pass(
    monkeypatch, tmp_path
) -> None:
    for minute, output in ((0, "first output"), (30, "second output")):
        attempt = AttemptRecord(
            attempt=1, output=output, duration_seconds=1.0, outcome=Outcome.PASS
        )
        ts = datetime(2026, 8, 4, 10, minute, tzinfo=timezone.utc)
        _write_run(tmp_path, "demo", ts, ablated=[], skills=[], attempt=attempt)
    monkeypatch.chdir(tmp_path)

    quiet = runner.invoke(app, ["report", "demo", "--run", "2026-08-04T10-00-00Z"])
    assert quiet.exit_code == 0, quiet.output
    assert "first output" not in quiet.output

    named = runner.invoke(
        app, ["report", "demo", "--run", "2026-08-04T10-00-00Z", "--verbose"]
    )
    assert named.exit_code == 0, named.output
    assert "first output" in named.output
    latest = runner.invoke(app, ["report", "demo", "-v"])
    assert "second output" in latest.output


def test_compare_verbose_adds_pass_at_k(monkeypatch, tmp_path) -> None:
    a, b = (
        _write_run(
            tmp_path,
            "demo",
            datetime(2026, 8, 4, 10, minute, tzinfo=timezone.utc),
            ablated=[],
            skills=[],
        )
        for minute in (0, 30)
    )
    monkeypatch.chdir(tmp_path)

    plain = runner.invoke(app, ["compare", str(a), str(b)])
    verbose = runner.invoke(app, ["compare", str(a), str(b), "--verbose"])

    assert plain.exit_code == verbose.exit_code == 0, verbose.output
    assert "pass@k" not in plain.output
    assert "pass@k" in verbose.output
    assert "pass^k" in verbose.output


def test_report_json_is_the_saved_run_plus_its_usage_totals(
    monkeypatch, tmp_path
) -> None:
    ts = datetime(2026, 8, 4, 10, 0, tzinfo=timezone.utc)
    path = _write_run(tmp_path, "demo", ts, ablated=[], skills=["mine"])
    monkeypatch.chdir(tmp_path)

    result = runner.invoke(app, ["report", "demo", "--format", "json"])

    assert result.exit_code == 0, result.output
    data = json.loads(result.output)
    assert data.pop("usage_totals")["attempts"] == 1
    assert RunResults.model_validate(data) == RunResults.model_validate_json(
        path.read_text()
    )


def test_compare_tools_row_and_json_when_both_sides_report_tool_time(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setattr("caliper.reporter.console", Console(width=160, no_color=True))
    a = _write_run(
        tmp_path,
        "demo",
        datetime(2026, 8, 4, 10, 0, tzinfo=timezone.utc),
        ablated=[],
        skills=["mine"],
        attempt=AttemptRecord(
            attempt=1,
            output="ok",
            duration_seconds=10.0,
            outcome=Outcome.PASS,
            tool_seconds=4.0,
        ),
    )
    b = _write_run(
        tmp_path,
        "demo",
        datetime(2026, 8, 4, 10, 30, tzinfo=timezone.utc),
        ablated=[],
        skills=["mine"],
        attempt=AttemptRecord(
            attempt=1,
            output="ok",
            duration_seconds=15.0,
            outcome=Outcome.PASS,
            tool_seconds=10.0,
        ),
    )
    monkeypatch.chdir(tmp_path)

    table = runner.invoke(app, ["compare", str(a), str(b)])
    assert table.exit_code == 0, table.output
    tools_row = next(
        ln for ln in table.output.splitlines() if "Tools" in ln and "│" in ln
    )
    assert [c.strip() for c in tools_row.split("│")[1:-1]] == [
        "Tools",
        "4s  4.0s each",
        "10s  10.0s each",
        "+150%",
    ]
    assert "regression" not in table.output

    as_json = runner.invoke(app, ["compare", str(a), str(b), "--format", "json"])
    assert as_json.exit_code == 0, as_json.output
    data = json.loads(as_json.output)
    assert data["a_usage"]["tool_seconds"] == pytest.approx(4.0)
    assert data["b_usage"]["tool_seconds"] == pytest.approx(10.0)
    assert data["a_usage"]["tool_per_attempt"] == pytest.approx(4.0)
    assert data["b_usage"]["tool_per_attempt"] == pytest.approx(10.0)
    assert data["tool_delta"] == pytest.approx(6.0)
    # Tool time rose sharply, yet cost is never a regression.
    assert data["has_regression"] is False
    assert data["regressions"] == []


@pytest.mark.parametrize("legacy_first", [True, False])
def test_compare_legacy_vs_new_omits_tools_row_and_sets_tool_delta_none(
    monkeypatch, tmp_path, legacy_first: bool
) -> None:
    monkeypatch.setattr("caliper.reporter.console", Console(width=160, no_color=True))
    legacy = _write_run(
        tmp_path,
        "demo",
        datetime(2026, 8, 4, 10, 0, tzinfo=timezone.utc),
        ablated=[],
        skills=["mine"],
        attempt=AttemptRecord(
            attempt=1,
            output="ok",
            duration_seconds=10.0,
            outcome=Outcome.PASS,
            tool_seconds=None,
        ),
    )
    # Strip `tool_seconds` from the saved JSON to mirror a pre-#391 run file.
    raw = json.loads(legacy.read_text(encoding="utf-8"))
    raw["task_results"][0]["attempts"][0].pop("tool_seconds", None)
    legacy.write_text(json.dumps(raw), encoding="utf-8")

    new = _write_run(
        tmp_path,
        "demo",
        datetime(2026, 8, 4, 10, 30, tzinfo=timezone.utc),
        ablated=[],
        skills=["mine"],
        attempt=AttemptRecord(
            attempt=1,
            output="ok",
            duration_seconds=12.0,
            outcome=Outcome.PASS,
            tool_seconds=6.0,
        ),
    )
    first, second = (legacy, new) if legacy_first else (new, legacy)
    monkeypatch.chdir(tmp_path)

    table = runner.invoke(app, ["compare", str(first), str(second)])
    assert table.exit_code == 0, table.output
    assert "Wall" in table.output
    assert "Tools" not in table.output

    as_json = runner.invoke(
        app, ["compare", str(first), str(second), "--format", "json"]
    )
    assert as_json.exit_code == 0, as_json.output
    data = json.loads(as_json.output)
    assert data["tool_delta"] is None
    legacy_key, new_key = (
        ("a_usage", "b_usage") if legacy_first else ("b_usage", "a_usage")
    )
    assert data[legacy_key]["tool_timed_attempts"] == 0
    assert data[legacy_key]["tool_seconds"] == 0.0
    assert data[new_key]["tool_timed_attempts"] == 1
    assert data[new_key]["tool_seconds"] == pytest.approx(6.0)


def test_compare_tools_delta_from_zero_renders_subsecond_duration(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setattr("caliper.reporter.console", Console(width=160, no_color=True))
    a = _write_run(
        tmp_path,
        "demo",
        datetime(2026, 8, 4, 10, 0, tzinfo=timezone.utc),
        ablated=[],
        skills=["mine"],
        attempt=AttemptRecord(
            attempt=1,
            output="ok",
            duration_seconds=5.0,
            outcome=Outcome.PASS,
            tool_seconds=0.0,
        ),
    )
    b = _write_run(
        tmp_path,
        "demo",
        datetime(2026, 8, 4, 10, 30, tzinfo=timezone.utc),
        ablated=[],
        skills=["mine"],
        attempt=AttemptRecord(
            attempt=1,
            output="ok",
            duration_seconds=5.4,
            outcome=Outcome.PASS,
            tool_seconds=0.4,
        ),
    )
    monkeypatch.chdir(tmp_path)

    table = runner.invoke(app, ["compare", str(a), str(b)])
    assert table.exit_code == 0, table.output
    tools_row = next(
        ln for ln in table.output.splitlines() if "Tools" in ln and "│" in ln
    )
    assert [c.strip() for c in tools_row.split("│")[1:-1]] == [
        "Tools",
        "0s  0.0s each",
        "0s  0.4s each",
        "+0.4s",
    ]
    assert "+0s" not in tools_row
