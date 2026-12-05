from __future__ import annotations

from datetime import datetime, timezone

import pytest
from conftest import (
    ScriptedHarness,
    ScriptedJudge,
    agent_result,
    failed_result,
    in_turn,
    task_result,
)
from typer.testing import CliRunner

from caliper.commands.list_cmd import _score_cell
from caliper.harness.base import (
    ConversationTurn,
)
from caliper.main import app
from caliper.reporter import RULE_GLYPH, UNUSABLE_GLYPH, _success_cell
from caliper.runner import run
from caliper.schema.results import (
    AggregateScore,
    AttemptRecord,
    Outcome,
    RunMeta,
    RunResults,
    TaskResult,
)
from caliper.schema.spec import EvalSpec, TaskSpec

# --- scoring --------------------------------------------------------------


def test_not_checked_is_neither_usable_nor_noise():
    assert Outcome.NOT_CHECKED.is_usable is False
    assert Outcome.NOT_CHECKED.is_execution_noise is False
    # But the agent ran, so its activation observation is trustworthy.
    assert Outcome.NOT_CHECKED.is_activation_usable is True


def test_not_checked_does_not_inflate_the_unusable_count():
    task = task_result(*[Outcome.NOT_CHECKED] * 3)
    assert task.usable == 0
    assert task.unusable == 0
    assert task.score is None


def test_judge_errors_are_still_counted_as_noise():
    assert task_result(Outcome.JUDGE_ERROR, Outcome.PASS).unusable == 1


def test_usable_is_derived_not_subtracted():
    # len - unusable would give 3 here; only the PASS got a fair shot.
    tr = TaskResult(
        task_id="t",
        task_name="t",
        attempts=[
            AttemptRecord(
                attempt=1, output="", duration_seconds=1.0, outcome=Outcome.NOT_CHECKED
            ),
            AttemptRecord(
                attempt=2, output="", duration_seconds=1.0, outcome=Outcome.NOT_CHECKED
            ),
            AttemptRecord(
                attempt=3, output="", duration_seconds=1.0, outcome=Outcome.PASS
            ),
        ],
    )
    assert tr.usable == 1
    assert tr.score == 1.0


# --- the runner skips the judge -------------------------------------------


def test_runner_skips_the_paid_judge_for_an_activates_only_task(tmp_path):
    spec_path = tmp_path / "s.eval.yaml"
    spec_path.write_text("tasks: []\n")
    judge = ScriptedJudge()

    results = run(
        spec=EvalSpec(
            skills=[],
            tasks=[
                TaskSpec(
                    id="task-001",
                    name="silence expected",
                    prompt="What is the capital of France?",
                    activates=[],
                )
            ],
        ),
        spec_path=spec_path,
        harness=ScriptedHarness(
            agent_result(
                transcript=[ConversationTurn(role="assistant", content="Paris.")],
                final_output="Paris.",
            )
        ),
        judge=judge,
        k=2,
        workers=1,
        timeout=30,
    )

    tr = results.task_results[0]
    assert judge.calls == 0
    assert [a.outcome for a in tr.attempts] == [Outcome.NOT_CHECKED] * 2
    # No execution signal, and crucially no error reported.
    assert tr.score is None
    assert tr.unusable == 0


# --- rendering ------------------------------------------------------------


def _trigger_task() -> TaskResult:
    return TaskResult(
        task_id="t",
        task_name="silence expected",
        attempts=[
            AttemptRecord(
                attempt=n,
                output="",
                duration_seconds=1.0,
                outcome=Outcome.NOT_CHECKED,
                activated=[],
                activation_passed=True,
            )
            for n in (1, 2)
        ],
        activation_expected=[],
    )


def test_trigger_only_task_reads_as_a_skip_not_an_error():
    task = _trigger_task()
    assert task.trigger_only is True
    cell = _success_cell(task, k=2)
    # No rate and no marks: "0%" or a row of ⊘ would read as a failure.
    assert cell.plain.split() == ["—", "probe"]
    assert all(str(span.style) == "dim" for span in cell.spans)


def test_a_trigger_probes_tokens_are_not_reported_as_wasted_spend():
    # It spent those tokens producing a real activation measurement.
    from caliper.schema.results import TokenUsage, UsageTotals

    tr = TaskResult(
        task_id="t",
        task_name="t",
        attempts=[
            AttemptRecord(
                attempt=1,
                output="",
                duration_seconds=3.0,
                outcome=Outcome.NOT_CHECKED,
                usage=TokenUsage(input_tokens=24000, output_tokens=10),
            )
        ],
    )
    totals = UsageTotals.from_task_results([tr])
    assert totals.unusable_attempts == 0
    assert totals.unusable_tokens == 0
    assert totals.total_tokens == 24010


# --- regressions found in review ------------------------------------------


