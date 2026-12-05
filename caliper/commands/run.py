from __future__ import annotations

import contextlib
import os
import shlex
import signal
import subprocess
import sys
import tempfile
import threading
from pathlib import Path
from typing import NoReturn

import typer
from pydantic import ValidationError
from rich.console import Console
from rich.markup import escape

from caliper import cancel, environment, reporter, runstore, skillfetch, skills
from caliper.commands import diagnosis as diag
from caliper.commands.engine import check_judge_cli, resolve_engine
from caliper.harness.base import HarnessConfigurationError, LoginRequired
from caliper.reporter import make_progress, print_banner, print_results, update_progress
from caliper.runner import AttemptEvent, RunAborted, run
from caliper.schema import results as schema
from caliper.schema.spec import UnreadableSpec, load_spec, spec_name

console = Console()
_CODING_AGENT_MARKERS = (
    "ANTIGRAVITY_AGENT",
    "CLAUDECODE",
    "CODEX_CI",
    "CODEX_SANDBOX",
    "OPENCODE",
)


def run_cmd(
    spec_file: Path = typer.Argument(..., help="Path to .eval.yaml spec file"),
    k: int = typer.Option(3, "--k", help="Attempts per task"),
    workers: int = typer.Option(4, "--workers", help="Parallel attempts across tasks"),
    timeout: int = typer.Option(120, "--timeout", help="Seconds per attempt"),
    fail_fast_unusable: int = typer.Option(0, "--fail-fast", min=0, help="Fail-fast"),
    ablate: list[str] | None = typer.Option(None, "--ablate", help="Omit skill/mcp"),
    output: Path | None = typer.Option(None, "--output", help="Save JSON to path"),
    verbose: bool = typer.Option(False, "--verbose", "-v", help="Show reasoning"),
    model: str | None = typer.Option(None, "--model", "-m", help="Skill backend/model"),
    judge_model: str | None = typer.Option(None, "--judge-model", help="Judge model"),
    user_customizations: bool | None = typer.Option(
        None,
        "--user-customizations/--no-user-customizations",
        show_default=False,
        help="Load user customizations alongside spec skills/mcp",
    ),
) -> None:
    timeout_msg = (
        f"--timeout must be at least 1 second, got {timeout}: every attempt "
        "would time out before the agent started."
    )
    for bad, msg in (
        (k < 1, f"--k must be at least 1, got {k}: the run would measure nothing."),
        (workers < 1, f"--workers must be at least 1, got {workers}."),
        (timeout < 1, timeout_msg),
        (not spec_file.exists(), f"File not found: {spec_file}"),
    ):
        if bad:
            diag.fail(diag.BadInput(msg))

    with diag.fail_on(
        ValidationError, UnreadableSpec, diag.CannotRun, runstore.UnusableResultsRoot
    ):
        spec = load_spec(spec_file)
        engine = resolve_engine(model, judge_model)
        runstore.RunStore.discover().check()

    def refuse_without_judge_cli() -> None:
        with diag.fail_on(diag.CannotRun):
            check_judge_cli(engine, spec)

    print_banner(spec_name(spec_file), k, engine.backend, engine.model, engine.effort)
    harness, judge = engine.harness(), engine.judge()

    # Non-interactive notice for loaded user customizations (docs/adr/0027, docs/adr/0028).
    choice = environment.choose_user_customizations(user_customizations, spec, harness)
    if choice.load:
        what = (
            "this machine's user customizations (skills, plugins, rules, "
            "settings and connectors)"
        )
        if choice.explicit:
            src = (
                "--user-customizations"
                if choice.source == "flag"
                else "user_customizations: true (spec)"
            )
            hint = (
                "\n[dim]  --no-user-customizations runs it isolated.[/dim]"
                if user_customizations is None
                else ""
            )
            console.print(
                f"[yellow]⚠ {src}:[/yellow] attempts get {what}. The score depends on "
                f"this setup, and attempts can act on those accounts without asking.{hint}"
            )
        else:
            console.print(
                f"[dim]Loading {what}; attempts can use them without asking.\n"
                "  --no-user-customizations to isolate.[/dim]"
            )

    progress, task_ids = make_progress([task.name for task in spec.tasks], k)
    names = {task.id: task.name for task in spec.tasks}
    task_attempts: dict[str, dict[int, schema.Outcome]] = {
        task.id: {} for task in spec.tasks
    }
    live = threading.Lock()

    def warn(msg: str) -> None:
        progress.console.print(f"[yellow]{reporter.WARN_GLYPH} {msg}[/yellow]")

    def on_attempt_done(event: AttemptEvent) -> None:
        if (name := names.get(event.task_id)) is None:
            return
        if event.outcome.is_execution_noise:
            glyph, sep = reporter.UNUSABLE_GLYPH, reporter.SEP_GLYPH
            val = event.outcome.value
            progress.console.print(
                f"[yellow]{glyph}[/yellow] {escape(name)} [dim]{sep} attempt {event.attempt} {sep}[/dim] [yellow]{val}[/yellow]"
            )
        with live:
            seen = task_attempts[event.task_id]
            seen[event.attempt] = event.outcome
            update_progress(progress, task_ids, name, k, by_attempt=seen)

    def on_task_done(result: schema.TaskResult) -> None:
        if len(result.attempts) < k:
            with live:
                seen = {attempt.attempt: attempt.outcome for attempt in result.attempts}
                update_progress(
                    progress,
                    task_ids,
                    result.task_name,
                    k,
                    finished=True,
                    by_attempt=seen,
                )

    prev_sig = signal.getsignal(signal.SIGINT)

    def handle_sigint(_sig: int, _frame: object) -> None:
        signal.signal(signal.SIGINT, prev_sig)
        progress.console.print(
            "\n[yellow]⊘ Stopping.[/yellow] Killing the attempts in flight and "
            "saving what already ran.\n[dim]  Ctrl-C again to quit without saving.[/dim]"
        )
        cancel.request()

    stopped: Exception | None = None
    with progress:
        with contextlib.suppress(ValueError):
            signal.signal(signal.SIGINT, handle_sigint)
        try:
            results = run(
                spec=spec,
                spec_path=spec_file,
                harness=harness,
                judge=judge,
                k=k,
                workers=workers,
                timeout=timeout,
                fail_fast_unusable=fail_fast_unusable,
                ablate=list(ablate or []),
                fetcher=skillfetch.SkillFetcher(on_warning=warn),
                on_warning=warn,
                on_attempt_done=on_attempt_done,
                on_task_done=on_task_done,
                user_customizations=user_customizations,
                before_attempts=refuse_without_judge_cli,
            )
        except (skills.SkillResolutionError, HarnessConfigurationError) as exc:
            stopped, results = exc, None
        except RunAborted as exc:
            stopped, results = exc, exc.results
        finally:
            with contextlib.suppress(ValueError):
                signal.signal(signal.SIGINT, prev_sig)

    saved = results is None or _save_and_report(results, output, verbose)
    if stopped is not None:
        _stop(stopped)
    if saved is False or results is None:
        raise typer.Exit(diag.ExitCode.CANNOT_RUN)
    if results.run.interrupted:
        raise typer.Exit(diag.ExitCode.INTERRUPTED)
    attempts = sum(len(task.attempts) for task in results.task_results)
    counts = results.noise_counts
    if attempts and sum(counts.values()) >= attempts:
        detail = ", ".join(
            f"{count} {outcome.value}" for outcome, count in counts.items()
        )
        msg = f"No attempt was usable ({detail}) — the run measured nothing."
        diag.fail(diag.CannotRun(msg))
    if results.run.hook_failures:
        raise typer.Exit(diag.ExitCode.CANNOT_RUN)


