"""Terminal rendering for `caliper run`, `caliper report` and `caliper compare` (docs/adr/0014)."""

from collections import Counter
from collections.abc import Callable, Generator, Sequence
from contextlib import contextmanager
from typing import TypeVar

from rich import box
from rich import progress as rp
from rich.console import Console
from rich.markup import escape
from rich.panel import Panel
from rich.table import Column, Table
from rich.text import Text

from caliper.schema import results as schema
from caliper.schema.results import Outcome

_T = TypeVar("_T")
_Cell = Text | str
_Row = Sequence[_Cell]
_Note = tuple[int, str, str, _Cell, str]
_EngSrc = schema.RunMeta | tuple[str | None, str | None, str | None]

console = Console()
_HARNESS_FAILURES = frozenset({Outcome.TIMEOUT, Outcome.INFRA_ERROR})
_STRIP_MAX, _RATE_W, _OUTPUT_TRUNCATE_AT = 5, 6, 500
_GLYPHS = ("·—⚠✓✗→⊘·▼Δ", ("-", "-", "!", "+", "x", "->", "o", ".", "v", "delta"))
_NOTE_STYLES = (("bold red", "bold red"), ("yellow", "bold yellow"), ("dim", "bold"))
_WARNING_HEADS = (
    ("different skill neighbourhoods", "skills differ"),
    ("different MCP servers", "MCP servers differ"),
    ("different judges", "judges differ"),
    ("different user customizations", "setups differ"),
    ("comparing different specs", "specs differ"),
)
_ACT_OUTCOME = {True: Outcome.PASS, False: Outcome.TASK_FAIL, None: Outcome.NOT_CHECKED}

_UNICODE = False
_SEP = _RULE = _WARN = _CHECK = _CROSS = _TO = _UNUSABLE = _PENDING = _DOWN = ""
_DELTA = UNUSABLE_GLYPH = RULE_GLYPH = WARN_GLYPH = SEP_GLYPH = ""
_OUTCOME_MARK: dict[Outcome | None, tuple[str, str]] = {}


def _configure_glyphs(unicode: bool | None = None) -> None:
    global _UNICODE, _SEP, _RULE, _WARN, _CHECK, _CROSS, _TO, _UNUSABLE, _PENDING
    global _DOWN, _DELTA, UNUSABLE_GLYPH, RULE_GLYPH, WARN_GLYPH, SEP_GLYPH
    global _OUTCOME_MARK
    if unicode is None:
        unicode = "utf" in (getattr(console.file, "encoding", None) or "").lower()
    _UNICODE = unicode
    glyphs = _GLYPHS[0 if unicode else 1]
    _SEP, _RULE, _WARN, _CHECK, _CROSS, _TO, _UNUSABLE, _PENDING, _DOWN, _DELTA = glyphs
    UNUSABLE_GLYPH, RULE_GLYPH, WARN_GLYPH, SEP_GLYPH = _UNUSABLE, _RULE, _WARN, _SEP
    bad = (Outcome.INFRA_ERROR, Outcome.TIMEOUT, Outcome.JUDGE_ERROR)
    _OUTCOME_MARK = {
        Outcome.PASS: (_CHECK, "green"),
        Outcome.TASK_FAIL: (_CROSS, "bold red"),
        Outcome.CHEAT: (_WARN, "bold yellow"),
        Outcome.NOT_CHECKED: (_RULE, "dim"),
        None: (_PENDING, "dim"),
        **dict.fromkeys(bad, (_UNUSABLE, "yellow")),
    }


_configure_glyphs()


@contextmanager
def use_console(
    target: Console, *, unicode: bool | None = None
) -> Generator[None, None, None]:
    """Direct reporter output to ``target`` with matching glyph capabilities."""
    global console
    prev = console, _UNICODE
    console = target
    _configure_glyphs(unicode)
    try:
        yield
    finally:
        console = prev[0]
        _configure_glyphs(prev[1])


def _txt(text: str, style: str = "dim") -> Text:
    return Text(text, style=style)


def _col(header: _Cell, right: bool = False, nowrap: bool = False) -> Column:
    return Column(header, justify="right" if right else "left", no_wrap=nowrap)


def _heading(title: str, subtitle: str) -> None:
    console.print()
    console.print(Text.assemble((f" {title}", "bold"), (f"  {subtitle}", "dim")))


def _table(
    cols: Sequence[Column | str], rows: Sequence[_Row], footer: Sequence[_Row] = ()
) -> None:
    t = Table(*cols, box=box.ROUNDED, header_style="bold cyan")
    for r in rows:
        t.add_row(*r)
    if footer:
        t.add_section()
        for r in footer:
            t.add_row(*r)
    console.print(t)


def _fmt_tokens(n: float) -> str:
    if n >= 1_000_000:
        return f"{n / 1_000_000:.1f}M"
    return f"{n / 1_000:.0f}K" if n >= 1_000 else str(int(n))


def _fmt_duration(seconds: float) -> str:
    t = round(seconds)
    if t < 60:
        return f"{t}s"
    return f"{t // 60}m {t % 60}s" if t < 3600 else f"{t // 3600}h {(t % 3600) // 60}m"