def test_trigger_only_survives_one_timeout_among_k():
    # Keyed on "no execution verdict", not unanimity: a single timeout must not
    # flip a correct trigger probe back to 0/3 UNUSABLE.
    tr = TaskResult(
        task_id="t",
        task_name="t",
        attempts=[
            AttemptRecord(
                attempt=1, output="", duration_seconds=1.0, outcome=Outcome.NOT_CHECKED
            ),
            AttemptRecord(
                attempt=2, output="", duration_seconds=1.0, outcome=Outcome.TIMEOUT
            ),
        ],
        activation_expected=[],
    )
    assert tr.trigger_only is True
    assert _success_cell(tr, k=2).plain.split() == ["—", "probe"]


def test_a_task_with_a_real_verdict_is_not_trigger_only():
    tr = TaskResult(
        task_id="t",
        task_name="t",
        attempts=[
            AttemptRecord(
                attempt=1, output="", duration_seconds=1.0, outcome=Outcome.PASS
            ),
            AttemptRecord(
                attempt=2, output="", duration_seconds=1.0, outcome=Outcome.NOT_CHECKED
            ),
        ],
    )
    assert tr.trigger_only is False


def test_a_timeout_records_activation_as_unobserved_not_as_empty(tmp_path):
    # A truncated transcript yields no evidence either way. Recording `[]` would
    # put a fabricated "the description never fired" into the saved JSON.
    skill_dir = tmp_path / "s"
    skill_dir.mkdir()
    (skill_dir / "SKILL.md").write_text("---\nname: mine\ndescription: d\n---\nbody")
    spec_path = tmp_path / "s.eval.yaml"
    spec_path.write_text("tasks: []\n")

    results = run(
        spec=EvalSpec(
            skills=[str(skill_dir / "SKILL.md")],
            tasks=[TaskSpec(id="task-001", name="t", prompt="p", activates=["mine"])],
        ),
        spec_path=spec_path,
        harness=ScriptedHarness(
            failed_result(error=None, exit_code=124, timed_out=True)
        ),
        judge=ScriptedJudge(),
        k=1,
        workers=1,
        timeout=30,
    )

    attempt = results.task_results[0].attempts[0]
    assert attempt.outcome is Outcome.TIMEOUT
    assert attempt.activated is None
    assert attempt.activation_passed is None


def test_a_healthy_trigger_probe_resets_the_fail_fast_streak(tmp_path):
    spec_path = tmp_path / "s.eval.yaml"
    spec_path.write_text("tasks: []\n")
    timeout = failed_result(error=None, exit_code=124, timed_out=True)
    harness = ScriptedHarness(in_turn(timeout, agent_result(), timeout, agent_result()))
    judge = ScriptedJudge()

    results = run(
        spec=EvalSpec(tasks=[TaskSpec(name="silence", prompt="p", activates=[])]),
        spec_path=spec_path,
        harness=harness,
        judge=judge,
        k=4,
        workers=1,
        timeout=30,
        fail_fast_unusable=2,
    )

    attempts = results.task_results[0].attempts
    assert [attempt.attempt for attempt in attempts] == [1, 2, 3, 4]
    assert [attempt.outcome for attempt in attempts] == [
        Outcome.TIMEOUT,
        Outcome.NOT_CHECKED,
        Outcome.TIMEOUT,
        Outcome.NOT_CHECKED,
    ]
    assert harness.calls == 4
    assert judge.calls == 0


# --- every reader tells the same story ------------------------------------


def _trigger_only_run() -> RunResults:
    """A spec whose every task is a trigger probe: nothing execution was asked."""
    return RunResults(
        run=RunMeta(
            spec="probes",
            timestamp=datetime(2026, 7, 3, tzinfo=timezone.utc),
            k=2,
            backend="claude-code",
            era="install-and-discover",
        ),
        skill_snapshots=[],
        task_results=[_trigger_task()],
        # What the runner builds for such a run: an average over no scored task.
        aggregate=AggregateScore(avg_score=0.0, scored_tasks=0, per_task=[]),
    )


def test_an_unmeasured_run_has_no_headline() -> None:
    assert _trigger_only_run().aggregate.measured is False


def test_list_renders_an_unmeasured_run_as_skipped_not_zero(
    monkeypatch, tmp_path
) -> None:
    """The listing and the report must not disagree about the same file.

    `list` printed ``avg_score`` unconditionally, so an all-trigger-probe run —
    in which nothing failed, because nothing was asked — read as ``0.0%``: the
    exact fabricated failure ``not_checked`` exists to prevent.
    """
    results = _trigger_only_run()
    out = tmp_path / ".caliper" / "results" / "probes"
    out.mkdir(parents=True)
    (out / "2026-07-03T10-00-00Z.json").write_text(results.model_dump_json())
    monkeypatch.chdir(tmp_path)

    listed = CliRunner().invoke(app, ["list", "probes"])

    assert listed.exit_code == 0, listed.stdout
    assert "2026-07-03T10-00-00Z" in listed.stdout
    assert "0.0%" not in listed.stdout
    assert "no execution checks" in listed.stdout
    assert "no usable attempts" not in listed.stdout


