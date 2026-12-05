"""Terminal rendering for `caliper run`, `caliper report` and `caliper compare` (docs/adr/0014)."""

from __future__ import annotations

from collections.abc import Callable, Generator, Sequence
from contextlib import contextmanager

from rich import box
from rich import progress as rich_progress
from rich.console import Console
from rich.markup import escape
from rich.panel import Panel
from rich.table import Column, Table
from rich.text import Text

from caliper.schema import results as schema
from caliper.schema.results import Outcome

_Note = tuple[int, str, str, Text | str, str]

console = Console()
_HARNESS_FAILURES = frozenset({Outcome.TIMEOUT, Outcome.INFRA_ERROR})
_STRIP_MAX = 5
_RATE_W = len("100.0%")
_OUTPUT_TRUNCATE_AT = 500
_GLYPHS = (
    ("·", "—", "⚠", "✓", "✗", "→", "⊘", "·", "▼", "Δ"),
    ("-", "-", "!", "+", "x", "->", "o", ".", "v", "delta"),
)
_NOTE_STYLES = {
    0: ("bold red", "bold red"),
    1: ("yellow", "bold yellow"),
    2: ("dim", "bold"),
}
_WARNING_HEADS = (
    ("different skill neighbourhoods", "skills differ"),
    ("different MCP servers", "MCP servers differ"),
    ("different judges", "judges differ"),
    ("different user customizations", "setups differ"),
    ("comparing different specs", "specs differ"),
)

_UNICODE = False
_SEP = _RULE = _WARN = _CHECK = _CROSS = _TO = _UNUSABLE = _PENDING = ""
_DOWN = _DELTA = UNUSABLE_GLYPH = RULE_GLYPH = WARN_GLYPH = SEP_GLYPH = ""
_OUTCOME_MARK: dict[Outcome, tuple[str, str]] = {}
_TALLY_ORDER: list[str] = []


def _configure_glyphs(unicode: bool | None = None) -> None:
    global _UNICODE, _SEP, _RULE, _WARN, _CHECK, _CROSS, _TO, _UNUSABLE, _PENDING
    global _DOWN, _DELTA, UNUSABLE_GLYPH, RULE_GLYPH, WARN_GLYPH, SEP_GLYPH
    global _OUTCOME_MARK, _TALLY_ORDER
    if unicode is None:
        unicode = "utf" in (getattr(console.file, "encoding", None) or "").lower()
    _UNICODE = unicode
    glyphs = _GLYPHS[0 if unicode else 1]
    _SEP, _RULE, _WARN, _CHECK, _CROSS, _TO, _UNUSABLE, _PENDING, _DOWN, _DELTA = glyphs
    UNUSABLE_GLYPH, RULE_GLYPH, WARN_GLYPH, SEP_GLYPH = _UNUSABLE, _RULE, _WARN, _SEP
    unusable = (_UNUSABLE, "yellow")
    _OUTCOME_MARK = {
        Outcome.PASS: (_CHECK, "green"),
        Outcome.TASK_FAIL: (_CROSS, "bold red"),
        Outcome.CHEAT: (_WARN, "bold yellow"),
        Outcome.INFRA_ERROR: unusable,
        Outcome.TIMEOUT: unusable,
        Outcome.JUDGE_ERROR: unusable,
        Outcome.NOT_CHECKED: (_RULE, "dim"),
    }
    _TALLY_ORDER = [_CHECK, _CROSS, _WARN, _UNUSABLE, _RULE, _PENDING]


_configure_glyphs()


@contextmanager
def use_console(
    target: Console, *, unicode: bool | None = None
) -> Generator[None, None, None]:
    """Direct reporter output to ``target`` with matching glyph capabilities."""
    global console
    prev_console, prev_unicode = console, _UNICODE
    console = target
    _configure_glyphs(unicode)
    try:
        yield
    finally:
        console = prev_console
        _configure_glyphs(prev_unicode)


def _dim(text: str) -> Text:
    return Text(text, style="dim")


def _bold(text: str) -> Text:
    return Text(text, style="bold")


def _col(header: str | Text, *, right: bool = False, nowrap: bool = False) -> Column:
    return Column(header, justify="right" if right else "left", no_wrap=nowrap)


def _heading(title: str, subtitle: str) -> None:
    console.print()
    console.print(Text.assemble((f" {title}", "bold"), (f"  {subtitle}", "dim")))


def _table(*cols: Column | str) -> Table:
    return Table(*cols, box=box.ROUNDED, header_style="bold cyan")


def _fmt_tokens(n: float) -> str:
    if n >= 1_000_000:
        return f"{n / 1_000_000:.1f}M"
    return f"{n / 1_000:.0f}K" if n >= 1_000 else str(int(n))


def _fmt_duration(seconds: float) -> str:
    total = round(seconds)
    if total < 60:
        return f"{total}s"
    if total < 3600:
        return f"{total // 60}m {total % 60}s"
    return f"{total // 3600}h {(total % 3600) // 60}m"


def _fmt_sec(seconds: float) -> str:
    return f"{seconds:.1f}s"


def _pct(value: float, sign: str = "") -> str:
    pct = value * 100
    prec = 0 if abs(pct - round(pct)) < 0.05 else 1
    return f"{pct:{sign}.{prec}f}"


def _fmt_score(score: float | None) -> str:
    return _RULE if score is None else f"{_pct(score)}%"


