"""Exit-code contract and failure diagnosis for all CLI commands (README → Exit codes)."""

from collections.abc import Generator
from contextlib import contextmanager
from enum import IntEnum
from typing import NamedTuple, NoReturn

import typer
from pydantic import ValidationError
from rich.console import Console
from rich.panel import Panel
from rich.text import Text

from caliper import compare, retry, runner, runstore, skills
from caliper.harness import base as hbase
from caliper.schema import spec

console = Console()


class ExitCode(IntEnum):
    OK = 0
    BAD_INPUT = 1
    CANNOT_RUN = 2
    BAR_NOT_MET = 3  # Reserved for a pre-registered bar.
    INTERRUPTED = 130


class CommandError(Exception):
    code: ExitCode

    def __init__(self, body: str, *, title: str | None = None) -> None:
        super().__init__(body)
        self.body, self.title = body, title


class BadInput(CommandError):
    code = ExitCode.BAD_INPUT


class CannotRun(CommandError):
    code = ExitCode.CANNOT_RUN


class Diagnosis(NamedTuple):
    body: str
    code: ExitCode
    title: str | None = None


_BAD, _CANT = ExitCode.BAD_INPUT, ExitCode.CANNOT_RUN
# Order matters: LoginRequired subclasses HarnessConfigurationError.
_RULES = (
    (ValidationError, _BAD, "Validation failed", ""),
    (compare.IncomparableRunsError, _BAD, "Refusing to compare", ""),
    (runstore.UnusableResultsRoot, _CANT, "Cannot save runs", ""),
    (runstore.UnreadableRun, _BAD, None, "Error parsing results: "),
    (spec.UnreadableSpec, _BAD, None, "Invalid spec: "),
    (retry.SpendingCapReached, _CANT, "Spending cap reached", ""),
    (hbase.LoginRequired, _CANT, "Not logged in", ""),
    (hbase.HarnessConfigurationError, _CANT, "Backend configuration error", ""),
)


def diagnose(exc: Exception) -> Diagnosis:
    if isinstance(exc, runner.RunAborted):
        c = diagnose(exc.cause)
        return Diagnosis(c.body, c.code, f"Run stopped: {c.title or 'failed'}")
    if isinstance(exc, CommandError):
        return Diagnosis(exc.body, exc.code, exc.title)
    if isinstance(exc, skills.SkillResolutionError):
        return Diagnosis(str(exc), _BAD, exc.title or "Invalid skills")
    for typ, code, title, pfx in _RULES:
        if isinstance(exc, typ):
            return Diagnosis(f"{pfx}{exc}", code, title)
    return Diagnosis(str(exc), _CANT, "Unexpected error")


def render(exc: Exception) -> ExitCode:
    d = diagnose(exc)
    if d.title:
        t = f"[bold red]{d.title}[/bold red]"
        console.print(Panel(Text(d.body), title=t, border_style="red"))
    else:
        console.print(Text.assemble(("Error:", "bold red"), " ", d.body))
    return d.code


def fail(exc: Exception) -> NoReturn:
    raise typer.Exit(render(exc))


@contextmanager
def fail_on(*exc_types: type[Exception]) -> Generator[None, None, None]:
    try:
        yield
    except exc_types as exc:
        fail(exc)
