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
from rich.markup import escape

from caliper import cancel, environment, reporter, skillfetch, skills
from caliper.commands import diagnosis as diag
from caliper.commands.engine import check_judge_cli, resolve_engine
from caliper.harness.base import HarnessConfigurationError, LoginRequired
from caliper.reporter import make_progress, print_banner, print_results, update_progress
from caliper.runner import AttemptEvent, RunAborted, run
from caliper.runstore import RunStore, UnusableResultsRoot
from caliper.schema import results as schema
from caliper.schema.spec import UnreadableSpec, load_spec, spec_name

_CODING_AGENT_MARKERS = (
    "ANTIGRAVITY_AGENT",
    "CLAUDECODE",
    "CODEX_CI",
    "CODEX_SANDBOX",
    "OPENCODE",
)
_USER_CUST_FLAG = "--user-customizations/--no-user-customizations"


def run_cmd(
    spec_file: Path = typer.Argument(..., help="Path to .eval.yaml spec file"),
    k: int = typer.Option(3, "--k", help="Attempts per task"),
    workers: int = typer.Option(4, "--workers", help="Parallel attempts across tasks"),
    timeout: int = typer.Option(120, "--timeout", help="Seconds per attempt"),
    fail_fast_unusable: int = typer.Option(
        0,
        "--fail-fast",
        min=0,
        help="Stop a task after N consecutive infra_error/timeout attempts (0 disables; retries don't count)",
    ),
    ablate: list[str] | None = typer.Option(
        None,
        "--ablate",
        help="Omit a declared skill or mcp: server (repeatable; qualify with skill:/mcp:)",
    ),
    output: Path | None = typer.Option(None, "--output", help="Save JSON to path"),
    verbose: bool = typer.Option(False, "--verbose", "-v", help="Show reasoning"),
    model: str | None = typer.Option(
        None,
        "--model",
        "-m",
        help="Override skill <backend>:<model> (e.g. codex:gpt-5-codex or claude-sonnet-4-6)",
    ),
    judge_model: str | None = typer.Option(
        None,
        "--judge-model",
        help="Judge <backend>:<model> (default: --model backend on its CLI default)",
    ),
    user_customizations: bool | None = typer.Option(
        None,
        _USER_CUST_FLAG,
        show_default=False,
        help="Load user skills/plugins/rules/settings/connectors alongside spec (omitted: spec's user_customizations, else on; --no-user-customizations isolates)",
    ),
) -> None:
    t_err = f"--timeout must be at least 1 second, got {timeout}: every attempt would time out before the agent started."
    for bad, msg in (
        (k < 1, f"--k must be at least 1, got {k}: the run would measure nothing."),
        (workers < 1, f"--workers must be at least 1, got {workers}."),
        (timeout < 1, t_err),
        (not spec_file.exists(), f"File not found: {spec_file}"),
    ):
        if bad:
            diag.fail(diag.BadInput(msg))
    bad_init = (ValidationError, UnreadableSpec, diag.CannotRun, UnusableResultsRoot)
    with diag.fail_on(*bad_init):
        spec = load_spec(spec_file)
        engine = resolve_engine(model, judge_model)
        RunStore.discover().check()
    print_banner(spec_name(spec_file), k, engine.backend, engine.model, engine.effort)
    harness, judge = engine.harness(), engine.judge()
    # Non-interactive notice for loaded user customizations (docs/adr/0027, docs/adr/0028).
    choice = environment.choose_user_customizations(user_customizations, spec, harness)
    if choice.load:
        what = "this machine's user customizations (skills, plugins, rules, settings and connectors)"
        msg = f"[dim]Loading {what}; attempts can use them without asking.\n  --no-user-customizations to isolate.[/dim]"
        if choice.explicit:
            s = "--user-customizations"
            src = s if choice.source == "flag" else "user_customizations: true (spec)"
            h = "\n[dim]  --no-user-customizations runs it isolated.[/dim]"
            hint = h if user_customizations is None else ""
            msg = f"[yellow]{reporter.WARN_GLYPH} {src}:[/yellow] attempts get {what}. The score depends on this setup, and attempts can act on those accounts without asking.{hint}"
        diag.console.print(msg)
    progress, task_ids = make_progress([t.name for t in spec.tasks], k)
    names = {t.id: t.name for t in spec.tasks}
    seen_map: dict[str, dict[int, schema.Outcome]] = {t.id: {} for t in spec.tasks}
    live, prev_sig = threading.Lock(), signal.getsignal(signal.SIGINT)

    def warn(msg: str) -> None:
        progress.console.print(f"[yellow]{reporter.WARN_GLYPH} {msg}[/yellow]")

    def on_attempt(ev: AttemptEvent) -> None:
        if (name := names.get(ev.task_id)) is None:
            return
        if ev.outcome.is_execution_noise:
            g, sep = reporter.UNUSABLE_GLYPH, reporter.SEP_GLYPH
            line = f"[yellow]{g}[/yellow] {escape(name)} [dim]{sep} attempt {ev.attempt} {sep}[/dim] [yellow]{ev.outcome.value}[/yellow]"
            progress.console.print(line)
        with live:
            att = seen_map[ev.task_id]
            att[ev.attempt] = ev.outcome
            update_progress(progress, task_ids, name, k, by_attempt=att)

    def on_task(res: schema.TaskResult) -> None:
        if len(res.attempts) < k:
            att = {a.attempt: a.outcome for a in res.attempts}
            t = res.task_name
            with live:
                update_progress(progress, task_ids, t, k, finished=True, by_attempt=att)

    def handle_sigint(_sig: int, _frame: object) -> None:
        signal.signal(signal.SIGINT, prev_sig)
        msg = f"\n[yellow]{reporter.UNUSABLE_GLYPH} Stopping.[/yellow] Killing the attempts in flight and saving what already ran.\n[dim]  Ctrl-C again to quit without saving.[/dim]"
        progress.console.print(msg)
        cancel.request()

    stopped: Exception | None = None
    bad_run = (skills.SkillResolutionError, HarnessConfigurationError, diag.CannotRun)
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
                on_attempt_done=on_attempt,
                on_task_done=on_task,
                user_customizations=user_customizations,
                before_attempts=lambda: check_judge_cli(engine, spec),
            )
        except bad_run as exc:
            stopped, results = exc, None
        except RunAborted as exc:
            stopped, results = exc, exc.results
        finally:
            with contextlib.suppress(ValueError):
                signal.signal(signal.SIGINT, prev_sig)
    saved = True if results is None else _save_and_report(results, output, verbose)
    if stopped is not None:
        _stop(stopped)
    if saved is False or results is None:
        raise typer.Exit(diag.ExitCode.CANNOT_RUN)
    if results.run.interrupted:
        raise typer.Exit(diag.ExitCode.INTERRUPTED)
    attempts = sum(len(t.attempts) for t in results.task_results)
    if attempts and sum((counts := results.noise_counts).values()) >= attempts:
        detail = ", ".join(f"{n} {o.value}" for o, n in counts.items())
        msg = f"No attempt was usable ({detail}) — the run measured nothing."
        diag.fail(diag.CannotRun(msg))
    if results.run.hook_failures:
        raise typer.Exit(diag.ExitCode.CANNOT_RUN)


