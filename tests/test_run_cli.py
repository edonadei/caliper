from __future__ import annotations

import subprocess
from datetime import datetime, timezone
from pathlib import Path

import pytest
from conftest import ScriptedHarness
from typer.testing import CliRunner

from caliper.harness.base import HarnessConfigurationError, LoginRequired
from caliper.main import app
from caliper.reporter import print_results
from caliper.runner import RunAborted
from caliper.runstore import RunStore
from caliper.schema.results import (
    AggregateScore,
    AttemptRecord,
    HookFailure,
    Outcome,
    RunMeta,
    RunResults,
    TaskResult,
)

runner = CliRunner()


class _Progress:
    console = None

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        return False


def test_run_cli_forwards_options_to_run(monkeypatch, tmp_path) -> None:
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text(
        """
skills:
  - ./SKILL.md
tasks:
  - name: One
    prompt: Do it
    assert: assert True
"""
    )
    calls = {}

    def fake_run(**kwargs):
        calls.update(kwargs)
        return RunResults(
            run=RunMeta(
                spec="sample",
                timestamp=datetime(2026, 7, 3, tzinfo=timezone.utc),
                k=kwargs["k"],
                backend="codex",
            ),
            skill_snapshots=[],
            task_results=[],
            aggregate=AggregateScore(avg_score=0.0, per_task=[]),
        )

    monkeypatch.setattr(
        "caliper.commands.engine.get_harness", lambda *args, **kwargs: ScriptedHarness()
    )
    monkeypatch.setattr(
        "caliper.commands.engine.EvalJudge", lambda *args, **kwargs: object()
    )
    monkeypatch.setattr(
        "caliper.commands.run.make_progress", lambda *args, **kwargs: (_Progress(), {})
    )
    monkeypatch.setattr(
        "caliper.commands.run.update_progress", lambda *args, **kwargs: None
    )
    monkeypatch.setattr(
        "caliper.commands.run.print_banner", lambda *args, **kwargs: None
    )
    monkeypatch.setattr(
        "caliper.commands.run.print_results", lambda *args, **kwargs: None
    )
    monkeypatch.setattr("caliper.commands.run.run", fake_run)

    result = runner.invoke(
        app,
        ["run", str(spec_file), "--k", "3", "--workers", "2", "--fail-fast", "2"],
    )

    assert result.exit_code == 0, result.output
    # Explicitly passed flags reach run(...)
    assert calls["k"] == 3
    assert calls["workers"] == 2
    assert calls["fail_fast_unusable"] == 2
    # Defaults flow through unchanged when the flag is omitted
    assert calls["timeout"] == 120
    assert calls["ablate"] == []
    # Omitted: None, so the runner follows the spec's own default.
    assert calls["user_customizations"] is None
    # A requested/reported model mismatch has somewhere to surface (#131).
    assert callable(calls["on_warning"])


