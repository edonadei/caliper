from collections.abc import Sequence
from pathlib import Path

import typer
from rich import box
from rich.table import Column, Table

from caliper.commands.diagnosis import BadInput, console, fail, fail_on
from caliper.commands.report import OutputFormat
from caliper.reporter import RULE_GLYPH, UNUSABLE_GLYPH
from caliper.runstore import RunStore, UnreadableRun, UnusableResultsRoot
from caliper.schema.results import RunResults


def _score_cell(results: RunResults) -> str:
    val = results.aggregate.avg_score if results.aggregate.measured else None
    cell = f"{val * 100:.1f}%" if val is not None else f"[dim]{RULE_GLYPH}[/dim]"
    if results.run.interrupted:
        return f"{cell} [yellow]{UNUSABLE_GLYPH}[/yellow]"
    return cell


def _try_load(store: RunStore, path: Path) -> RunResults | None:
    try:
        return store.load(path)
    except UnreadableRun as exc:
        console.print(f"[yellow]Skipping unreadable run:[/yellow] [dim]{exc}[/dim]")
        return None


def _print_table(
    cols: Sequence[Column | str],
    rows: Sequence[Sequence[str]],
    loaded: list[RunResults | None],
) -> None:
    table = Table(*cols, box=box.ROUNDED, header_style="bold cyan", expand=False)
    for row in rows:
        table.add_row(*row)
    console.print(table)
    valid = [r for r in loaded if r is not None]
    if any(r.run.interrupted for r in valid):
        msg = "stopped early: scored over fewer attempts than its k"
        console.print(f" [dim][yellow]{UNUSABLE_GLYPH}[/yellow] {msg}[/dim]")
    unmeasured = [r for r in valid if not r.aggregate.measured]
    if unmeasured:
        reasons: list[str] = []
        if any(r.trigger_only for r in unmeasured):
            reasons.append("no execution checks")
        if any(not r.trigger_only for r in unmeasured):
            reasons.append("no usable attempts")
        console.print(f" [dim]{RULE_GLYPH} {' or '.join(reasons)}[/dim]")


def list_cmd_fn(
    spec: str | None = typer.Argument(None, help="Spec name to list runs for"),
    fmt: OutputFormat = typer.Option(
        OutputFormat.TABLE,
        "--format",
        "-f",
        help="Output format: table or json (json needs a spec)",
    ),
) -> None:
    # Discovered results root shared by all commands (docs/adr/0022).
    store = RunStore.discover()
    with fail_on(UnusableResultsRoot):
        store.check()
    if fmt is OutputFormat.JSON and not spec:
        fail(BadInput("JSON lists one spec's runs: caliper list <spec> --format json"))
    if not spec:
        if not (specs := store.specs()):
            empty = f"No evaluation results under {store.root}."
            console.print(f"[dim]{empty} Run [bold]caliper run[/bold] first.[/dim]")
            return
        rows: list[tuple[str, ...]] = []
        loaded: list[RunResults | None] = []
        for name in specs:
            if not (s_runs := store.runs(name)):
                continue
            latest = s_runs[-1]
            loaded.append(res := _try_load(store, latest))
            if res is None:
                rows.append((name, str(len(s_runs)), latest.stem, "?"))
            else:
                stamp = res.run.timestamp.strftime("%Y-%m-%d %H:%M")
                rows.append((name, str(len(s_runs)), stamp, _score_cell(res)))
        c_runs = Column("Runs", justify="right")
        c_ok = Column("success", justify="right")
        _print_table(("Spec", c_runs, "Latest run", c_ok), rows, loaded)
        return
    spec_name = store.spec_ref(spec)
    if not store.has_spec(spec_name):
        fail(BadInput(store.no_results(spec_name)))
    runs = store.runs(spec_name)
    if fmt is OutputFormat.JSON:
        keys = ("k", "tasks", "score", "ablated", "interrupted")
        data: list[dict[str, object]] = []
        for path in runs:
            base: dict[str, object] = {"run": path.stem, "path": str(path)}
            try:
                res = store.load(path)
                sc = res.aggregate.avg_score if res.aggregate.measured else None
                r = res.run
                vals = (r.k, len(res.task_results), sc, r.ablated, r.interrupted)
                data.append({**base, **dict(zip(keys, vals, strict=True))})
            except UnreadableRun as exc:
                data.append({**base, **dict.fromkeys(keys), "error": str(exc.cause)})
        console.print_json(data=data)
        return
    if not runs:
        console.print(f"[dim]No runs for {spec_name}.[/dim]")
        return
    loaded = [_try_load(store, p) for p in runs]
    rows = []
    for p, r in zip(runs, loaded, strict=True):
        if r is None:
            rows.append(("?", "?", "?", "", p.stem))
        else:
            abl = ", ".join(r.run.ablated)
            k_s, n_s = str(r.run.k), str(len(r.task_results))
            rows.append((k_s, n_s, _score_cell(r), abl, p.stem))
    c_num = tuple(Column(h, justify="right") for h in ("k", "Tasks", "success"))
    c_abl = Column("ablated", style="yellow")
    c_run = Column("Run", style="dim", overflow="fold")
    _print_table((*c_num, c_abl, c_run), rows, loaded)