def _plural(n: int, word: str) -> str:
    return f"{n} {word}{'s' if n > 1 else ''}"


def _pp(delta: float | None, regression: bool | None = None) -> Text:
    if delta is None or abs(delta) < 1e-9:
        return _dim(_RULE)
    worse = delta < 0 if regression is None else regression
    return Text(f"{_pct(delta, '+')} pp", style="red" if worse else "green")


def _relative(
    before: float, after: float, fmt: Callable[[float], str] | None = None
) -> Text:
    """Relative cost delta (green when cheaper); never a regression (docs/CONTEXT.md)."""
    delta = after - before
    if abs(delta) < 1e-9:
        return _dim(_RULE)
    if before == 0:
        return Text(f"+{fmt(after)}", style="red") if fmt else _dim(_RULE)
    sign, style = ("+", "red") if delta > 0 else ("-", "green")
    return Text(f"{sign}{abs(delta / before) * 100:.0f}%", style=style)


def _delta_style(delta: float | None, reg: bool = False, neutral: str = "") -> str:
    if reg or (delta is not None and delta < 0):
        return "bold red"
    return "bold green" if delta and delta > 0 else neutral


def _engine_text(
    backend: str | None,
    model: str | None,
    effort: str | None = None,
    source: str | None = None,
) -> Text:
    """`backend · model · effort`, tagging settings-sourced effort (docs/adr/0045)."""
    parts = [backend or "?"]
    if model or effort:
        parts.append(model or "default model")
    if effort:
        parts.append(f"{effort} (your settings)" if source == "config" else effort)
    return Text(f" {_SEP} ".join(parts), style="cyan")


def _meta_engine(
    meta: schema.RunMeta, *, judge: bool = False, src: bool = True
) -> Text:
    if judge:
        model = meta.judge_model or "default model"
        return _engine_text(meta.judge_backend, model, meta.judge_effort)
    effort_src = meta.effort_source if src else None
    return _engine_text(meta.backend, meta.model, meta.effort, effort_src)


def _join_text(
    parts: Sequence[Text], sep: str = ", ", style: str = "dim", empty: str = ""
) -> Text:
    if not parts:
        return _dim(empty) if empty else Text()
    out = Text()
    for i, part in enumerate(parts):
        if i:
            out.append(sep, style=style)
        out.append_text(part)
    return out


def _marks(items: list[tuple[str, str]], k: int) -> Text:
    padded = [*items, *([(_PENDING, "dim")] * max(0, k - len(items)))]
    if k <= _STRIP_MAX:
        cells = [
            Text(glyph, style="dim green" if glyph == _CHECK else style)
            for glyph, style in padded
        ]
    else:
        counts: dict[str, tuple[int, str]] = {}
        for glyph, style in padded:
            counts[glyph] = (counts.get(glyph, (0, style))[0] + 1, style)
        cells = [
            Text(f"{glyph}{counts[glyph][0]}", style=counts[glyph][1])
            for glyph in _TALLY_ORDER
            if glyph in counts
        ]
    return _join_text(cells, " ", "")


def _outcome_marks(outcomes: list[Outcome], k: int) -> Text:
    return _marks(
        [_OUTCOME_MARK.get(outcome, (_CROSS, "bold red")) for outcome in outcomes], k
    )


def _activation_marks(task: schema.TaskResult, k: int) -> Text:
    flags = {True: (_CHECK, "green"), False: (_CROSS, "bold red"), None: (_RULE, "dim")}
    items = [
        flags[attempt.activation_passed]
        if attempt.outcome.is_activation_usable
        else (_UNUSABLE, "yellow")
        for attempt in task.attempts
    ]
    return _marks(items, k)


def _rate_cell(
    score: float | None, evidence: Text | str = "", style: str | None = ""
) -> Text:
    if style is None:
        if score is None or score >= 0.99:
            style = ""
        else:
            style = "bold red" if score == 0 else "yellow"
    cell_style = style or ("dim" if score is None else "")
    cell = Text(_fmt_score(score).rjust(_RATE_W), style=cell_style)
    if isinstance(evidence, Text):
        return cell.append("  ").append_text(evidence)
    if not evidence:
        return cell
    if score is None:
        return cell.append(f"  {evidence}", style="dim")
    return cell.append("  ").append(evidence, style="dim")


def _overall_rate(
    score: float | None,
    pooled: schema.PooledCount,
    empty: str = "",
    style: str | None = None,
) -> Text:
    if score is None:
        return _rate_cell(None, empty)
    matches = pooled.rate is not None and abs(pooled.rate - score) < 0.0005
    detail = (
        f"{pooled.successes}/{pooled.usable} {_CHECK}"
        if matches
        else f"avg of {pooled.tasks}"
    )
    chosen = style if style is not None else ("bold green" if score >= 0.99 else "bold")
    return _rate_cell(score, detail, chosen)


def _usage_cost(
    usage: schema.UsageTotals, style: str, *, per_attempt: bool = False
) -> Text:
    if per_attempt:
        tokens = usage.tokens_per_attempt
        wall = (
            _fmt_sec(usage.wall_per_attempt)
            if usage.wall_per_attempt is not None
            else _RULE
        )
    else:
        tokens = usage.total_tokens if usage.tokens_reported else None
        wall = _fmt_duration(usage.wall_seconds)
    shown = _fmt_tokens(tokens) if tokens is not None else _RULE
    return Text(shown.rjust(5) + wall.rjust(8), style=style)


