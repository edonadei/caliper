"""Exit-code contract and failure diagnosis for all CLI commands (README → Exit codes)."""

from __future__ import annotations

from collections.abc import Generator
from contextlib import contextmanager
from dataclasses import dataclass
from enum import IntEnum
from typing import NoReturn

import typer
from pydantic import ValidationError
from rich.console import Console
from rich.panel import Panel
from rich.text import Text

from caliper.compare import IncomparableRunsError
from caliper.harness.base import HarnessConfigurationError, LoginRequired
from caliper.retry import SpendingCapReached
from caliper.runner import RunAborted
from caliper.runstore import UnreadableRun, UnusableResultsRoot
from caliper.schema.spec import UnreadableSpec
from caliper.skills import SkillResolutionError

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


@dataclass(frozen=True)
class Diagnosis:
    body: str
    code: ExitCode
    title: str | None = None


_BAD, _CANT = ExitCode.BAD_INPUT, ExitCode.CANNOT_RUN
# Order matters: LoginRequired subclasses HarnessConfigurationError.
_RULES: tuple[tuple[type[Exception], ExitCode, str | None, str], ...] = (
    (ValidationError, _BAD, "Validation failed", ""),
    (IncomparableRunsError, _BAD, "Refusing to compare", ""),
    (UnusableResultsRoot, _CANT, "Cannot save runs", ""),
    (UnreadableRun, _BAD, None, "Error parsing results: "),
    (UnreadableSpec, _BAD, None, "Invalid spec: "),
    (SpendingCapReached, _CANT, "Spending cap reached", ""),
    (LoginRequired, _CANT, "Not logged in", ""),
    (HarnessConfigurationError, _CANT, "Backend configuration error", ""),
)


def diagnose(exc: Exception) -> Diagnosis:
    """Map any failure to its rendered message, optional panel title, and exit code."""
    if isinstance(exc, RunAborted):
        cause = diagnose(exc.cause)
        title = f"Run stopped: {cause.title or 'failed'}"
        return Diagnosis(cause.body, cause.code, title)
    if isinstance(exc, CommandError):
        return Diagnosis(exc.body, exc.code, exc.title)
    if isinstance(exc, SkillResolutionError):
        return Diagnosis(str(exc), _BAD, exc.title or "Invalid skills")
    for exc_type, code, title, prefix in _RULES:
        if isinstance(exc, exc_type):
            return Diagnosis(f"{prefix}{exc}", code, title)
    return Diagnosis(str(exc), _CANT, "Unexpected error")


def render(exc: Exception) -> ExitCode:
    diag = diagnose(exc)
    body = Text(diag.body)
    if diag.title:
        title = f"[bold red]{diag.title}[/bold red]"
        console.print(Panel(body, title=title, border_style="red"))
    else:
        console.print(Text.assemble(("Error:", "bold red"), " ", body))
    return diag.code


def fail(exc: Exception) -> NoReturn:
    """Render ``exc`` and exit; never call inside a broad ``except``."""
    raise typer.Exit(render(exc))


@contextmanager
def fail_on(*exc_types: type[Exception]) -> Generator[None, None, None]:
    try:
        yield
    except exc_types as exc:
        fail(exc)
