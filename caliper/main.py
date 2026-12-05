from collections.abc import Callable
from typing import Any

import typer
from typer.core import TyperGroup

from caliper.commands import compare, list_cmd, login, report, run, telemetry, validate
from caliper.commands.diagnosis import ExitCode
from caliper.telemetry import TelemetryCommand

# Whichever click typer raises from: its own vendored copy from 0.26, else click.
_USAGE_ERROR = next(
    c
    for c in typer.BadParameter.__mro__
    if issubclass(c, Exception) and c.__name__ == "UsageError"
)


class _CaliperGroup(TyperGroup):
    """Exit Click usage errors as BAD_INPUT (1); exit 2 is reserved for cannot-run."""

    def _guard(self, fn: Callable[..., Any], *args: Any) -> Any:
        try:
            return fn(*args)
        except _USAGE_ERROR as err:
            if type(err).__name__ != "NoArgsIsHelpError":
                usage: Any = err  # click types exit_code as a class constant
                usage.exit_code = ExitCode.BAD_INPUT
            raise

    def parse_args(self, ctx: Any, args: list[str]) -> list[str]:
        return self._guard(super().parse_args, ctx, args)

    def invoke(self, ctx: Any) -> Any:
        return self._guard(super().invoke, ctx)


_HELP = "[bold cyan]caliper[/bold cyan] — evaluate AI skills with confidence"
app = typer.Typer(
    name="caliper",
    cls=_CaliperGroup,
    help=_HELP,
    rich_markup_mode="rich",
    no_args_is_help=True,
)
for _name, _fn, _help in (
    ("run", run.run_cmd, "Run an evaluation spec"),
    ("report", report.report_cmd, "Render saved evaluation results"),
    ("compare", compare.compare_cmd, "Diff two saved runs of the same eval (A vs B)"),
    ("list", list_cmd.list_cmd_fn, "List evaluation specs and past runs"),
    ("validate", validate.validate_cmd, "Validate an evaluation spec file"),
    ("login", login.login_cmd, "Sign in to ChatGPT so codex runs use your plan"),
    ("logout", login.logout_cmd, "Sign out of ChatGPT"),
):
    app.command(_name, cls=TelemetryCommand, help=_help)(_fn)
app.add_typer(telemetry.app, name="telemetry")

if __name__ == "__main__":
    app()