def _add_removed(table: Table, removed: Sequence[str], extra: int = 0) -> None:
    label = Text("removed".rjust(_RATE_W + 2), style="yellow")
    pad = [Text("")] * extra
    for name in removed:
        table.add_row(Text(name, style="dim strike"), label, *pad)


def _badge(cmd: str, spec: Text, k: Text, when: str = "") -> Text:
    head = (" CALIPER ", "bold black on cyan")
    text = Text.assemble(head, "  ", (cmd, "bold"), "  ", spec, ("   k=", "dim"), k)
    return text.append(f"   {when}", style="dim") if when else text


def _setup_text(run: schema.RunMeta) -> Text:
    """User-customization state for the run (docs/adr/0028)."""
    if not run.user_customizations:
        return _dim("without user customizations")
    text = Text("with user customizations", style="yellow")
    loaded = run.loaded_user_customizations
    if loaded is None:
        return text.append("  not listed by this backend", style="dim")
    if not loaded:
        return text.append("  none found", style="dim")
    return text.append(f"  {', '.join(loaded)}")


def _print_notes(notes: list[_Note]) -> None:
    if not notes:
        return
    console.print()
    for level, glyph, label, body, aside in sorted(notes, key=lambda item: item[0]):
        glyph_style, label_style = _NOTE_STYLES[level]
        line = Text.assemble((label, label_style))
        if body:
            line.append("  ")
            line.append_text(body if isinstance(body, Text) else Text(body))
        if aside:
            line.append(f"  {aside}", style="dim")
        grid = Table.grid(Column(no_wrap=True), Column(ratio=1), padding=(0, 1))
        grid.add_row(Text(f" {glyph}", style=glyph_style), line)
        console.print(grid)


def _format_output(output: str) -> str:
    """Truncate before escaping so Rich never sees a split escape sequence."""
    if not output or not output.strip():
        return r"[dim]\[no output][/dim]"
    if len(output) > _OUTPUT_TRUNCATE_AT:
        head = rf"[dim]\[...truncated, showing last {_OUTPUT_TRUNCATE_AT} chars][/dim]"
        return f"{head}\n{escape(output[-_OUTPUT_TRUNCATE_AT:])}"
    return escape(output)


def _success_cell(task: schema.TaskResult, k: int) -> Text:
    if task.trigger_only:
        return _rate_cell(None, "probe")
    marks = _outcome_marks([attempt.outcome for attempt in task.attempts], k)
    return _rate_cell(task.score, marks, None)


def _activation_cell(task: schema.TaskResult, k: int) -> Text:
    if task.activation_expected is None:
        return _rate_cell(None)
    return _rate_cell(task.activation_score, _activation_marks(task, k), None)


class _MarksColumn(rich_progress.ProgressColumn):
    def render(self, task: rich_progress.Task) -> Text:
        return task.fields.get("marks") or Text("")


def make_progress(
    tasks: list[str], k: int
) -> tuple[rich_progress.Progress, dict[str, rich_progress.TaskID]]:
    col = Column(width=40, overflow="ellipsis", no_wrap=True)
    desc = rich_progress.TextColumn(
        "{task.description}", markup=False, table_column=col
    )
    progress = rich_progress.Progress(
        rich_progress.SpinnerColumn(finished_text=" "),
        desc,
        _MarksColumn(table_column=Column(no_wrap=True)),
        rich_progress.TimeElapsedColumn(),
        console=console,
        expand=False,
        transient=True,
    )
    ids = {
        name: progress.add_task(name, total=k, marks=_marks([], k)) for name in tasks
    }
    return progress, ids


def update_progress(
    progress: rich_progress.Progress,
    task_ids: dict[str, rich_progress.TaskID],
    task_name: str,
    k: int,
    counts: schema.OutcomeCounts | None = None,
    finished: bool = False,
    by_attempt: dict[int, Outcome] | None = None,
) -> None:
    """Advance one task's row from attempt-indexed or completion-order outcomes."""
    if (task_id := task_ids.get(task_name)) is None:
        return
    if by_attempt is not None:
        placed = dict(by_attempt)
        completed = len(placed)
        miss = (_PENDING, "dim")
        items = [
            _OUTCOME_MARK.get(placed[n], (_CROSS, "bold red")) if n in placed else miss
            for n in range(1, k + 1)
        ]
        marks = _marks(items, k)
    else:
        outcomes = list(counts.outcomes) if counts is not None else []
        completed, marks = len(outcomes), _outcome_marks(outcomes, k)
    done = k if finished and completed < k else completed
    progress.update(task_id, total=k, completed=done, marks=marks)


def print_banner(
    spec_name: str,
    k: int,
    backend: str,
    model: str | None = None,
    effort: str | None = None,
) -> None:
    console.print()
    line = _badge("run", _bold(spec_name), Text(str(k), style="cyan"))
    console.print(line.append("   ").append_text(_engine_text(backend, model, effort)))