def _fmt_tool_duration(seconds: float) -> str:
    if seconds < 0.1:
        return f"{seconds:.2f}s"
    if round(seconds, 1) >= 60:
        return _fmt_duration(seconds)
    return f"{seconds:.1f}s"


def _fmt_score(score: float | None, sign: str = "") -> str:
    if score is None:
        return _RULE
    p = score * 100
    return f"{p:{sign}.{0 if abs(p - round(p)) < 0.05 else 1}f}{' pp' if sign else '%'}"


def _plural(n: int, word: str) -> str:
    return f"{n} {word}{'s' if n > 1 else ''}"


def _relative(
    before: float, after: float, fmt: Callable[[float], str] | None = None
) -> Text:
    """Relative cost delta (green when cheaper); never a regression (docs/CONTEXT.md)."""
    delta = after - before
    if abs(delta) < 1e-9 or (before == 0 and not fmt):
        return _txt(_RULE)
    if before == 0 and fmt:
        return _txt(f"+{fmt(after)}", "red")
    pct = round(abs(delta / before) * 100)
    if pct == 0:
        return _txt(_RULE)
    sign, style = ("+", "red") if delta > 0 else ("-", "green")
    return _txt(f"{sign}{pct}%", style)


def _eng(source: _EngSrc, judge: bool = False, show_source: bool = True) -> Text:
    """`backend · model · effort`, tagging settings-sourced effort (docs/adr/0045)."""
    effort_source: str | None = None
    if isinstance(source, tuple):
        backend, model, effort = source
    elif judge:
        backend = source.judge_backend
        model = source.judge_model or "default model"
        effort = source.judge_effort
    else:
        backend, model, effort = source.backend, source.model, source.effort
        effort_source = source.effort_source if show_source else None
    parts = [backend or "?"] + ([model or "default model"] if model or effort else [])
    if effort:
        label = f"{effort} (your settings)" if effort_source == "config" else effort
        parts.append(label)
    return _txt(f" {_SEP} ".join(parts), "cyan")


def _join_text(parts: Sequence[Text], sep: str = ", ", empty: str = "") -> Text:
    if not parts:
        return _txt(empty) if empty else Text()
    st = "dim" if sep == ", " else ""
    return Text.assemble(parts[0], *(x for p in parts[1:] for x in ((sep, st), p)))


def _marks(source: Sequence[Outcome | None] | schema.TaskResult, k: int) -> Text:
    if isinstance(source, schema.TaskResult):
        source = [
            _ACT_OUTCOME[att.activation_passed]
            if att.outcome.is_activation_usable
            else Outcome.INFRA_ERROR
            for att in source.attempts
        ]
    padded = [_OUTCOME_MARK.get(out, (_CROSS, "bold red")) for out in source]
    padded += [(_PENDING, "dim")] * max(0, k - len(padded))
    if k <= _STRIP_MAX:
        cells = [
            _txt(glyph, "dim green" if glyph == _CHECK else style)
            for glyph, style in padded
        ]
        return _join_text(cells, " ")
    counts, styles = Counter(glyph for glyph, _ in padded), dict(padded)
    order = (_CHECK, _CROSS, _WARN, _UNUSABLE, _RULE, _PENDING)
    tallies = [
        _txt(f"{glyph}{counts[glyph]}", styles[glyph])
        for glyph in order
        if glyph in counts
    ]
    return _join_text(tallies, " ")


def _rate_cell(score: float | None, ev: _Cell = "", style: str | None = "") -> Text:
    if style is None:
        low = "bold red" if score == 0 else "yellow"
        style = "" if score is None or score >= 0.99 else low
    st = style or ("dim" if score is None else "")
    cell = _txt(_fmt_score(score).rjust(_RATE_W), st)
    if isinstance(ev, Text):
        return cell.append("  ").append(ev)
    if not ev:
        return cell
    if score is None:
        return cell.append(f"  {ev}", "dim")
    return cell.append("  ").append(ev, "dim")


def _overall_rate(
    score: float | None, pooled: schema.PooledCount, empty: str = "", style: str = ""
) -> Text:
    if score is None:
        return _rate_cell(None, empty)
    same = pooled.rate is not None and abs(pooled.rate - score) < 0.0005
    ratio = f"{pooled.successes}/{pooled.usable} {_CHECK}"
    st = style or ("bold green" if score >= 0.99 else "bold")
    return _rate_cell(score, ratio if same else f"avg of {pooled.tasks}", st)


def _print_badge(cmd: str, spec: Text, k: Text, tail: _Cell = "") -> None:
    console.print()
    head = (" CALIPER ", "bold black on cyan")
    t = Text.assemble(head, "  ", (cmd, "bold"), "  ", spec, ("   k=", "dim"), k)
    if isinstance(tail, Text):
        t.append("   ").append(tail)
    elif tail:
        t.append(f"   {tail}", "dim")
    console.print(t)