def _stop(exc: Exception) -> NoReturn:
    """Render why the run stopped; interactively offer login + rerun on LoginRequired."""
    code = diag.render(exc)
    login = exc.cause if isinstance(exc, RunAborted) else exc
    if not (isinstance(login, LoginRequired) and login.command and _interactive()):
        raise typer.Exit(code)
    cmd = shlex.join(login.command)
    prompt = f"Log in to {login.backend} now with `{cmd}`?"
    with contextlib.suppress(typer.Abort):
        if typer.confirm(prompt, default=False):
            try:
                rc = subprocess.run(login.command).returncode
            except OSError as err:
                diag.console.print(f"Could not run `{cmd}`: {err}", soft_wrap=True)
            else:
                if rc == 0:
                    diag.console.print("Logged in. Rerunning the eval.")
                    os.execv(sys.executable, [sys.executable, *sys.orig_argv[1:]])
                diag.console.print(
                    f"`{cmd}` did not complete the login.", soft_wrap=True
                )
    raise typer.Exit(code)


def _interactive() -> bool:
    blocked = "CI" in os.environ or any(v in os.environ for v in _CODING_AGENT_MARKERS)
    if blocked or not (sys.stdin.isatty() and sys.stdout.isatty()):
        return False
    try:
        return os.tcgetpgrp(sys.stdin.fileno()) == os.getpgrp()
    except (AttributeError, OSError):
        return True


def _save_and_report(res: schema.RunResults, out: Path | None, verbose: bool) -> bool:
    """Persist and render a run, falling back to a temp file if saving fails."""
    if not any(t.attempts for t in res.task_results) and not res.run.hook_failures:
        diag.console.print("[dim]Nothing ran — no results saved.[/dim]")
        return True
    payload = res.model_dump_json(indent=2)
    try:
        saved_path, not_saved = RunStore.discover().save(res), None
    except (OSError, UnusableResultsRoot) as exc:
        not_saved, pfx = exc, f"caliper-{res.run.spec}-"
        with tempfile.NamedTemporaryFile(
            "w", encoding="utf-8", prefix=pfx, suffix=".json", delete=False
        ) as f:
            f.write(payload)
            saved_path = Path(f.name)
    if out:
        try:
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_text(payload, encoding="utf-8")
        except OSError as exc:
            err = f"[yellow]Could not write --output {out}: {exc}[/yellow]"
            diag.console.print(err)
    print_results(res, verbose=verbose)
    if not_saved is not None:
        msg = f"Could not save the run under the results root: {not_saved}\n\nIt was written to {saved_path} instead."
        diag.render(diag.CannotRun(msg, title="Run not saved"))
        return False
    diag.console.print(f"[dim]Results saved to {saved_path}[/dim]")
    return True