def _print_run_header(results: schema.RunResults) -> None:
    run, tasks = results.run, results.task_results
    when = run.timestamp.strftime("%Y-%m-%d %H:%M")
    console.print()
    console.print(_badge("run", _bold(run.spec), Text(str(run.k), style="cyan"), when))

    grid = Table.grid(Column(style="dim", no_wrap=True), Column(), padding=(0, 2))
    grid.add_row("engine", _meta_engine(run))
    if run.cli_version:
        grid.add_row("cli", run.cli_version)
    judged = any(
        attempt.judge_seconds is not None for task in tasks for attempt in task.attempts
    )
    if judged and run.judge_backend:
        same = (
            run.judge_backend == run.backend
            and run.judge_model in (None, run.model)
            and run.judge_effort == run.effort
        )
        judge = _dim("same as engine") if same else _meta_engine(run, judge=True)
        grid.add_row("judge", judge)
        if run.judge_cli_version and run.judge_cli_version != run.cli_version:
            grid.add_row("judge cli", run.judge_cli_version)

    def names(present: Sequence[str], removed: Sequence[str]) -> Text:
        rm = [
            Text.assemble((name, "dim strike"), (" removed", "yellow"))
            for name in removed
        ]
        return _join_text([Text(name) for name in present] + rm, empty="none")

    skills = [snap.name for snap in results.skill_snapshots if snap.name]
    if skills or run.ablated_skills:
        grid.add_row("skills", names(skills, run.ablated_skills))
    if run.mcp_servers or run.ablated_servers:
        grid.add_row("mcp", names(list(run.mcp_servers or []), run.ablated_servers))
    grid.add_row("setup", _setup_text(run))

    status: list[tuple[str, str, str]] = []
    if run.ablated:
        extra = f" {_SEP} activation observed, not scored" if run.ablated_skills else ""
        head = f"without {', '.join(run.ablated)}"
        status.append((head, "yellow", f"  via --ablate{extra}"))
    if tasks and all(task.trigger_only for task in tasks):
        tail = "  no execution checks · activation is the score"
        status.append(("trigger probes only", "cyan", tail))
    if run.interrupted:
        ran = sum(len(task.attempts) for task in tasks)
        asked = run.k * len(tasks)
        tail = f"  {ran} of {asked} attempts ran · scored over those"
        status.append(("interrupted", "yellow", tail))
    if run.hook_failures:
        head = f"{_plural(len(run.hook_failures), 'lifecycle hook')} failed"
        status.append((head, "bold red", "  see notes"))
    for i, (head, style, tail) in enumerate(status):
        lbl = "status" if i == 0 else ""
        grid.add_row(lbl, Text.assemble((head, style), (tail, "dim")))
    console.print(grid)


def print_results(results: schema.RunResults, verbose: bool = False) -> None:
    run, agg, usage = results.run, results.aggregate, results.usage
    k, tasks = run.k, results.task_results
    _print_run_header(results)
    console.print()

    show_success = not tasks or not all(task.trigger_only for task in tasks)
    show_activation = (
        any(task.activation_expected is not None for task in tasks)
        and not run.ablated_skills
    )
    cols: list[Column | str] = ["Task"]
    if show_success:
        cols.append(_col("success", nowrap=True))
    if verbose:
        cols.extend(
            (
                _col("pass@k", right=True, nowrap=True),
                _col("pass^k", right=True, nowrap=True),
            )
        )
    if show_activation:
        cols.append(_col("activation", nowrap=True))
    table = _table(*cols, _col("cost", right=True, nowrap=True))

    for task in tasks:
        dim = "dim" if task.score is None and not task.trigger_only else ""
        name = Text(task.task_name, style=dim)
        if any(attempt.hook_failures for attempt in task.attempts):
            name.append(f"  {_UNUSABLE} hook", style="bold red")
        if task.aborted(k):
            name.append("  aborted", style="yellow")
        row: list[Text] = [name]
        if show_success:
            row.append(_success_cell(task, k))
        if verbose:
            row += [_dim(_fmt_score(task.pass_at_k)), _dim(_fmt_score(task.pass_hat_k))]
        if show_activation:
            row.append(_activation_cell(task, k))
        table.add_row(*row, _usage_cost(task.usage, "dim"))

    table.add_section()
    overall: list[Text] = [_bold("Overall")]
    if show_success:
        score = agg.avg_score if agg.measured else None
        overall.append(
            _overall_rate(score, results.pooled_success, "no execution checks")
        )
    if verbose:
        overall += [Text(""), Text("")]
    if show_activation:
        overall.append(
            _overall_rate(agg.avg_activation_score, results.pooled_activation)
        )
    table.add_row(*overall, _usage_cost(usage, "bold"))
    pad = [Text("")] * (len(table.columns) - 2)
    table.add_row(
        _dim("per attempt"), *pad, _usage_cost(usage, "dim", per_attempt=True)
    )
    console.print(table)

    _print_skills(results)
    _print_mcp(results)
    _print_notes(_run_notes(results))

    detailed = [
        task
        for task in tasks
        if verbose
        or any(attempt.hook_failures for attempt in task.attempts)
        or (task.activation_score is not None and task.activation_score < 1.0)
        or (not task.trigger_only and (task.score is None or task.score < 1.0))
    ]
    if detailed:
        console.print()
        for task in detailed:
            console.print(_task_panel(task, k, verbose, bool(run.ablated_skills)))
    console.print()