def _setup_text(run: schema.RunMeta) -> Text:
    """User-customization state for the run (docs/adr/0028)."""
    if not run.user_customizations:
        return _txt("without user customizations")
    text = _txt("with user customizations", "yellow")
    if loaded := run.loaded_user_customizations:
        return text.append(f"  {', '.join(loaded)}")
    tail = "  not listed by this backend" if loaded is None else "  none found"
    return text.append(tail, "dim")


def _print_notes(notes: list[_Note]) -> None:
    if not notes:
        return
    console.print()
    for lvl, glyph, label, body, aside in sorted(notes, key=lambda n: n[0]):
        gs, ls = _NOTE_STYLES[lvl]
        line = Text.assemble((label, ls))
        if body:
            line.append("  ").append(body)
        if aside:
            line.append(f"  {aside}", "dim")
        grid = Table.grid(Column(no_wrap=True), Column(ratio=1), padding=(0, 1))
        grid.add_row(_txt(f" {glyph}", gs), line)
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
    return _rate_cell(task.score, _marks([a.outcome for a in task.attempts], k), None)


def _activation_cell(task: schema.TaskResult, k: int) -> Text:
    if task.activation_expected is None:
        return _rate_cell(None)
    return _rate_cell(task.activation_score, _marks(task, k), None)


def make_progress(tasks: list[str], k: int) -> tuple[rp.Progress, dict[str, rp.TaskID]]:
    class _MarksCol(rp.ProgressColumn):
        def render(self, task: rp.Task) -> Text:
            return task.fields.get("marks") or Text("")

    col = Column(width=40, overflow="ellipsis", no_wrap=True)
    desc = rp.TextColumn("{task.description}", markup=False, table_column=col)
    mcol = _MarksCol(table_column=Column(no_wrap=True))
    cols = (rp.SpinnerColumn(finished_text=" "), desc, mcol, rp.TimeElapsedColumn())
    progress = rp.Progress(*cols, console=console, expand=False, transient=True)
    empty = _marks([], k)
    return progress, {n: progress.add_task(n, total=k, marks=empty) for n in tasks}


def update_progress(
    progress: rp.Progress,
    task_ids: dict[str, rp.TaskID],
    task_name: str,
    k: int,
    counts: schema.OutcomeCounts | None = None,
    finished: bool = False,
    by_attempt: dict[int, Outcome] | None = None,
) -> None:
    """Advance one task's row from attempt-indexed or completion-order outcomes."""
    if (tid := task_ids.get(task_name)) is None:
        return
    if by_attempt is not None:
        placed = dict(by_attempt)
        items: Sequence[Outcome | None] = [placed.get(n) for n in range(1, k + 1)]
        done = len(placed)
    else:
        items = list(counts.outcomes) if counts is not None else []
        done = len(items)
    done = k if finished and done < k else done
    progress.update(tid, total=k, completed=done, marks=_marks(items, k))


def print_banner(
    spec_name: str,
    k: int,
    backend: str,
    model: str | None = None,
    effort: str | None = None,
) -> None:
    eng = _eng((backend, model, effort))
    _print_badge("run", _txt(spec_name, "bold"), _txt(str(k), "cyan"), eng)


