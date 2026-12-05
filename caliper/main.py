from collections.abc import Callable
from typing import Any

import typer
from typer.core import TyperGroup

from caliper.commands.compare import compare_cmd
from caliper.commands.diagnosis import ExitCode
from caliper.commands.list_cmd import list_cmd_fn
from caliper.commands.login import login_cmd, logout_cmd
from caliper.commands.report import report_cmd
from caliper.commands.run import run_cmd
from caliper.commands.telemetry import app as telemetry_app
from caliper.commands.validate import validate_cmd
from caliper.telemetry import TelemetryCommand

_USAGE_ERROR = next(
    cls
    for cls in typer.BadParameter.__mro__
    if issubclass(cls, Exception) and cls.__name__ == "UsageError"
)


class _CaliperGroup(TyperGroup):
    """Exit Click usage errors as BAD_INPUT (1); exit 2 is reserved for cannot-run."""

    def _guard(self, fn: Callable[..., Any], *args: Any) -> Any:
        try:
            return fn(*args)
        except _USAGE_ERROR as error:
            if type(error).__name__ != "NoArgsIsHelpError":
                usage: Any = error
                usage.exit_code = ExitCode.BAD_INPUT
            raise

    def parse_args(self, ctx, args):
        return self._guard(super().parse_args, ctx, args)

    def invoke(self, ctx):
        return self._guard(super().invoke, ctx)


app = typer.Typer(
    name="caliper",
    cls=_CaliperGroup,
    help="[bold cyan]caliper[/bold cyan] — evaluate AI skills with confidence",
    rich_markup_mode="rich",
    no_args_is_help=True,
)

for _name, _fn, _help in (
    ("run", run_cmd, "Run an evaluation spec"),
    ("report", report_cmd, "Render saved evaluation results"),
    ("compare", compare_cmd, "Diff two saved runs of the same eval (A vs B)"),
    ("list", list_cmd_fn, "List evaluation specs and past runs"),
    ("validate", validate_cmd, "Validate an evaluation spec file"),
    ("login", login_cmd, "Sign in to ChatGPT so codex runs use your plan"),
    ("logout", logout_cmd, "Sign out of ChatGPT"),
):
    app.command(_name, cls=TelemetryCommand, help=_help)(_fn)
app.add_typer(telemetry_app, name="telemetry")


def main() -> None:
    app()


if __name__ == "__main__":
    main()