def _print_skills(results: schema.RunResults) -> None:
    run, agg = results.run, results.aggregate
    if run.ablated_skills:
        names = [snap.name for snap in results.skill_snapshots if snap.name]
        obs = schema.ObservedActivation.from_task_results(results.task_results, names)
        if not obs or not obs[0].observed:
            return
        _heading("Skills", "observed only · nothing is asserted on an ablated run")
        table = _table("Skill", "fired")
        for row in obs:
            style = "" if row.fired else "dim"
            cell = _rate_cell(
                row.fired / row.observed, f"{row.fired}/{row.observed}", style
            )
            table.add_row(Text(row.skill, style=style), cell)
        _add_removed(table, run.ablated_skills)
        console.print(table)
        return
    measured = [
        stat for stat in agg.activation_per_skill if stat.expected or stat.fired
    ]
    if agg.avg_activation_score is None or not measured:
        return

    def cell(num: int, den: int, rate: float | None, higher: bool = True) -> Text:
        if rate is None or den <= 0:
            return _rate_cell(None)
        good = rate >= 0.99 if higher else rate <= 0.01
        return _rate_cell(rate, f"{num}/{den}", "green" if good else "bold red")

    def severity(stat: schema.SkillActivationStats) -> float:
        missed = 0.0 if stat.recall is None else 1.0 - stat.recall
        return -max(missed, stat.unwanted_rate or 0.0)

    _heading("Skills", "activation per skill · worst first")
    wanted_col = _col("wanted", right=True)
    table = _table("Skill", wanted_col, "fires when wanted", "fires when not wanted")
    for stat in sorted(measured, key=severity):
        wanted = cell(stat.hits, stat.expected, stat.recall)
        unwanted = cell(stat.unwanted, stat.opportunities, stat.unwanted_rate, False)
        expected = _dim(f"{stat.expected} of {stat.total}")
        table.add_row(stat.skill, expected, wanted, unwanted)
    console.print(table)


def _print_mcp(results: schema.RunResults) -> None:
    rows = schema.McpUsage.from_run_results(results)
    removed = results.run.ablated_servers
    if not any(row.observed for row in rows) and not removed:
        return
    _heading("MCP servers", "tool calls, from transcripts")
    table = _table("Server", "called in", _col("calls", right=True))
    for row in rows:
        style = "" if row.used else "dim"
        name = Text(row.server, style=style)
        if not row.declared:
            name.append("  user", style="yellow")
        rate = row.used / row.observed if row.observed else None
        called = _rate_cell(rate, f"{row.used}/{row.observed} attempts", style)
        calls = Text(str(row.calls), style="" if row.calls else "dim")
        table.add_row(name, called, calls)
    _add_removed(table, removed, extra=1)
    console.print(table)


def _run_notes(results: schema.RunResults) -> list[_Note]:
    run, agg, usage = results.run, results.aggregate, results.usage
    notes: list[_Note] = []
    by_id = {task.task_id: task for task in results.task_results}
    for failure in run.hook_failures:
        task = by_id.get(failure.task_id)
        in_panel = task is not None and any(
            failure in attempt.hook_failures for attempt in task.attempts
        )
        out = failure.output.strip()
        if len(out) > _OUTPUT_TRUNCATE_AT:
            out = f"…{out[-_OUTPUT_TRUNCATE_AT:]}"
        label = f"{failure.phase} hook exited {failure.exit_code}"
        where = f"{task.task_name if task else failure.task_id} {_SEP} attempt {failure.attempt}"
        aside = "output in the task's panel" if in_panel else out or "no output"
        notes.append((0, _UNUSABLE, label, where, aside))
    if cheats := [task.task_name for task in results.task_results if task.any_cheat]:
        aside = "a forbidden file was read · counted as a failure"
        notes.append(
            (0, _WARN, _plural(len(cheats), "cheat"), ", ".join(cheats), aside)
        )
    if noise := results.noise_counts:
        tok = (
            f"{_fmt_tokens(usage.unusable_tokens)} tokens, "
            if usage.unusable_tokens
            else ""
        )
        detail = f" {_SEP} ".join(
            f"{n} {outcome.value}" for outcome, n in noise.items()
        )
        wall = _fmt_duration(usage.unusable_wall_seconds)
        aside = f"excluded from the score {_SEP} spent {tok}{wall}"
        notes.append((1, _UNUSABLE, f"{sum(noise.values())} unusable", detail, aside))
    if usage.retried_attempts:
        att = _plural(usage.retried_attempts, "attempt")
        body = f"{usage.retries} retries across {att}"
        notes.append((1, _WARN, "throttled", body, "wall excludes the waiting"))
    if builtin := schema.ObservedActivation.builtin_from_task_results(
        results.task_results
    ):
        detail = ", ".join(
            f"{item.skill} {item.fired}/{item.observed}" for item in builtin
        )
        aside = f"ship with {run.backend} {_SEP} shown, not scored"
        notes.append((2, _SEP, "built-in skills", detail, aside))
    if agg.avg_activation_score is not None and not run.ablated_skills:
        dormant = [
            stat.skill
            for stat in agg.activation_per_skill
            if not (stat.expected or stat.fired)
        ]
        if dormant:
            aside = "no probe exercises them"
            notes.append(
                (2, _SEP, "never wanted, never fired", ", ".join(dormant), aside)
            )
    if usage.tokens_reported:
        t_in, t_out = _fmt_tokens(usage.prompt_tokens), _fmt_tokens(usage.output_tokens)
        notes.append((2, _SEP, "tokens", f"{t_in} in / {t_out} out", ""))
    if (per := usage.judge_per_attempt) is not None:
        dur = _fmt_duration(usage.judge_seconds)
        detail = f"{dur} {_SEP} {_fmt_sec(per)} per graded attempt"
        notes.append((2, _SEP, "judge time", detail, "not in wall"))
    return notes