def test_run_cli_resolves_backend_and_judge_model_targets(
    monkeypatch, tmp_path
) -> None:
    """--model and --judge-model accept a backend:model compound and split it."""
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text(
        "skills:\n  - ./SKILL.md\n"
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"
    )

    harness_args = {}
    judge_args = {}

    def fake_run(**kwargs):
        return RunResults(
            run=RunMeta(
                spec="sample",
                timestamp=datetime(2026, 7, 3, tzinfo=timezone.utc),
                k=kwargs["k"],
                backend=harness_args["backend"],
                model=harness_args["model"],
            ),
            skill_snapshots=[],
            task_results=[],
            aggregate=AggregateScore(avg_score=0.0, per_task=[]),
        )

    def fake_get_harness(backend, model, effort):
        harness_args.update(backend=backend, model=model, effort=effort)
        return ScriptedHarness()

    def fake_eval_judge(backend, model, effort, **_):
        judge_args.update(backend=backend, model=model, effort=effort)
        return object()

    monkeypatch.setattr("caliper.commands.engine.get_harness", fake_get_harness)
    monkeypatch.setattr("caliper.commands.engine.EvalJudge", fake_eval_judge)
    monkeypatch.setattr(
        "caliper.commands.run.make_progress", lambda *a, **k: (_Progress(), {})
    )
    monkeypatch.setattr("caliper.commands.run.update_progress", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.print_banner", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.print_results", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.run", fake_run)

    result = runner.invoke(
        app,
        [
            "run",
            str(spec_file),
            "--model",
            "codex:gpt-5-codex@high",
            "--judge-model",
            "pi:claude-sonnet-4-6@low",
        ],
    )

    assert result.exit_code == 0, result.output
    assert harness_args == {
        "backend": "codex",
        "model": "gpt-5-codex",
        "effort": "high",
    }
    assert judge_args == {
        "backend": "pi",
        "model": "claude-sonnet-4-6",
        "effort": "low",
    }


def test_run_cli_collects_repeated_ablate_flags(monkeypatch, tmp_path) -> None:
    """--ablate is repeatable; naming every skill is how you get the bare agent."""
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text(
        "skills:\n  - ./SKILL.md\n"
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"
    )
    calls = {}

    def fake_run(**kwargs):
        calls.update(kwargs)
        return RunResults(
            run=RunMeta(
                spec="sample",
                timestamp=datetime(2026, 7, 3, tzinfo=timezone.utc),
                k=kwargs["k"],
                backend="claude-code",
            ),
            skill_snapshots=[],
            task_results=[],
            aggregate=AggregateScore(avg_score=0.0, per_task=[]),
        )

    monkeypatch.setattr(
        "caliper.commands.engine.get_harness", lambda *a, **k: ScriptedHarness()
    )
    monkeypatch.setattr("caliper.commands.engine.EvalJudge", lambda *a, **k: object())
    monkeypatch.setattr(
        "caliper.commands.run.make_progress", lambda *a, **k: (_Progress(), {})
    )
    monkeypatch.setattr("caliper.commands.run.update_progress", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.print_banner", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.print_results", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.run", fake_run)

    result = runner.invoke(
        app, ["run", str(spec_file), "--ablate", "grilling", "--ablate", "docs"]
    )

    assert result.exit_code == 0, result.output
    assert calls["ablate"] == ["grilling", "docs"]


def _finished(timestamp: datetime) -> RunResults:
    """A one-attempt run: a run where nothing ran is deliberately not saved."""
    return RunResults(
        run=RunMeta(
            spec="sample",
            timestamp=timestamp,
            k=1,
            backend="claude-code",
        ),
        skill_snapshots=[],
        task_results=[
            TaskResult(
                task_id="task-001",
                task_name="One",
                attempts=[
                    AttemptRecord(
                        attempt=1,
                        output="done",
                        duration_seconds=0.1,
                        outcome=Outcome.PASS,
                    )
                ],
            )
        ],
        aggregate=AggregateScore(avg_score=1.0, per_task=[]),
    )


def _stub_a_run(monkeypatch, finished: RunResults) -> None:
    monkeypatch.setattr(
        "caliper.commands.engine.get_harness", lambda *a, **k: ScriptedHarness()
    )
    monkeypatch.setattr("caliper.commands.engine.EvalJudge", lambda *a, **k: object())
    monkeypatch.setattr(
        "caliper.commands.run.make_progress", lambda *a, **k: (_Progress(), {})
    )
    monkeypatch.setattr("caliper.commands.run.update_progress", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.print_banner", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.print_results", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.run", lambda **kwargs: finished)


@pytest.mark.parametrize(
    ("argv", "spec_prefix", "forwarded", "shown", "hidden"),
    [
        # The default: one quiet line saying how to isolate, no warning.
        ([], "", None, "without asking", "⚠"),
        (["--user-customizations"], "", True, "⚠ --user-customizations", None),
        (["--no-user-customizations"], "", False, None, "account connectors"),
        # A spec that turns it on gets the full warning, naming itself.
        ([], "user_customizations: true\n", None, "(spec)", None),
    ],
)
def test_run_cli_user_customizations_notice(
    monkeypatch, tmp_path, argv, spec_prefix, forwarded, shown, hidden
) -> None:
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text(
        spec_prefix
        + "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"
    )
    calls = {}
    finished = _finished(datetime(2026, 7, 3, tzinfo=timezone.utc))
    _stub_a_run(monkeypatch, finished)
    monkeypatch.setattr(
        "caliper.commands.engine.get_harness",
        lambda *a, **k: ScriptedHarness(supports_mcp=True),
    )
    monkeypatch.setattr(
        "caliper.commands.run.run", lambda **kw: calls.update(kw) or finished
    )
    monkeypatch.setattr("caliper.commands.run._save_and_report", lambda *a, **k: None)

    result = runner.invoke(app, ["run", str(spec_file), *argv])

    assert result.exit_code == 0, result.output
    assert calls["user_customizations"] is forwarded
    if shown:
        assert shown in result.output
    if hidden:
        assert hidden not in result.output


def test_run_cli_exits_two_after_cleanup_failure(monkeypatch, tmp_path) -> None:
    finished = _finished(datetime(2026, 7, 3, tzinfo=timezone.utc))
    failure = HookFailure(
        task_id="task-001",
        attempt=1,
        phase="cleanup",
        exit_code=9,
        output="cleanup broke",
    )
    finished.run.hook_failures = [failure]
    finished.task_results[0].attempts[0].hook_failures = [failure]
    _stub_a_run(monkeypatch, finished)
    saved = []
    monkeypatch.setattr(
        "caliper.commands.run._save_and_report",
        lambda *args, **kwargs: saved.append(args),
    )
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text(
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"
    )

    result = runner.invoke(app, ["run", str(spec_file), "--k", "1"])

    assert result.exit_code == 2
    assert len(saved) == 1
    assert saved[0][0].task_results[0].attempts[0].outcome is Outcome.PASS


def _with_outcomes(*outcomes: Outcome) -> RunResults:
    finished = _finished(datetime(2026, 7, 3, tzinfo=timezone.utc))
    finished.task_results[0].attempts = [
        AttemptRecord(attempt=i, output="", duration_seconds=0.1, outcome=outcome)
        for i, outcome in enumerate(outcomes, start=1)
    ]
    return finished


def _invoke_run(monkeypatch, tmp_path, finished: RunResults):
    _stub_a_run(monkeypatch, finished)
    saved = []
    monkeypatch.setattr(
        "caliper.commands.run._save_and_report",
        lambda *args, **kwargs: saved.append(args),
    )
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text(
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"
    )
    return runner.invoke(app, ["run", str(spec_file), "--k", "3"]), saved


def test_run_cli_exits_two_when_no_attempt_was_usable(monkeypatch, tmp_path) -> None:
    finished = _with_outcomes(Outcome.INFRA_ERROR, Outcome.INFRA_ERROR, Outcome.TIMEOUT)

    result, saved = _invoke_run(monkeypatch, tmp_path, finished)

    assert result.exit_code == 2, result.output
    assert len(saved) == 1
    assert "2 infra_error" in result.output
    assert "1 timeout" in result.output


def test_run_cli_exits_zero_when_some_attempt_was_usable(monkeypatch, tmp_path) -> None:
    finished = _with_outcomes(Outcome.INFRA_ERROR, Outcome.JUDGE_ERROR, Outcome.PASS)

    result, _ = _invoke_run(monkeypatch, tmp_path, finished)

    assert result.exit_code == 0, result.output


def test_run_cli_exits_zero_for_a_trigger_probe_run(monkeypatch, tmp_path) -> None:
    # NOT_CHECKED is unusable but not noise: nothing went wrong.
    finished = _with_outcomes(Outcome.NOT_CHECKED, Outcome.NOT_CHECKED)

    result, _ = _invoke_run(monkeypatch, tmp_path, finished)

    assert result.exit_code == 0, result.output


def test_report_highlights_cleanup_failure_on_passing_attempt(capfd) -> None:
    finished = _finished(datetime(2026, 7, 3, tzinfo=timezone.utc))
    failure = HookFailure(
        task_id="task-001",
        attempt=1,
        phase="cleanup",
        exit_code=9,
        output="cleanup broke",
    )
    finished.run.hook_failures = [failure]
    finished.task_results[0].attempts[0].hook_failures = [failure]

    print_results(finished)

    output = capfd.readouterr().out
    assert "1 lifecycle hook failed" in output
    assert "cleanup hook exited 9" in output
    assert "cleanup broke" in output
    assert "⊘ hook" in output


def _project(root: Path) -> Path:
    """A git project with its spec in a subdirectory, and no results root yet."""
    (root / ".git").mkdir(parents=True)
    spec_dir = root / "evals"
    spec_dir.mkdir()
    (spec_dir / "sample.eval.yaml").write_text(
        "skills:\n  - ./SKILL.md\n"
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"
    )
    return spec_dir


def test_run_cli_passes_timeout_to_the_run_and_verbose_to_the_report(
    monkeypatch, tmp_path
) -> None:
    finished = _finished(datetime(2026, 7, 3, 12, 30, tzinfo=timezone.utc))
    _stub_a_run(monkeypatch, finished)
    calls: dict = {}
    monkeypatch.setattr(
        "caliper.commands.run.run", lambda **kwargs: calls.update(kwargs) or finished
    )
    monkeypatch.setattr(
        "caliper.commands.run.print_results",
        lambda *args, **kwargs: calls.update(printed=kwargs),
    )
    _project(tmp_path)
    monkeypatch.chdir(tmp_path)

    result = runner.invoke(
        app, ["run", "evals/sample.eval.yaml", "--timeout", "30", "--verbose"]
    )

    assert result.exit_code == 0, result.output
    assert calls["timeout"] == 30
    assert calls["printed"] == {"verbose": True}


def test_run_cli_saves_the_run_at_the_discovered_root(monkeypatch, tmp_path) -> None:
    """`run` files the run at the results root, not beside the spec file.

    Where the file lands *within* a root is the store's business, but which root
    the CLI picks is the CLI's — and it has to be the root every reading command
    resolves, or a spec in a subdirectory files its runs where `report` never
    looks (docs/adr/0022).
    """
    spec_dir = _project(tmp_path)
    _stub_a_run(
        monkeypatch, _finished(datetime(2026, 7, 3, 12, 30, tzinfo=timezone.utc))
    )
    monkeypatch.chdir(tmp_path)

    result = runner.invoke(app, ["run", "evals/sample.eval.yaml"])

    assert result.exit_code == 0, result.output
    assert not (spec_dir / ".caliper").exists(), "the run was filed beside its spec"
    saved = RunStore(tmp_path).resolve("sample")
    assert saved is not None, "the run was not filed at the project's results root"


def test_run_cli_writes_output_to_a_new_directory(monkeypatch, tmp_path) -> None:
    spec_dir = _project(tmp_path)
    finished = _finished(datetime(2026, 7, 3, 12, 30, tzinfo=timezone.utc))
    _stub_a_run(monkeypatch, finished)
    monkeypatch.setattr("caliper.commands.run.print_results", print_results)
    monkeypatch.chdir(tmp_path)
    output = Path("some/new/dir/out.json")

    result = runner.invoke(
        app, ["run", str(spec_dir / "sample.eval.yaml"), "--output", str(output)]
    )

    assert result.exit_code == 0, result.output
    assert RunResults.model_validate_json(output.read_text()) == finished
    assert "Overall" in result.output
    assert "Results saved to" in result.output


def test_run_cli_keeps_report_and_interrupt_exit_if_output_cannot_be_written(
    monkeypatch, tmp_path
) -> None:
    spec_dir = _project(tmp_path)
    finished = _finished(datetime(2026, 7, 3, 12, 30, tzinfo=timezone.utc))
    finished.run.interrupted = True
    _stub_a_run(monkeypatch, finished)
    monkeypatch.setattr("caliper.commands.run.print_results", print_results)
    monkeypatch.chdir(tmp_path)
    output = tmp_path / "existing-directory"
    output.mkdir()

    result = runner.invoke(
        app, ["run", str(spec_dir / "sample.eval.yaml"), "--output", str(output)]
    )

    assert result.exit_code == 130, result.output
    assert "Could not write --output" in result.output
    assert "Overall" in result.output

    assert "Results saved to" in result.output
    saved = RunStore(tmp_path).resolve("sample")
    assert saved is not None
    assert RunResults.model_validate_json(saved.read_text()).run.interrupted


def test_a_run_is_findable_by_report_from_another_directory(
    monkeypatch, tmp_path
) -> None:
    """The bug this rooting exists to close, end to end through the CLI.

    `run` is invoked from the spec's *own* subdirectory — the case that used to
    file results into `evals/.caliper/` — and `report` is then invoked from the
    project root, addressing the run by spec name with no path in hand. Both
    commands discover the same root, so the second finds what the first wrote.
    """
    project = tmp_path / "project"
    spec_dir = _project(project)
    _stub_a_run(monkeypatch, _finished(datetime(2026, 7, 4, 9, 0, tzinfo=timezone.utc)))

    monkeypatch.chdir(spec_dir)
    run_result = runner.invoke(app, ["run", "sample.eval.yaml"])
    assert run_result.exit_code == 0, run_result.output

    monkeypatch.chdir(project)
    report_result = runner.invoke(app, ["report", "sample", "--format", "json"])
    assert report_result.exit_code == 0, report_result.output
    assert "2026-07-04T09:00:00" in report_result.output


def test_report_outside_the_project_does_not_find_its_runs(
    monkeypatch, tmp_path
) -> None:
    """Discovery walks up, never sideways, and stops at the repo boundary.

    The run belongs to `project/`; a sibling directory outside it must not reach
    in, and the message has to say so rather than reading like a typo.
    """
    project = tmp_path / "project"
    _project(project)
    _stub_a_run(monkeypatch, _finished(datetime(2026, 7, 5, 9, 0, tzinfo=timezone.utc)))

    monkeypatch.chdir(project)
    assert runner.invoke(app, ["run", "evals/sample.eval.yaml"]).exit_code == 0

    elsewhere = tmp_path / "elsewhere"
    (elsewhere / ".git").mkdir(parents=True)
    monkeypatch.chdir(elsewhere)

    result = runner.invoke(app, ["report", "sample"])

    assert result.exit_code == 1
    assert "No evaluation results" in result.output


def test_baseline_is_no_longer_an_option(tmp_path) -> None:
    # Retired for --ablate in v0.10.0 and kept as a hidden, erroring flag for
    # the releases after it (docs/adr/0015); now simply unknown.
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text(
        "skills:\n  - ./SKILL.md\n"
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"
    )
    result = runner.invoke(app, ["run", str(spec_file), "--baseline"])
    assert result.exit_code == 1
    assert "No such option" in result.output


def test_run_cli_rejects_fewer_than_one_attempt(monkeypatch, tmp_path) -> None:
    # k=0 schedules nothing, so the run would measure nothing and exit 0.
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text("tasks:\n  - name: One\n    prompt: Do it\n    expect: Done\n")
    for k in ("0", "-1"):
        result = runner.invoke(app, ["run", str(spec_file), "--k", k])

        assert result.exit_code == 1, result.output
        assert "--k" in result.output


def test_run_cli_refuses_unknown_backends_before_any_attempt(
    monkeypatch, tmp_path
) -> None:
    """A misspelt backend is a diagnosis panel and exit 2, not a traceback."""
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text(
        "skills:\n  - ./SKILL.md\n"
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"
    )

    def fake_run(**kwargs):
        raise AssertionError("no attempt should run")

    monkeypatch.setattr("caliper.commands.run.run", fake_run)

    for flag, target in (("--model", "foo:bar"), ("--judge-model", "bogus:x")):
        result = runner.invoke(app, ["run", str(spec_file), flag, target])

        assert result.exit_code == 2, result.output
        assert "Traceback" not in result.output
        assert flag in result.output
        # Names what is wrong and what would be right.
        assert "Unknown backend" in result.output
        assert "claude-code" in result.output
        assert "codex" in result.output


class _NoPromptCli(ScriptedHarness):
    """A judge backend whose CLI is not installed on this machine."""

    def prompt_cli_missing(self) -> bool:
        return True


def test_run_refuses_an_expect_spec_when_the_judge_cli_is_missing(
    monkeypatch, tmp_path
) -> None:
    """Every graded attempt would pay for the agent and land as a judge_error."""
    import caliper.commands.run as run_module

    def refuse_before_any_attempt(**kwargs):
        kwargs["before_attempts"]()
        raise AssertionError("no attempt should be scheduled")

    monkeypatch.setattr(
        "caliper.commands.engine.get_harness", lambda *a, **k: _NoPromptCli()
    )
    monkeypatch.setattr(run_module, "make_progress", lambda *a, **k: (_Progress(), {}))
    monkeypatch.setattr(run_module, "run", refuse_before_any_attempt)
    spec = tmp_path / "s.eval.yaml"
    spec.write_text("tasks:\n  - {name: t, prompt: p, expect: it worked}\n")

    result = runner.invoke(
        app, ["run", str(spec), "--model", "codex", "--judge-model", "pi"]
    )

    assert result.exit_code == 2, result.output
    # CliRunner's capture crops the panel to its first line; the full wording is
    # asserted in tests/test_engine.py.
    assert "--judge-model pi" in result.output


def test_run_ignores_a_missing_judge_cli_when_no_task_has_expect(
    monkeypatch, tmp_path
) -> None:
    """An assert-only spec never calls the judge's CLI, so it need not exist."""
    import caliper.commands.run as run_module

    ran = []

    def fake_run(**kwargs):
        kwargs["before_attempts"]()
        ran.append(True)
        return RunResults(
            run=RunMeta(
                spec="s",
                timestamp=datetime(2026, 7, 3, tzinfo=timezone.utc),
                k=kwargs["k"],
                backend="scripted",
            ),
            skill_snapshots=[],
            task_results=[],
            aggregate=AggregateScore(avg_score=0.0, per_task=[]),
        )

    monkeypatch.setattr(
        "caliper.commands.engine.get_harness", lambda *a, **k: _NoPromptCli()
    )
    monkeypatch.setattr("caliper.commands.engine.EvalJudge", lambda *a, **k: object())
    monkeypatch.setattr(run_module, "make_progress", lambda *a, **k: (_Progress(), {}))
    monkeypatch.setattr(run_module, "print_banner", lambda *a, **k: None)
    monkeypatch.setattr(run_module, "print_results", lambda *a, **k: None)
    monkeypatch.setattr(run_module, "run", fake_run)
    monkeypatch.chdir(tmp_path)
    spec = tmp_path / "s.eval.yaml"
    spec.write_text("tasks:\n  - {name: t, prompt: p, assert: 'assert True'}\n")

    result = runner.invoke(app, ["run", str(spec)])

    assert ran, result.output


@pytest.mark.parametrize(
    ("flag", "value"),
    [("--k", "0"), ("--workers", "0"), ("--timeout", "0"), ("--timeout", "-5")],
)
def test_run_rejects_a_value_below_one_before_running(
    monkeypatch, tmp_path, flag, value
) -> None:
    import caliper.commands.run as run_module

    def never_run(**_: object):
        raise AssertionError("run() should not be reached")

    monkeypatch.setattr(run_module, "run", never_run)
    spec = tmp_path / "s.eval.yaml"
    spec.write_text("tasks:\n  - {name: t, prompt: p, assert: 'assert True'}\n")

    result = runner.invoke(app, ["run", str(spec), flag, value])

    assert result.exit_code == 1
    assert f"{flag} must be at least 1" in result.output


def test_a_cheat_stays_flagged_in_live_progress_after_later_attempts(
    monkeypatch, tmp_path
) -> None:
    from caliper.runner import AttemptEvent

    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text(
        "skills:\n  - ./SKILL.md\n"
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"
    )
    updates = []

    def fake_run(**kwargs):
        task_id = kwargs["spec"].tasks[0].id
        for n, outcome in enumerate((Outcome.CHEAT, Outcome.PASS, Outcome.PASS), 1):
            kwargs["on_attempt_done"](AttemptEvent(task_id, n, outcome))
        return RunResults(
            run=RunMeta(
                spec="sample",
                timestamp=datetime(2026, 7, 3, tzinfo=timezone.utc),
                k=kwargs["k"],
                backend="codex",
            ),
            skill_snapshots=[],
            task_results=[],
            aggregate=AggregateScore(avg_score=0.0, per_task=[]),
        )

    monkeypatch.setattr(
        "caliper.commands.engine.get_harness", lambda *a, **k: ScriptedHarness()
    )
    monkeypatch.setattr("caliper.commands.engine.EvalJudge", lambda *a, **k: object())
    monkeypatch.setattr(
        "caliper.commands.run.make_progress", lambda *a, **k: (_Progress(), {})
    )
    monkeypatch.setattr(
        "caliper.commands.run.update_progress",
        lambda *a, **k: updates.append(Outcome.CHEAT in k["by_attempt"].values()),
    )
    monkeypatch.setattr("caliper.commands.run.print_banner", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.print_results", lambda *a, **k: None)
    monkeypatch.setattr("caliper.commands.run.run", fake_run)

    result = runner.invoke(app, ["run", str(spec_file), "--k", "3"])

    assert result.exit_code == 0, result.output
    assert updates == [True, True, True]


# --- offering the backend's login ---------------------------------------------

_CLAUDE_LOGIN = ["claude", "auth", "login"]


def _lapsed_login() -> LoginRequired:
    return LoginRequired(
        "Run `claude auth login`.", backend="claude-code", command=_CLAUDE_LOGIN
    )


def _stop_the_run_with(
    monkeypatch, tmp_path, stop: Exception, *, interactive: bool | None
) -> list[str]:
    """Stub a run that stops with ``stop``; returns the argv it was invoked with.

    ``interactive=None`` keeps the real terminal check, which CliRunner fails.
    """
    import caliper.commands.run as run_module

    def stopped(**_: object):
        raise stop

    _stub_a_run(monkeypatch, _finished(datetime(2026, 7, 3, tzinfo=timezone.utc)))
    monkeypatch.setattr(run_module, "run", stopped)
    if interactive is not None:
        monkeypatch.setattr(run_module, "_interactive", lambda: interactive)
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text(
        "tasks:\n  - name: One\n    prompt: Do it\n    assert: assert True\n"
    )
    argv = ["/venv/bin/caliper", "run", str(spec_file), "--k", "1"]
    monkeypatch.setattr("sys.argv", argv)
    monkeypatch.setattr("sys.executable", "/venv/bin/python")
    monkeypatch.setattr("sys.orig_argv", ["python", *argv])
    return argv


def _fake_login(monkeypatch, returncode: int) -> tuple[list, list]:
    """Fake the login command and the re-exec; returns what each was given."""
    logins: list[list[str]] = []
    reruns: list[tuple[str, list[str]]] = []

    def login(cmd, **kwargs):
        logins.append(cmd)
        return subprocess.CompletedProcess(cmd, returncode)

    def rerun(file, args):
        reruns.append((file, list(args)))
        raise SystemExit(0)

    monkeypatch.setattr("caliper.commands.run.subprocess.run", login)
    monkeypatch.setattr("caliper.commands.run.os.execv", rerun)
    return logins, reruns


def _invoke(argv: list[str], answer: str = ""):
    return runner.invoke(app, argv[1:], input=answer)


def test_a_login_stop_off_a_terminal_names_the_command_and_waits_for_nothing(
    monkeypatch, tmp_path
) -> None:
    argv = _stop_the_run_with(monkeypatch, tmp_path, _lapsed_login(), interactive=None)
    logins, reruns = _fake_login(monkeypatch, 0)

    result = _invoke(argv, answer="y\n")

    assert result.exit_code == 2, result.output
    assert "Not logged in" in result.output
    assert "claude auth login" in result.output
    assert "Log in to" not in result.output
    assert (logins, reruns) == ([], [])


def test_yes_logs_in_then_reruns_the_same_command(monkeypatch, tmp_path) -> None:
    # Mid-run, so the attempts already paid for are saved before anyone is asked.
    partial = _finished(datetime(2026, 7, 3, tzinfo=timezone.utc))
    stop = RunAborted(_lapsed_login(), partial)
    argv = _stop_the_run_with(monkeypatch, tmp_path, stop, interactive=True)
    saved = []
    monkeypatch.setattr(
        "caliper.commands.run._save_and_report", lambda *a, **k: saved.append(a[0])
    )
    logins, reruns = _fake_login(monkeypatch, 0)

    result = _invoke(argv, answer="y\n")

    assert result.exit_code == 0, result.output
    assert "Log in to claude-code now with `claude auth login`?" in result.output
    assert saved == [partial]
    assert logins == [["claude", "auth", "login"]]
    assert reruns == [("/venv/bin/python", ["/venv/bin/python", *argv])]


# Ctrl-D at the prompt declines too, rather than exiting 1 as bad input would.
@pytest.mark.parametrize("answer", ["n\n", ""])
def test_no_exits_two_without_logging_in(monkeypatch, tmp_path, answer) -> None:
    argv = _stop_the_run_with(monkeypatch, tmp_path, _lapsed_login(), interactive=True)
    logins, reruns = _fake_login(monkeypatch, 0)

    result = _invoke(argv, answer=answer)

    assert result.exit_code == 2, result.output
    assert "Log in to claude-code now" in result.output
    assert (logins, reruns) == ([], [])


def test_a_failed_login_exits_two_without_rerunning(monkeypatch, tmp_path) -> None:
    argv = _stop_the_run_with(monkeypatch, tmp_path, _lapsed_login(), interactive=True)
    logins, reruns = _fake_login(monkeypatch, 1)

    result = _invoke(argv, answer="y\n")

    assert result.exit_code == 2, result.output
    assert logins == [["claude", "auth", "login"]]
    assert "`claude auth login` did not complete the login." in result.output
    assert reruns == []


def test_a_login_command_that_cannot_start_exits_two(monkeypatch, tmp_path) -> None:
    argv = _stop_the_run_with(monkeypatch, tmp_path, _lapsed_login(), interactive=True)
    _, reruns = _fake_login(monkeypatch, 0)

    def missing(command):
        raise FileNotFoundError(2, "No such file or directory", command[0])

    monkeypatch.setattr("caliper.commands.run.subprocess.run", missing)

    result = _invoke(argv, answer="y\n")

    assert result.exit_code == 2, result.output
    assert "Could not run `claude auth login`" in result.output
    assert reruns == []


@pytest.mark.parametrize(
    "stop",
    [
        HarnessConfigurationError("Your organization disabled Claude Code."),
        # pi logs in only from its own terminal UI: nothing to run for it.
        LoginRequired("Run `pi`, then `/login`.", backend="pi", command=None),
    ],
)
def test_a_stop_with_no_login_command_never_asks(monkeypatch, tmp_path, stop) -> None:
    argv = _stop_the_run_with(monkeypatch, tmp_path, stop, interactive=True)
    logins, reruns = _fake_login(monkeypatch, 0)

    result = _invoke(argv, answer="y\n")

    assert result.exit_code == 2, result.output
    assert "Log in to" not in result.output
    assert (logins, reruns) == ([], [])


class _Tty:
    def isatty(self) -> bool:
        return True

    def fileno(self) -> int:
        return 0


def _human_terminal(monkeypatch, terminal_group: int = 4242) -> None:
    # A terminal on both ends, outside CI and any coding agent.
    import caliper.commands.run as run_module

    for var in ("CI", *run_module._CODING_AGENT_MARKERS):
        monkeypatch.delenv(var, raising=False)
    monkeypatch.setattr("sys.stdin", _Tty())
    monkeypatch.setattr("sys.stdout", _Tty())
    monkeypatch.setattr("os.getpgrp", lambda: 4242, raising=False)
    monkeypatch.setattr("os.tcgetpgrp", lambda _fd: terminal_group, raising=False)


@pytest.mark.parametrize(("terminal_group", "asks"), [(4242, True), (999, False)])
def test_only_the_foreground_job_is_asked(monkeypatch, terminal_group, asks) -> None:
    # A run started with `&` keeps the terminal but would stop on reading it.
    import caliper.commands.run as run_module

    _human_terminal(monkeypatch, terminal_group)

    assert run_module._interactive() is asks


@pytest.mark.parametrize(
    ("env_var", "value"),
    [
        ("ANTIGRAVITY_AGENT", "1"),
        ("CLAUDECODE", "1"),
        ("CODEX_CI", "1"),
        ("CODEX_SANDBOX", "seatbelt"),
        ("OPENCODE", "1"),
    ],
)
def test_agent_ptys_are_never_asked(monkeypatch, env_var, value) -> None:
    import caliper.commands.run as run_module

    _human_terminal(monkeypatch)
    monkeypatch.setenv(env_var, value)

    assert run_module._interactive() is False


def test_a_dumb_terminal_with_a_human_is_still_asked(monkeypatch) -> None:
    # Emacs `M-x shell` sets TERM=dumb on a real foreground PTY, and the
    # [y/N] prompt works there.
    import caliper.commands.run as run_module

    _human_terminal(monkeypatch)
    monkeypatch.setenv("TERM", "dumb")

    assert run_module._interactive() is True


def _results_root_is_a_file(tmp_path, monkeypatch) -> None:
    (tmp_path / ".caliper").mkdir()
    (tmp_path / ".caliper" / "results").write_text("")
    monkeypatch.chdir(tmp_path)


def test_run_refuses_an_unusable_results_root_before_any_attempt(
    monkeypatch, tmp_path
) -> None:
    """Otherwise every attempt is paid for and then the save fails."""
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text("tasks:\n  - name: One\n    prompt: Do it\n    assert: x\n")
    _stub_a_run(monkeypatch, _finished(datetime(2026, 7, 3, tzinfo=timezone.utc)))

    def no_run(**kwargs):
        raise AssertionError("ran with an unusable results root")

    monkeypatch.setattr("caliper.commands.run.run", no_run)
    _results_root_is_a_file(tmp_path, monkeypatch)

    result = runner.invoke(app, ["run", str(spec_file)])

    assert result.exit_code == 2, result.output
    assert "Cannot save runs" in result.output


def test_a_run_whose_save_fails_is_kept_elsewhere(monkeypatch, tmp_path) -> None:
    spec_file = tmp_path / "sample.eval.yaml"
    spec_file.write_text("tasks:\n  - name: One\n    prompt: Do it\n    assert: x\n")
    _stub_a_run(monkeypatch, _finished(datetime(2026, 7, 3, tzinfo=timezone.utc)))
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("TMPDIR", str(tmp_path / "tmp"))
    (tmp_path / "tmp").mkdir()
    monkeypatch.setattr("tempfile.tempdir", None)

    def disk_full(self, results):
        raise OSError(28, "No space left on device")

    monkeypatch.setattr("caliper.runstore.RunStore.save", disk_full)

    result = runner.invoke(app, ["run", str(spec_file)])

    assert result.exit_code == 2, result.output
    assert "Run not saved" in result.output
    kept = list((tmp_path / "tmp").glob("caliper-sample-*.json"))
    assert len(kept) == 1
    assert RunResults.model_validate_json(kept[0].read_text()).run.spec == "sample"


@pytest.mark.parametrize("argv", [["list"], ["report", "sample"]])
def test_reading_commands_diagnose_an_unusable_results_root(
    monkeypatch, tmp_path, argv
) -> None:
    _results_root_is_a_file(tmp_path, monkeypatch)

    result = runner.invoke(app, argv)

    assert result.exit_code == 2, result.output
    assert "Cannot save runs" in result.output
