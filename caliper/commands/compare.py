from __future__ import annotations

import typer
from rich.console import Console

from caliper.commands.diagnosis import BadInput, fail, fail_on
from caliper.commands.report import FormatOpt, OutputFormat, resolve_run
from caliper.compare import IncomparableRunsError, diff_runs
from caliper.reporter import comparison_to_json, print_comparison
from caliper.runstore import RunStore, UnreadableRun

console = Console()


def compare_cmd(
    a: str = typer.Argument(..., help="Run A: spec name or results JSON"),
    b: str = typer.Argument(..., help="Run B: spec name or results JSON"),
    fmt: FormatOpt = OutputFormat.TABLE,
    verbose: bool = typer.Option(False, "--verbose", "-v", help="Show pass@k/pass^k"),
) -> None:
    store = RunStore.discover()
    a_path, b_path = resolve_run(store, a), resolve_run(store, b)
    if a_path.resolve() == b_path.resolve():
        # Hard stop on self-diff (docs/adr/0014).
        example = store.spec_dir("<spec>") / "<timestamp>.json"
        msg = (
            f"{a!r} and {b!r} are the same run ({a_path.stem}).\n\n"
            "A bare spec name always resolves to that spec's latest run, so naming one "
            "twice diffs a run against itself — every delta zero, nothing flagged. "
            f"Name two distinct runs; address the older side by its path:\n"
            f"  caliper compare {example} {b}"
        )
        fail(BadInput(msg, title="Refusing to compare"))
    with fail_on(UnreadableRun, IncomparableRunsError):
        comparison = diff_runs(store.load(a_path), store.load(b_path))
    if fmt is OutputFormat.JSON:
        console.print_json(comparison_to_json(comparison))
    else:
        print_comparison(comparison, verbose=verbose)