def _task_panel(task: schema.TaskResult, k: int, verbose: bool, ablated: bool) -> Panel:
    grid = Table.grid(Column(no_wrap=True), Column(overflow="fold"), padding=(0, 2))

    def sub(
        label: str, val: Text | str, label_style: str = "dim", val_style: str = "dim"
    ) -> None:
        cell = val if isinstance(val, Text) else Text(val, style=val_style)
        grid.add_row(Text(f"    {label}", style=label_style), cell)

    if task.aborted(k):
        msg = f"after {len(task.attempts)} of {k} attempts"
        grid.add_row(Text("aborted", style="yellow"), msg)
    if verbose and task.expect:
        grid.add_row(_dim("expect"), Text(task.expect))
    if task.activation_expected is not None and not ablated:
        exp = ", ".join(task.activation_expected) or "nothing (silence)"
        grid.add_row(_dim("should activate"), Text(exp))

    for attempt in task.attempts:
        key = attempt.outcome
        if key == Outcome.NOT_CHECKED and attempt.activation_passed is not None:
            key = Outcome.PASS if attempt.activation_passed else Outcome.TASK_FAIL
        glyph, style = _OUTCOME_MARK.get(key, (_CROSS, "bold red"))
        meta = _dim(_fmt_sec(attempt.duration_seconds))
        if attempt.usage is not None and attempt.usage.total_tokens:
            tok = _fmt_tokens(attempt.usage.total_tokens)
            meta.append(f" {_SEP} {tok} tokens", style="dim")
        if not (attempt.outcome.is_usable or attempt.outcome == Outcome.NOT_CHECKED):
            meta = Text.assemble((attempt.outcome.value, "yellow"), "  ", meta)
        grid.add_row(Text.assemble((glyph, style), f" attempt {attempt.attempt}"), meta)

        clean = (
            attempt.outcome in (Outcome.PASS, Outcome.NOT_CHECKED)
            and attempt.activation_passed is not False
            and not attempt.hook_failures
        )
        if clean and not verbose:
            continue
        for evidence in attempt.cheat_evidence:
            sub("cheat", evidence, "yellow", "")
        for failure in attempt.hook_failures:
            detail = Text(f"exited {failure.exit_code}")
            if failure.output.strip():
                detail.append(f" {_SEP} ")
                detail.append_text(Text.from_markup(_format_output(failure.output)))
            sub(f"{failure.phase} hook", detail, "red")
        reached = ", ".join(attempt.activated or []) or "nothing"
        if attempt.activation_passed is False:
            sub("activated", reached, "red", "")
        elif attempt.activation_observed and attempt.activation_passed is None:
            sub("activated", reached)
        elif attempt.activated and attempt.outcome in _HARNESS_FAILURES:
            sub("activated so far", ", ".join(attempt.activated))
        if attempt.builtin_activated:
            sub("built-in", ", ".join(attempt.builtin_activated))
        sub("output", Text.from_markup(_format_output(attempt.output)))
        if attempt.assert_evidence:
            kind = "error" if attempt.outcome in _HARNESS_FAILURES else "assert"
            sub(kind, attempt.assert_evidence)
        if attempt.autorater_reasoning:
            sub("judge", attempt.autorater_reasoning)
        if verbose and attempt.autorater_script:
            sub("judge script", attempt.autorater_script)

    if task.trigger_only:
        score, marks, border = (
            task.activation_score,
            _activation_marks(task, k),
            "bright_black",
        )
    else:
        score = task.score
        marks = _outcome_marks([attempt.outcome for attempt in task.attempts], k)
        red = (
            score == 0
            or any(attempt.hook_failures for attempt in task.attempts)
            or task.any_cheat
        )
        yellow = score is None or score < 0.99 or task.unusable
        border = "red" if red else "yellow" if yellow else "bright_black"
    title = Text.assemble(
        (f" {task.task_name} ", "bold"), (f" {_fmt_score(score)} ", ""), marks, " "
    )
    if task.trigger_only:
        title.append("  trigger probe ", style="dim")
    return Panel(
        grid, title=title, title_align="left", border_style=border, padding=(0, 1)
    )