def print_results(results: schema.RunResults, verbose: bool = False) -> None:
    run, agg, usage = results.run, results.aggregate, results.usage
    k, tasks = run.k, results.task_results
    when = run.timestamp.strftime("%Y-%m-%d %H:%M")
    _print_badge("run", _txt(run.spec, "bold"), _txt(str(k), "cyan"), when)
    grid = Table.grid(Column(style="dim", no_wrap=True), Column(), padding=(0, 2))
    add = grid.add_row
    add("engine", _eng(run))
    if run.cli_version:
        add("cli", run.cli_version)
    judged = any(a.judge_seconds is not None for t in tasks for a in t.attempts)
    if judged and run.judge_backend:
        # Judge follows the backend only, never run.model (docs/adr/0034).
        same = (run.judge_backend, run.judge_model, run.judge_effort) == (
            run.backend,
            run.model,
            run.effort,
        )
        add("judge", _txt("same as engine") if same else _eng(run, True))
        if run.judge_cli_version and run.judge_cli_version != run.cli_version:
            add("judge cli", run.judge_cli_version)
    skills = [s.name for s in results.skill_snapshots if s.name]
    for key, cur, rem in (
        ("skills", skills, run.ablated_skills),
        ("mcp", list(run.mcp_servers or []), run.ablated_servers),
    ):
        if cur or rem:
            rm = [Text.assemble((n, "dim strike"), (" removed", "yellow")) for n in rem]
            add(key, _join_text([Text(n) for n in cur] + rm, empty="none"))
    add("setup", _setup_text(run))
    probes_only = results.trigger_only
    st_rows: list[tuple[str, str, str]] = []
    if run.ablated:
        ext = f" {_SEP} activation observed, not scored" if run.ablated_skills else ""
        head = f"without {', '.join(run.ablated)}"
        st_rows.append((head, "yellow", f"  via --ablate{ext}"))
    if probes_only:
        tail = "  no execution checks · activation is the score"
        st_rows.append(("trigger probes only", "cyan", tail))
    if run.interrupted:
        ran = sum(len(t.attempts) for t in tasks)
        tail = f"  {ran} of {k * len(tasks)} attempts ran · scored over those"
        st_rows.append(("interrupted", "yellow", tail))
    if run.hook_failures:
        head = f"{_plural(len(run.hook_failures), 'lifecycle hook')} failed"
        st_rows.append((head, "bold red", "  see notes"))
    for i, (head, style, tail) in enumerate(st_rows):
        add("" if i else "status", Text.assemble((head, style), (tail, "dim")))
    console.print(grid)
    console.print()

    def cost(u: schema.UsageTotals, style: str, per: bool = False) -> Text:
        tok = u.total_tokens if u.tokens_reported else None
        wall = _fmt_duration(u.wall_seconds)
        if per:
            tok = u.tokens_per_attempt
            wall = _RULE if u.wall_per_attempt is None else f"{u.wall_per_attempt:.1f}s"
        shown = _RULE if tok is None else _fmt_tokens(tok)
        return _txt(shown.rjust(5) + wall.rjust(8), style)

    any_act = any(t.activation_expected is not None for t in tasks)
    show_ok, show_act = not probes_only, any_act and not run.ablated_skills

    def pick(ok: _T, v: list[_T], act: _T) -> list[_T]:
        return ([ok] * show_ok) + (v * verbose) + ([act] * show_act)

    v_cols = [_col(h, True, True) for h in ("pass@k", "pass^k")]
    mid_c = pick(_col("success", False, True), v_cols, _col("activation", False, True))
    cols: list[Column | str] = ["Task", *mid_c, _col("cost", True, True)]
    rows: list[list[Text]] = []
    for task in tasks:
        dim = "dim" if task.score is None and not task.trigger_only else ""
        name = _txt(task.task_name, dim)
        if any(a.hook_failures for a in task.attempts):
            name.append(f"  {_UNUSABLE} hook", "bold red")
        if task.aborted(k):
            name.append("  aborted", "yellow")
        v_cells = [_txt(_fmt_score(task.pass_at_k)), _txt(_fmt_score(task.pass_hat_k))]
        mid = pick(_success_cell(task, k), v_cells, _activation_cell(task, k))
        rows.append([name, *mid, cost(task.usage, "dim")])
    score = agg.avg_score if agg.measured else None
    empty_ok = "no execution checks" if probes_only else "no usable attempts"
    o_ok = _overall_rate(score, results.pooled_success, empty_ok)
    o_act = _overall_rate(agg.avg_activation_score, results.pooled_activation)
    o_mid = pick(o_ok, [Text(), Text()], o_act)
    pad = [Text()] * (len(cols) - 2)
    foot = [_txt("Overall", "bold"), *o_mid, cost(usage, "bold")]
    per_row = [_txt("per attempt"), *pad, cost(usage, "dim", True)]
    _table(cols, rows, [foot, per_row])

    rm_lbl = _txt("removed".rjust(_RATE_W + 2), "yellow")
    aps = agg.activation_per_skill
    measured = [s for s in aps if s.expected or s.fired]
    if run.ablated_skills:
        obs = schema.ObservedActivation.from_task_results(tasks, skills)
        if obs and obs[0].observed:
            _heading("Skills", "observed only · nothing is asserted on an ablated run")
            s_rows: list[_Row] = []
            for r in obs:
                st = "" if r.fired else "dim"
                c = _rate_cell(r.fired / r.observed, f"{r.fired}/{r.observed}", st)
                s_rows.append((_txt(r.skill, st), c))
            s_rows.extend((_txt(n, "dim strike"), rm_lbl) for n in run.ablated_skills)
            _table(("Skill", "fired"), s_rows)
    elif agg.avg_activation_score is not None and measured:

        def act_cell(num: int, den: int, rate: float | None, hi: bool = True) -> Text:
            if rate is None or den <= 0:
                return _rate_cell(None)
            st = "green" if (rate >= 0.99 if hi else rate <= 0.01) else "bold red"
            return _rate_cell(rate, f"{num}/{den}", st)

        def sev(s: schema.SkillActivationStats) -> float:
            miss = 0.0 if s.recall is None else 1.0 - s.recall
            return -max(miss, s.unwanted_rate or 0.0)

        _heading("Skills", "activation per skill · worst first")
        wcol = _col("wanted", True)
        s_cols = ("Skill", wcol, "fires when wanted", "fires when not wanted")
        m_rows: list[_Row] = []
        for s in sorted(measured, key=sev):
            w = act_cell(s.hits, s.expected, s.recall)
            u = act_cell(s.unwanted, s.opportunities, s.unwanted_rate, False)
            m_rows.append((s.skill, _txt(f"{s.expected} of {s.total}"), w, u))
        _table(s_cols, m_rows)

    mcp_rows = schema.McpUsage.from_run_results(results)
    if any(r.observed for r in mcp_rows) or run.ablated_servers:
        _heading("MCP servers", "tool calls, from transcripts")
        show_time = any(r.tool_seconds is not None for r in mcp_rows)
        m_body: list[_Row] = []
        for r in mcp_rows:
            st = "" if r.used else "dim"
            name = _txt(r.server, st)
            if not r.declared:
                name.append("  user", "yellow")
            rate = r.used / r.observed if r.observed else None
            called = _rate_cell(rate, f"{r.used}/{r.observed} attempts", st)
            row: list[_Cell] = [
                name,
                called,
                _txt(str(r.calls), "" if r.calls else "dim"),
            ]
            if show_time:
                dur = (
                    _txt(_fmt_tool_duration(r.tool_seconds), "")
                    if r.tool_seconds is not None
                    else _txt(_RULE)
                )
                row.append(dur)
            m_body.append(row)
        for n in run.ablated_servers:
            ab_row: list[_Cell] = [_txt(n, "dim strike"), rm_lbl, Text()]
            if show_time:
                ab_row.append(Text())
            m_body.append(ab_row)
        m_cols: list[Column | str] = ["Server", "called in", _col("calls", True)]
        if show_time:
            m_cols.append(_col("time", True))
        _table(m_cols, m_body)

    if verbose and (tool_rows := schema.ToolUsage.from_run_results(results)):
        _heading("Tools", f"per-call sums, from transcripts {_SEP} slowest first")
        t_cols = ("Tool", _col("calls", True), _col("total", True), _col("avg", True))
        t_rows: list[_Row] = [
            (
                Text(r.tool),
                Text(
                    str(r.calls)
                    if r.timed_calls == r.calls
                    else f"{r.timed_calls}/{r.calls}"
                ),
                Text(_fmt_tool_duration(r.total_seconds)),
                _txt(_fmt_tool_duration(r.total_seconds / r.timed_calls)),
            )
            for r in tool_rows
        ]
        _table(t_cols, t_rows)

    notes: list[_Note] = []
    add_n = notes.append
    by_id = {t.task_id: t for t in tasks}
    for fail in run.hook_failures:
        t = by_id.get(fail.task_id)
        in_p = t is not None and any(fail in a.hook_failures for a in t.attempts)
        out = fail.output.strip()
        if len(out) > _OUTPUT_TRUNCATE_AT:
            out = f"…{out[-_OUTPUT_TRUNCATE_AT:]}"
        where = f"{t.task_name if t else fail.task_id} {_SEP} attempt {fail.attempt}"
        aside = "output in the task's panel" if in_p else out or "no output"
        lbl = f"{fail.phase} hook exited {fail.exit_code}"
        add_n((0, _UNUSABLE, lbl, where, aside))
    if cheats := [t.task_name for t in tasks if t.any_cheat]:
        aside = "a forbidden file was read · counted as a failure"
        add_n((0, _WARN, _plural(len(cheats), "cheat"), ", ".join(cheats), aside))
    if noise := results.noise_counts:
        ut = usage.unusable_tokens
        tok = f"{_fmt_tokens(ut)} tokens, " if ut else ""
        detail = f" {_SEP} ".join(f"{n} {o.value}" for o, n in noise.items())
        aside = f"excluded from the score {_SEP} spent {tok}{_fmt_duration(usage.unusable_wall_seconds)}"
        add_n((1, _UNUSABLE, f"{sum(noise.values())} unusable", detail, aside))
    if usage.retried_attempts:
        body = f"{usage.retries} retries across {_plural(usage.retried_attempts, 'attempt')}"
        add_n((1, _WARN, "throttled", body, "wall excludes the waiting"))
    if builtin := schema.ObservedActivation.builtin_from_task_results(tasks):
        detail = ", ".join(f"{b.skill} {b.fired}/{b.observed}" for b in builtin)
        aside = f"ship with {run.backend} {_SEP} shown, not scored"
        add_n((2, _SEP, "built-in skills", detail, aside))
    dorm = [s.skill for s in aps if not (s.expected or s.fired)]
    if agg.avg_activation_score is not None and not run.ablated_skills and dorm:
        aside = "no probe exercises them"
        add_n((2, _SEP, "never wanted, never fired", ", ".join(dorm), aside))
    if usage.tokens_reported:
        body = f"{_fmt_tokens(usage.prompt_tokens)} in / {_fmt_tokens(usage.output_tokens)} out"
        add_n((2, _SEP, "tokens", body, ""))
    if usage.tool_timed_attempts:
        parts = [_fmt_duration(usage.tool_seconds)]
        if (tool_per := usage.tool_per_attempt) is not None:
            parts.append(f"{tool_per:.1f}s per attempt")
        if (share := usage.tool_share) is not None:
            parts.append(f"{round(share * 100)}% of wall")
        add_n((2, _SEP, "tool time", f" {_SEP} ".join(parts), "part of wall"))
    if (per := usage.judge_per_attempt) is not None:
        dur = _fmt_duration(usage.judge_seconds)
        detail = f"{dur} {_SEP} {per:.1f}s per graded attempt"
        add_n((2, _SEP, "judge time", detail, "not in wall"))
    _print_notes(notes)

    shown = False
    for t in tasks:
        bad_act = t.activation_score is not None and t.activation_score < 1.0
        bad_ok = not t.trigger_only and (t.score is None or t.score < 1.0)
        if verbose or bad_act or bad_ok or any(a.hook_failures for a in t.attempts):
            if not shown:
                console.print()
                shown = True
            console.print(_task_panel(t, k, verbose, bool(run.ablated_skills)))
    console.print()