def test_list_still_prints_a_measured_score() -> None:
    """The skip is keyed on `measured`, not on the number being zero.

    A run that really did score 0% must still say so.
    """
    results = _trigger_only_run()
    results.aggregate = AggregateScore(avg_score=0.0, scored_tasks=1, per_task=[])

    assert _score_cell(results) == "0.0%"


def test_an_interrupted_unmeasured_run_keeps_its_marker() -> None:
    """Both facts are provenance, and neither displaces the other.

    A run can stop early *and* have measured nothing; dropping the marker there
    left the "stopped early" legend explaining a glyph nowhere on screen.
    """
    results = _trigger_only_run()
    results.run.interrupted = True

    cell = _score_cell(results)

    assert RULE_GLYPH in cell
    assert UNUSABLE_GLYPH in cell


def _unusable_run(
    *outcomes: Outcome,
    spec: str = "broken",
    extra_tasks: tuple[TaskResult, ...] = (),
) -> RunResults:
    task = TaskResult(
        task_id="task-001",
        task_name="Execution task",
        attempts=[
            AttemptRecord(attempt=n, output="", duration_seconds=1.0, outcome=o)
            for n, o in enumerate(outcomes, start=1)
        ],
    )
    tasks = [*extra_tasks, task]
    return RunResults(
        run=RunMeta(
            spec=spec,
            timestamp=datetime(2026, 7, 3, tzinfo=timezone.utc),
            k=max(len(outcomes), 1),
            backend="claude-code",
            era="install-and-discover",
        ),
        skill_snapshots=[],
        task_results=tasks,
        aggregate=AggregateScore.from_task_results(tasks, k=max(len(outcomes), 1)),
    )


def _save_run(root, results: RunResults, stem: str = "2026-07-03T10-00-00Z") -> None:
    out = root / ".caliper" / "results" / results.run.spec
    out.mkdir(parents=True, exist_ok=True)
    (out / f"{stem}.json").write_text(results.model_dump_json())


@pytest.mark.parametrize(
    "outcome",
    [Outcome.TIMEOUT, Outcome.INFRA_ERROR, Outcome.JUDGE_ERROR],
)
def test_list_labels_all_unusable_execution_runs_as_no_usable_attempts(
    monkeypatch, tmp_path, outcome: Outcome
) -> None:
    _save_run(tmp_path, _unusable_run(outcome, outcome))
    monkeypatch.chdir(tmp_path)

    for argv in (["list", "broken"], ["list"]):
        listed = CliRunner().invoke(app, argv)
        assert listed.exit_code == 0, listed.stdout
        assert "0.0%" not in listed.stdout
        assert "no usable attempts" in listed.stdout
        assert "no execution checks" not in listed.stdout


def test_list_labels_mixed_spec_with_unusable_execution_task_as_no_usable_attempts(
    monkeypatch, tmp_path
) -> None:
    _save_run(
        tmp_path,
        _unusable_run(
            Outcome.INFRA_ERROR, spec="mixed", extra_tasks=(_trigger_task(),)
        ),
    )
    monkeypatch.chdir(tmp_path)

    listed = CliRunner().invoke(app, ["list", "mixed"])

    assert listed.exit_code == 0, listed.stdout
    assert "no usable attempts" in listed.stdout
    assert "no execution checks" not in listed.stdout


def test_list_explains_both_reasons_when_table_has_probes_and_unusable_runs(
    monkeypatch, tmp_path
) -> None:
    _save_run(tmp_path, _trigger_only_run(), "2026-07-03T10-00-00Z")
    _save_run(tmp_path, _unusable_run(Outcome.TIMEOUT), "2026-07-03T11-00-00Z")
    monkeypatch.chdir(tmp_path)

    listed = CliRunner().invoke(app, ["list"])

    assert listed.exit_code == 0, listed.stdout
    assert "no execution checks or no usable attempts" in listed.stdout


def test_list_handles_zero_task_run_without_claiming_no_execution_checks(
    monkeypatch, tmp_path
) -> None:
    empty = RunResults(
        run=RunMeta(
            spec="empty",
            timestamp=datetime(2026, 7, 3, tzinfo=timezone.utc),
            k=1,
            backend="claude-code",
            era="install-and-discover",
        ),
        skill_snapshots=[],
        task_results=[],
        aggregate=AggregateScore.from_task_results([], k=1),
    )
    _save_run(tmp_path, empty)
    monkeypatch.chdir(tmp_path)

    listed = CliRunner().invoke(app, ["list", "empty"])

    assert listed.exit_code == 0, listed.stdout
    assert "no usable attempts" in listed.stdout
    assert "no execution checks" not in listed.stdout