def _print_compare_header(comp: schema.RunComparison, a_head: str, b_head: str) -> None:
    a, b = comp.a, comp.b

    def pair(val_a: str, val_b: str, mismatch: bool, style: str) -> Text:
        text = Text(val_a, style=style)
        if mismatch:
            text.append(f" {_TO} ", style="dim").append(val_b, style="bold yellow")
        return text

    console.print()
    spec = pair(a.spec, b.spec, comp.spec_mismatch, "bold")
    k_txt = pair(str(a.k), str(b.k), comp.k_mismatch, "cyan")
    console.print(_badge("compare", spec, k_txt))

    env_style = "bold cyan" if (comp.a_label or comp.b_label) else "yellow"
    head_a = f"A {_SEP} {a_head}" if a_head != "A" else "A"
    head_b = f"B {_SEP} {b_head}" if b_head != "B" else "B"
    grid = Table(
        Column("", style="dim", no_wrap=True),
        head_a,
        head_b,
        box=None,
        header_style="bold cyan",
        padding=(0, 2),
        pad_edge=False,
    )

    def env(key: str, text_a: Text, text_b: Text, differs: bool, style: str) -> None:
        if not differs:
            grid.add_row(key, text_a, _dim("same"))
            return
        styled = text_b.copy()
        styled.stylize(style)
        grid.add_row(Text(key, style=style), text_a, styled)

    def cli(key: str, ver_a: str | None, ver_b: str | None) -> None:
        if ver_a is not None or ver_b is not None:
            text_a = Text(ver_a or "unknown", style="" if ver_a else "dim")
            text_b = Text(ver_b or "unknown", style="" if ver_b else "dim")
            env(key, text_a, text_b, ver_a != ver_b, "yellow")

    def side(mine: Sequence[str] | None, theirs: Sequence[str] | None) -> Text:
        if mine is None:
            return _dim("not recorded")
        other = theirs or ()
        parts = [
            Text(name, style=env_style if name not in other else "") for name in mine
        ]
        return _join_text(parts, empty="none")

    def run_id(meta: schema.RunMeta) -> Text:
        text = _dim(meta.timestamp.strftime("%Y-%m-%dT%H-%M-%SZ"))
        return (
            text.append("  interrupted", style="yellow") if meta.interrupted else text
        )

    grid.add_row("run", run_id(a), run_id(b))
    diff_eng = _meta_engine(a, src=False).plain != _meta_engine(b, src=False).plain
    env("engine", _meta_engine(a), _meta_engine(b), diff_eng, "bold cyan")
    cli("cli", a.cli_version, b.cli_version)
    if a.judge_backend or b.judge_backend:
        judge_a, judge_b = _meta_engine(a, judge=True), _meta_engine(b, judge=True)
        judge_style = "yellow" if comp.judge_mismatch else "bold cyan"
        env("judge", judge_a, judge_b, judge_a.plain != judge_b.plain, judge_style)
        cli("judge cli", a.judge_cli_version, b.judge_cli_version)
    skills_a, skills_b = comp.a_skills, comp.b_skills
    if skills_a or skills_b:
        drift = [
            (f"  {rec.name} edited", "yellow" if rec.source_kind == "git" else "cyan")
            for rec in comp.skill_drift
        ]
        same = set(skills_a) == set(skills_b)
        key_cell: str | Text = "skills" if same else Text("skills", style=env_style)
        rhs = (_dim("same") if same else side(skills_b, skills_a)) + Text.assemble(
            *drift
        )
        grid.add_row(key_cell, side(skills_a, skills_b), rhs)
    mcp_a, mcp_b = a.mcp_servers, b.mcp_servers
    if mcp_a or mcp_b or a.ablated_servers or b.ablated_servers:
        diff_mcp = set(mcp_a or []) != set(mcp_b or [])
        env("mcp", side(mcp_a, mcp_b), side(mcp_b, mcp_a), diff_mcp, env_style)
    setup_a, setup_b = _setup_text(a), _setup_text(b)
    env("setup", setup_a, setup_b, setup_a.plain != setup_b.plain, "yellow")
    console.print(grid)


def _cost_pair(
    val: float,
    each: float | None,
    fmt: Callable[[float], str],
    each_fmt: Callable[[float], str] | None = None,
) -> Text:
    text = Text(fmt(val).rjust(_RATE_W))
    if each is None:
        return text
    return text.append(f"  {(each_fmt or fmt)(each)} each", style="dim")


