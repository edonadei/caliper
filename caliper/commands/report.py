from enum import Enum
from pathlib import Path
from typing import Annotated

import typer

from caliper.commands.diagnosis import BadInput, console, fail, fail_on
from caliper.reporter import print_results
from caliper.runstore import RunStore, UnreadableRun, UnusableResultsRoot


class OutputFormat(str, Enum):
    TABLE = "table"
    JSON = "json"


FormatOpt = Annotated[
    OutputFormat,
    typer.Option("--format", "-f", help="Output format: table or json"),
]


def resolve_run(
    store: RunStore, ref: str, run: str | None = None, check: bool = False
) -> Path:
    if path := store.resolve(ref, run):
        return path
    if check:
        with fail_on(UnusableResultsRoot):
            store.check()
    fail(BadInput(store.no_results(ref)))


def report_cmd(
    spec_or_file: str = typer.Argument(..., help="Spec name or path to results JSON"),
    run: str | None = typer.Option(None, "--run", help="Specific run timestamp"),
    fmt: FormatOpt = OutputFormat.TABLE,
    verbose: bool = typer.Option(False, "--verbose", "-v"),
) -> None:
    store = RunStore.discover()
    path = resolve_run(store, spec_or_file, run, check=True)
    with fail_on(UnreadableRun):
        res = store.load(path)
    if fmt is OutputFormat.JSON:
        # Derive usage totals on the fly (docs/CONTEXT.md → Run usage totals).
        data = res.model_dump(mode="json")
        data["usage_totals"] = res.usage.model_dump(mode="json")
        console.print_json(data=data)
    else:
        print_results(res, verbose=verbose)