def _task_panel(task: schema.TaskResult, k: int, verbose: bool, ablated: bool) -> Panel:
    grid = Table.grid(Column(no_wrap=True), Column(overflow="fold"), padding=(0, 2))
    add = grid.add_row

    def sub(lbl: str, val: _Cell, ls: str = "dim", vs: str = "dim") -> None:
        add(_txt(f"    {lbl}", ls), val if isinstance(val, Text) else _txt(val, vs))

    if task.aborted(k):
        add(_txt("aborted", "yellow"), f"after {len(task.attempts)} of {k} attempts")
    if verbose and task.expect:
        add(_txt("expect"), Text(task.expect))
    if task.activation_expected is not None and not ablated:
        exp = ", ".join(task.activation_expected) or "nothing (silence)"
        add(_txt("should activate"), Text(exp))
    for att in task.attempts:
        key = att.outcome
        if key == Outcome.NOT_CHECKED and att.activation_passed is not None:
            key = _ACT_OUTCOME[att.activation_passed]
        glyph, style = _OUTCOME_MARK.get(key, (_CROSS, "bold red"))
        meta = _txt(f"{att.duration_seconds:.1f}s")
        if att.tool_seconds is not None:
            meta.append(f" ({att.tool_seconds:.1f}s tools)", "dim")
        if att.usage is not None and att.usage.total_tokens:
            meta.append(f" {_SEP} {_fmt_tokens(att.usage.total_tokens)} tokens", "dim")
        if not (att.outcome.is_usable or att.outcome == Outcome.NOT_CHECKED):
            meta = Text.assemble((att.outcome.value, "yellow"), "  ", meta)
        add(Text.assemble((glyph, style), f" attempt {att.attempt}"), meta)
        ok = att.outcome in (Outcome.PASS, Outcome.NOT_CHECKED)
        clean = ok and not att.hook_failures and att.activation_passed is not False
        if not verbose and clean:
            continue
        for ev in att.cheat_evidence:
            sub("cheat", ev, "yellow", "")
        for fail in att.hook_failures:
            detail = Text(f"exited {fail.exit_code}")
            if fail.output.strip():
                out_t = Text.from_markup(_format_output(fail.output))
                detail.append(f" {_SEP} ").append(out_t)
            sub(f"{fail.phase} hook", detail, "red")
        reached = ", ".join(att.activated or []) or "nothing"
        h_err = att.outcome in _HARNESS_FAILURES
        if att.activation_passed is False:
            sub("activated", reached, "red", "")
        elif att.activation_observed and att.activation_passed is None:
            sub("activated", reached)
        elif att.activated and h_err:
            sub("activated so far", reached)
        for lbl, val in (
            ("built-in", ", ".join(att.builtin_activated or ())),
            ("output", Text.from_markup(_format_output(att.output))),
            ("error" if h_err else "assert", att.assert_evidence),
            ("judge", att.autorater_reasoning),
            ("judge script", att.autorater_script if verbose else None),
        ):
            if val:
                sub(lbl, val)
    if task.trigger_only:
        score, marks, b = task.activation_score, _marks(task, k), "bright_black"
    else:
        score, marks = task.score, _marks([a.outcome for a in task.attempts], k)
        hook = any(a.hook_failures for a in task.attempts)
        red = score == 0 or hook or task.any_cheat
        yel = score is None or score < 0.99 or task.unusable
        b = "red" if red else "yellow" if yel else "bright_black"
    ts = f" {_fmt_score(score)} "
    title = Text.assemble((f" {task.task_name} ", "bold"), (ts, ""), marks, " ")
    if task.trigger_only:
        title.append("  trigger probe ", "dim")
    return Panel(grid, title=title, title_align="left", border_style=b, padding=(0, 1))