def _stop(exc: Exception) -> NoReturn:
    """Render why the run stopped; interactively offer login + rerun on LoginRequired."""
    code = diag.render(exc)
    login = exc.cause if isinstance(exc, RunAborted) else exc
    if not (
        isinstance(login, LoginRequired)
        and login.command is not None
        and _interactive()
    ):
        raise typer.Exit(code)
    cmd = shlex.join(login.command)
    try:
        prompt = f"Log in to {login.backend} now with `{cmd}`?"
        confirmed = typer.confirm(prompt, default=False)
    except typer.Abort:
        confirmed = False
    if confirmed:
        try:
            returncode = subprocess.run(login.command).returncode
        except OSError as err:
            console.print(f"Could not run `{cmd}`: {err}", soft_wrap=True)
        else:
            if returncode == 0:
                console.print("Logged in. Rerunning the eval.")
                os.execv(sys.executable, [sys.executable, *sys.orig_argv[1:]])
            console.print(f"`{cmd}` did not complete the login.", soft_wrap=True)
    raise typer.Exit(code)


def _interactive() -> bool:
    if (
        "CI" in os.environ
        or any(var in os.environ for var in _CODING_AGENT_MARKERS)
        or not (sys.stdin.isatty() and sys.stdout.isatty())
    ):
        return False
    try:
        return os.tcgetpgrp(sys.stdin.fileno()) == os.getpgrp()
    except (AttributeError, OSError):
        return True


def _save_and_report(
    results: schema.RunResults, output: Path | None, verbose: bool
) -> bool:
    """Persist and render a run, falling back to a temp file if saving fails."""
    has_attempts = any(task.attempts for task in results.task_results)
    if not has_attempts and not results.run.hook_failures:
        console.print("[dim]Nothing ran — no results saved.[/dim]")
        return True
    payload = results.model_dump_json(indent=2)
    try:
        saved_path, not_saved = runstore.RunStore.discover().save(results), None
    except (OSError, runstore.UnusableResultsRoot) as exc:
        not_saved = exc
        prefix = f"caliper-{results.run.spec}-"
        with tempfile.NamedTemporaryFile(
            "w", prefix=prefix, suffix=".json", delete=False
        ) as kept:
            kept.write(payload)
        saved_path = Path(kept.name)
    if output:
        try:
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_text(payload)
        except OSError as exc:
            console.print(f"[yellow]Could not write --output {output}: {exc}[/yellow]")
    print_results(results, verbose=verbose)
    if not_saved is not None:
        msg = (
            f"Could not save the run under the results root: {not_saved}\n\n"
            f"It was written to {saved_path} instead."
        )
        diag.render(diag.CannotRun(msg, title="Run not saved"))
        return False
    console.print(f"[dim]Results saved to {saved_path}[/dim]")
    return True