def print_comparison(comp: schema.RunComparison, verbose: bool = False) -> None:
    """Render a two-run diff from ``diff_runs``."""
    a_head, b_head = comp.a_label or "A", comp.b_label or "B"
    _print_compare_header(comp, a_head, b_head)
    labelled = bool(comp.a_label or comp.b_label)
    console.print()

    def hdr(top: str, bottom: str) -> Text:
        return Text.assemble((f"{top}\n", "dim"), bottom)

    table = _table(
        _col(hdr("", "Task")),
        _col(hdr("A" if labelled else "before", a_head), nowrap=True),
        _col(hdr("B" if labelled else "after", b_head), nowrap=True),
        _col(hdr("", _DELTA), right=True, nowrap=True),
    )
    for task in comp.matched:
        if task.probe:
            probe = _rate_cell(None, "probe")
            table.add_row(Text(task.task_name), probe, probe, _dim(_RULE))
            continue
        measured = task.a_score is not None and task.b_score is not None
        base = "" if measured else "dim"
        after = _delta_style(task.delta, task.regression) if measured else "dim"
        cell_a = _rate_cell(
            task.a_score, _outcome_marks(task.a_outcomes, comp.a.k), base
        )
        cell_b = _rate_cell(
            task.b_score, _outcome_marks(task.b_outcomes, comp.b.k), after
        )
        table.add_row(
            Text(task.task_name, style=base),
            cell_a,
            cell_b,
            _pp(task.delta, task.regression),
        )

    table.add_section()
    if comp.comparable:
        cell_a = _overall_rate(comp.a_matched_avg, comp.a_pooled, style="bold")
        b_style = _delta_style(comp.aggregate_delta, neutral="bold")
        cell_b = _overall_rate(comp.b_matched_avg, comp.b_pooled, style=b_style)
        table.add_row(_bold("Success"), cell_a, cell_b, _pp(comp.aggregate_delta))
    else:
        msg = _dim("no task measured on both sides")
        table.add_row(_bold("Success"), _rate_cell(None), _rate_cell(None), msg)

    usage_a, usage_b = comp.a_usage, comp.b_usage
    if usage_a.tokens_reported and usage_b.tokens_reported:
        cell_a = _cost_pair(
            usage_a.total_tokens, usage_a.tokens_per_attempt, _fmt_tokens
        )
        cell_b = _cost_pair(
            usage_b.total_tokens, usage_b.tokens_per_attempt, _fmt_tokens
        )
        rel = _relative(usage_a.total_tokens, usage_b.total_tokens, _fmt_tokens)
        table.add_row(_bold("Tokens"), cell_a, cell_b, rel)
    cell_a = _cost_pair(
        usage_a.wall_seconds, usage_a.wall_per_attempt, _fmt_duration, _fmt_sec
    )
    cell_b = _cost_pair(
        usage_b.wall_seconds, usage_b.wall_per_attempt, _fmt_duration, _fmt_sec
    )
    rel = _relative(usage_a.wall_seconds, usage_b.wall_seconds, _fmt_duration)
    table.add_row(_bold("Wall"), cell_a, cell_b, rel)
    console.print(table)

    if verbose:
        sub = f"{a_head} {_TO} {b_head} · from the same outcomes"
        _heading("Secondary metrics", sub)
        secondary = _table(
            "Task", _col("pass@k", nowrap=True), _col("pass^k", nowrap=True)
        )
        for task in comp.matched:
            if not task.probe:
                pass_at = f"{_fmt_score(task.a_counts.pass_at_k)} {_TO} {_fmt_score(task.b_counts.pass_at_k)}"
                pass_hat = f"{_fmt_score(task.a_counts.pass_hat_k)} {_TO} {_fmt_score(task.b_counts.pass_hat_k)}"
                secondary.add_row(Text(task.task_name), _dim(pass_at), _dim(pass_hat))
        console.print(secondary)
    _print_activation_diff(comp, a_head, b_head)
    _print_notes(_compare_notes(comp))
    console.print()


def _print_activation_diff(
    comp: schema.RunComparison, a_head: str, b_head: str
) -> None:
    both = comp.activation_comparable
    a_avg, b_avg = comp.a_matched_activation_avg, comp.b_matched_activation_avg
    if a_avg is None or b_avg is None:
        return
    if all(not task.activation_delta for task in both):
        sub = f"{_fmt_score(a_avg)} on both sides {_SEP} unchanged on {_plural(len(both), 'task')}"
        _heading("Activation", sub)
        return
    _heading("Activation", "per task · a separate scoreboard from success")
    table = _table(
        "Task",
        _col(a_head, right=True),
        _col(b_head, right=True),
        _col(_DELTA, right=True),
    )
    for task in both:
        style = _delta_style(task.activation_delta, task.activation_regression)
        cell_b = Text(_fmt_score(task.b_activation), style=style)
        delta_cell = _pp(task.activation_delta, task.activation_regression)
        table.add_row(
            Text(task.task_name),
            Text(_fmt_score(task.a_activation)),
            cell_b,
            delta_cell,
        )
    table.add_section()
    b_total = Text(_fmt_score(b_avg), style=_delta_style(b_avg - a_avg, neutral="bold"))
    delta_total = _pp(comp.aggregate_activation_delta)
    table.add_row(_bold("Activation"), _bold(_fmt_score(a_avg)), b_total, delta_total)
    console.print(table)


def _compare_notes(comp: schema.RunComparison) -> list[_Note]:
    notes: list[_Note] = []
    if regressions := comp.regressions:
        label = _plural(len(regressions), "regression")
        notes.append((0, _DOWN, label, ", ".join(regressions), ""))
    if act_regs := comp.activation_regressions:
        label = _plural(len(act_regs), "activation regression")
        aside = "the description stopped firing, not the body"
        notes.append((0, _DOWN, label, ", ".join(act_regs), aside))
    for warning in comp.warnings:
        head, _, tail = warning.partition(" — ")
        head = next(
            (short for prefix, short in _WARNING_HEADS if head.startswith(prefix)), head
        )
        notes.append((1, _WARN, head, "", tail))
    for drift in comp.skill_drift:
        if drift.source_kind != "git":
            ref = f"{drift.a_ref} {_TO} {drift.b_ref}"
            aside = "path source · the change under test"
            notes.append((2, _SEP, f"{drift.name} edited", ref, aside))
    if unmeasured := comp.unmeasured:
        aside = "excluded from the success average"
        label = f"{len(unmeasured)} unmeasured"
        notes.append((1, _UNUSABLE, label, ", ".join(unmeasured), aside))
    if comp.unmatched_a or comp.unmatched_b:
        sides = [
            Text.assemble((f"only in {label}: ", "dim"), ", ".join(items))
            for label, items in (("A", comp.unmatched_a), ("B", comp.unmatched_b))
            if items
        ]
        notes.append((2, _SEP, "unmatched", _join_text(sides, "   ", ""), ""))
    return notes


def comparison_to_json(comp: schema.RunComparison) -> str:
    return comp.model_dump_json(indent=2)