def print_comparison(comp: schema.RunComparison, verbose: bool = False) -> None:
    """Render a two-run diff from ``diff_runs``."""
    a, b = comp.a, comp.b
    a_head, b_head = comp.a_label or "A", comp.b_label or "B"
    labelled = bool(comp.a_label or comp.b_label)
    spec, k_txt = _txt(a.spec, "bold"), _txt(str(a.k), "cyan")
    if comp.spec_mismatch:
        spec.append(f" {_TO} ", "dim").append(b.spec, "bold yellow")
    if comp.k_mismatch:
        k_txt.append(f" {_TO} ", "dim").append(str(b.k), "bold yellow")
    _print_badge("compare", spec, k_txt)

    def delta_pair(
        delta: float | None, reg: bool | None = None, neutral: str = ""
    ) -> tuple[str, Text]:
        if delta is None or abs(delta) < 1e-9:
            return ("bold red" if reg else neutral), _txt(_RULE)
        worse = delta < 0 if reg is None else reg
        st = "bold red" if worse else "bold green" if delta > 0 else neutral
        return st, _txt(_fmt_score(delta, "+"), "red" if worse else "green")

    env_st = "bold cyan" if labelled else "yellow"
    ha = f"A {_SEP} {a_head}" if a_head != "A" else "A"
    hb = f"B {_SEP} {b_head}" if b_head != "B" else "B"
    h_cols = (Column("", style="dim", no_wrap=True), ha, hb)
    grid = Table(
        *h_cols, box=None, header_style="bold cyan", padding=(0, 2), pad_edge=False
    )
    add = grid.add_row

    def env(key: str, ta: Text, tb: Text, diff: bool, style: str) -> None:
        if not diff:
            add(key, ta, _txt("same"))
            return
        styled = tb.copy()
        styled.stylize(style)
        add(_txt(key, style), ta, styled)

    def cli(
        key: str,
        va: str | None,
        vb: str | None,
        used: tuple[bool, bool] = (True, True),
        style: str = "yellow",
    ) -> None:
        vals = (va if used[0] else None, vb if used[1] else None)
        if vals != (None, None):
            ta, tb = (
                _txt(v or "unknown", "" if v else "dim") if u else _txt("none")
                for v, u in zip(vals, used, strict=True)
            )
            env(key, ta, tb, vals[0] != vals[1], style)

    def side(mine: Sequence[str] | None, theirs: Sequence[str] | None) -> Text:
        if mine is None:
            return _txt("not recorded")
        other = theirs or ()
        parts = [_txt(n, env_st if n not in other else "") for n in mine]
        return _join_text(parts, empty="none")

    def run_id(m: schema.RunMeta) -> Text:
        t = _txt(m.timestamp.strftime("%Y-%m-%dT%H-%M-%SZ"))
        return t.append("  interrupted", "yellow") if m.interrupted else t

    add("run", run_id(a), run_id(b))
    diff_eng = _eng(a, show_source=False).plain != _eng(b, show_source=False).plain
    env("engine", _eng(a), _eng(b), diff_eng, "bold cyan")
    cli("cli", a.cli_version, b.cli_version)
    a_judged = bool(comp.a_usage.judged_attempts and a.judge_backend)
    b_judged = bool(comp.b_usage.judged_attempts and b.judge_backend)
    if a_judged or b_judged:
        ja = _eng(a, True) if a_judged else _txt("none")
        jb = _eng(b, True) if b_judged else _txt("none")
        j_st = "yellow" if comp.judge_mismatch else "bold cyan"
        env("judge", ja, jb, ja.plain != jb.plain, j_st)
        cli_st = "yellow" if (a_judged and b_judged) else j_st
        cli(
            "judge cli",
            a.judge_cli_version,
            b.judge_cli_version,
            (a_judged, b_judged),
            cli_st,
        )
    sa, sb = comp.a_skills, comp.b_skills
    if sa or sb:
        drift = [
            (f"  {r.name} edited", "yellow" if r.source_kind == "git" else "cyan")
            for r in comp.skill_drift
        ]
        same = set(sa) == set(sb)
        rhs = (_txt("same") if same else side(sb, sa)) + Text.assemble(*drift)
        add("skills" if same else _txt("skills", env_st), side(sa, sb), rhs)
    ma, mb = a.mcp_servers, b.mcp_servers
    if ma or mb or a.ablated_servers or b.ablated_servers:
        env("mcp", side(ma, mb), side(mb, ma), set(ma or []) != set(mb or []), env_st)
    sta, stb = _setup_text(a), _setup_text(b)
    env("setup", sta, stb, sta.plain != stb.plain, "yellow")
    console.print(grid)
    console.print()

    def hdr(top: str, bottom: str) -> Text:
        return Text.assemble((f"{top}\n", "dim"), bottom)

    a_top, b_top = ("A", "B") if labelled else ("before", "after")
    c_a = _col(hdr(a_top, a_head), False, True)
    c_b = _col(hdr(b_top, b_head), False, True)
    cols = (_col(hdr("", "Task")), c_a, c_b, _col(hdr("", _DELTA), True, True))
    rows: list[_Row] = []
    for task in comp.matched:
        if task.probe:
            probe = _rate_cell(None, "probe")
            rows.append((Text(task.task_name), probe, probe, _txt(_RULE)))
            continue
        measured = task.a_score is not None and task.b_score is not None
        base = "" if measured else "dim"
        after, dp = delta_pair(task.delta, task.regression)
        b_st = after if measured else "dim"
        ca = _rate_cell(task.a_score, _marks(task.a_outcomes, a.k), base)
        cb = _rate_cell(task.b_score, _marks(task.b_outcomes, b.k), b_st)
        rows.append((_txt(task.task_name, base), ca, cb, dp))
    if comp.comparable:
        ca = _overall_rate(comp.a_matched_avg, comp.a_pooled, style="bold")
        b_st, dp = delta_pair(comp.aggregate_delta, neutral="bold")
        cb = _overall_rate(comp.b_matched_avg, comp.b_pooled, style=b_st)
        footer: list[_Row] = [(_txt("Success", "bold"), ca, cb, dp)]
    else:
        na, msg = _rate_cell(None), _txt("no task measured on both sides")
        footer = [(_txt("Success", "bold"), na, na, msg)]
    ua, ub = comp.a_usage, comp.b_usage

    def cpair(total: float, each: float | None, tok: bool = False) -> Text:
        t = Text((_fmt_tokens(total) if tok else _fmt_duration(total)).rjust(_RATE_W))
        et = None if each is None else (_fmt_tokens(each) if tok else f"{each:.1f}s")
        return t if et is None else t.append(f"  {et} each", "dim")

    if ua.tokens_reported and ub.tokens_reported:
        rel = _relative(ua.total_tokens, ub.total_tokens, _fmt_tokens)
        ta = cpair(ua.total_tokens, ua.tokens_per_attempt, True)
        tb = cpair(ub.total_tokens, ub.tokens_per_attempt, True)
        footer.append((_txt("Tokens", "bold"), ta, tb, rel))
    rel = _relative(ua.wall_seconds, ub.wall_seconds, _fmt_duration)
    ta = cpair(ua.wall_seconds, ua.wall_per_attempt)
    tb = cpair(ub.wall_seconds, ub.wall_per_attempt)
    footer.append((_txt("Wall", "bold"), ta, tb, rel))
    if ua.tool_timed_attempts and ub.tool_timed_attempts:
        rel = _relative(ua.tool_seconds, ub.tool_seconds, _fmt_tool_duration)
        ta = cpair(ua.tool_seconds, ua.tool_per_attempt)
        tb = cpair(ub.tool_seconds, ub.tool_per_attempt)
        footer.append((_txt("Tools", "bold"), ta, tb, rel))
    _table(cols, rows, footer)

    if verbose:
        sub = f"{a_head} {_TO} {b_head} · from the same outcomes"
        _heading("Secondary metrics", sub)
        sec_cols = ("Task", _col("pass@k", False, True), _col("pass^k", False, True))
        sec_rows: list[_Row] = []
        for t in comp.matched:
            if not t.probe:
                pa = f"{_fmt_score(t.a_counts.pass_at_k)} {_TO} {_fmt_score(t.b_counts.pass_at_k)}"
                ph = f"{_fmt_score(t.a_counts.pass_hat_k)} {_TO} {_fmt_score(t.b_counts.pass_hat_k)}"
                sec_rows.append((Text(t.task_name), _txt(pa), _txt(ph)))
        _table(sec_cols, sec_rows)

    both = comp.activation_comparable
    a_avg, b_avg = comp.a_matched_activation_avg, comp.b_matched_activation_avg
    if a_avg is not None and b_avg is not None:
        if all(not t.activation_delta for t in both):
            sub = f"{_fmt_score(a_avg)} on both sides {_SEP} unchanged on {_plural(len(both), 'task')}"
            _heading("Activation", sub)
        else:
            _heading("Activation", "per task · a separate scoreboard from success")
            a_cols = ("Task", *(_col(h, True) for h in (a_head, b_head, _DELTA)))
            a_rows: list[_Row] = []
            for t in both:
                st, dp = delta_pair(t.activation_delta, t.activation_regression)
                ca = Text(_fmt_score(t.a_activation))
                cb = _txt(_fmt_score(t.b_activation), st)
                a_rows.append((Text(t.task_name), ca, cb, dp))
            b_st, dt = delta_pair(comp.aggregate_activation_delta, neutral="bold")
            at, bt = _txt(_fmt_score(a_avg), "bold"), _txt(_fmt_score(b_avg), b_st)
            _table(a_cols, a_rows, [(_txt("Activation", "bold"), at, bt, dt)])

    notes: list[_Note] = []
    add_n = notes.append
    if regs := comp.regressions:
        add_n((0, _DOWN, _plural(len(regs), "regression"), ", ".join(regs), ""))
    if ar := comp.activation_regressions:
        lbl = _plural(len(ar), "activation regression")
        aside = "the description stopped firing, not the body"
        add_n((0, _DOWN, lbl, ", ".join(ar), aside))
    for w in comp.warnings:
        h, _, tail = w.partition(" — ")
        head = next((s for p, s in _WARNING_HEADS if h.startswith(p)), h)
        add_n((1, _WARN, head, "", tail))
    for d in comp.skill_drift:
        if d.source_kind != "git":
            aside = "path source · the change under test"
            add_n((2, _SEP, f"{d.name} edited", f"{d.a_ref} {_TO} {d.b_ref}", aside))
    if unm := comp.unmeasured:
        aside = "excluded from the success average"
        add_n((1, _UNUSABLE, f"{len(unm)} unmeasured", ", ".join(unm), aside))
    if sides := [
        Text.assemble((f"only in {lbl}: ", "dim"), ", ".join(items))
        for lbl, items in (("A", comp.unmatched_a), ("B", comp.unmatched_b))
        if items
    ]:
        add_n((2, _SEP, "unmatched", _join_text(sides, "   "), ""))
    _print_notes(notes)
    console.print()


def comparison_to_json(comp: schema.RunComparison) -> str:
    return comp.model_dump_json(indent=2)
