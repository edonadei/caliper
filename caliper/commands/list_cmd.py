from __future__ import annotations

from collections.abc import Callable, Sequence
from pathlib import Path
from typing import TypeVar

import typer
from rich import box
from rich.console import Console
from rich.table import Column, Table

from caliper.commands.diagnosis import BadInput, fail, fail_on
from caliper.commands.report import FormatOpt, OutputFormat
from caliper.reporter import RULE_GLYPH, UNUSABLE_GLYPH
from caliper.runstore import RunStore, UnreadableRun, UnusableResultsRoot
from caliper.schema.results import RunResults

_Meta = TypeVar("_Meta")
console = Console()
_INTERRUPTED = UNUSABLE_GLYPH


def _score(results: RunResults) -> float | None:
    return results.aggregate.avg_score if results.aggregate.measured else None


def _score_cell(results: RunResults) -> str:
    val = _score(results)
    cell = f"{val * 100:.1f}%" if val is not None else f"[dim]{RULE_GLYPH}[/dim]"
    if results.run.interrupted:
        return f"{cell} [yellow]{_INTERRUPTED}[/yellow]"
    return cell


def _rcol(title: str) -> Column:
    return Column(title, justify="right")


def _print_listing(
    store: RunStore,
    cols: Sequence[Column | str],
    entries: Sequence[tuple[Path, _Meta]],
    make_row: Callable[[_Meta, RunResults | None], Sequence[str]],
) -> None:
    table = Table(*cols, box=box.ROUNDED, header_style="bold cyan", expand=False)
    marked = unmeasured = False
    for path, meta in entries:
        try:
            loaded: RunResults | None = store.load(path)
        except UnreadableRun as exc:
            console.print(f"[yellow]Skipping unreadable run:[/yellow] [dim]{exc}[/dim]")
            loaded = None
        if loaded is not None:
            marked = marked or loaded.run.interrupted
            unmeasured = unmeasured or not loaded.aggregate.measured
        table.add_row(*make_row(meta, loaded))
    console.print(table)
    if marked:
        msg = "stopped early: scored over fewer attempts than its k"
        console.print(f" [dim][yellow]{_INTERRUPTED}[/yellow] {msg}[/dim]")
    if unmeasured:
        console.print(f" [dim]{RULE_GLYPH} no execution checks[/dim]")


def _run_json(store: RunStore, path: Path) -> dict[str, object]:
    row: dict[str, object] = {"run": path.stem, "path": str(path)}
    try:
        results = store.load(path)
    except UnreadableRun as exc:
        keys = ("k", "tasks", "score", "ablated", "interrupted")
        return {**row, **dict.fromkeys(keys), "error": str(exc.cause)}
    vals = {
        "k": results.run.k,
        "tasks": len(results.task_results),
        "score": _score(results),
        "ablated": results.run.ablated,
        "interrupted": results.run.interrupted,
    }
    return {**row, **vals}


def list_cmd_fn(
    spec: str | None = typer.Argument(None, help="Spec name to list runs for"),
    fmt: FormatOpt = OutputFormat.TABLE,
) -> None:
    # Discovered results root shared by all commands (docs/adr/0022).
    store = RunStore.discover()
    with fail_on(UnusableResultsRoot):
        store.check()
    if fmt is OutputFormat.JSON and not spec:
        fail(BadInput("JSON lists one spec's runs: caliper list <spec> --format json"))
    if not spec:
        specs = store.specs()
        if not specs:
            empty = f"No evaluation results under {store.root}."
            console.print(f"[dim]{empty} Run [bold]caliper run[/bold] first.[/dim]")
            return

        def spec_row(
            meta: tuple[str, int, Path], results: RunResults | None
        ) -> tuple[str, str, str, str]:
            name, count, latest = meta
            if results is None:
                return name, str(count), latest.stem, "?"
            stamp = results.run.timestamp.strftime("%Y-%m-%d %H:%M")
            return name, str(count), stamp, _score_cell(results)

        cols: list[Column | str] = [
            "Spec",
            _rcol("Runs"),
            "Latest run",
            _rcol("success"),
        ]
        entries = [
            (runs[-1], (name, len(runs), runs[-1]))
            for name in specs
            if (runs := store.runs(name))
        ]
        _print_listing(store, cols, entries, spec_row)
        return

    spec_name = store.spec_ref(spec)
    if not store.has_spec(spec_name):
        fail(BadInput(store.no_results(spec_name)))
    runs = store.runs(spec_name)
    if fmt is OutputFormat.JSON:
        console.print_json(data=[_run_json(store, path) for path in runs])
        return
    if not runs:
        console.print(f"[dim]No runs for {spec_name}.[/dim]")
        return

    def run_row(
        path: Path, results: RunResults | None
    ) -> tuple[str, str, str, str, str]:
        if results is None:
            return "?", "?", "?", "", path.stem
        ablated = ", ".join(results.run.ablated)
        return (
            str(results.run.k),
            str(len(results.task_results)),
            _score_cell(results),
            ablated,
            path.stem,
        )

    cols = [
        _rcol("k"),
        _rcol("Tasks"),
        _rcol("success"),
        Column("ablated", style="yellow"),
        Column("Run", style="dim", overflow="fold"),
    ]
    _print_listing(store, cols, [(path, path) for path in runs], run_row)
