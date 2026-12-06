"""Schema, usage totals, comparison delta, and terminal rendering for tool time."""

from __future__ import annotations

import io
import json
from datetime import datetime, timezone

import pytest
from pydantic import ValidationError
from rich.console import Console

from caliper import reporter as rep
from caliper.compare import diff_runs
from caliper.schema import results as sr
from caliper.schema.results import Outcome

TT = sr.TranscriptTurn
TF, TO, IE = Outcome.TASK_FAIL, Outcome.TIMEOUT, Outcome.INFRA_ERROR


def _t(tool: str | None = None, dur: float | None = None, role: str = "tool_use"):
    return TT(role=role, content="", tool_name=tool, duration_seconds=dur)


def _a(dur=10.0, tool=None, out=Outcome.PASS, turns=None, **kw) -> sr.AttemptRecord:
    base = {"attempt": 1, "output": "ok", "duration_seconds": dur, "outcome": out}
    return sr.AttemptRecord(**base, tool_seconds=tool, transcript=turns, **kw)


def _r(*atts: sr.AttemptRecord, mcp=None, ablated=None) -> sr.RunResults:
    nums = [a.model_copy(update={"attempt": i}) for i, a in enumerate(atts, 1)]
    tasks = [sr.TaskResult(task_id="t1", task_name="alpha", attempts=nums)]
    ts, k = datetime(2026, 7, 1, 12, 0, tzinfo=timezone.utc), len(nums)
    kw = {"spec": "d", "timestamp": ts, "k": k, "backend": "claude-code"}
    m = sr.RunMeta(**kw, mcp_servers=mcp, ablated=ablated or [])
    s = [sr.SkillSnapshot(name="my-skill", path="/fake/SKILL.md")]
    agg = sr.AggregateScore.from_task_results(tasks, k=k)
    return sr.RunResults(run=m, skill_snapshots=s, task_results=tasks, aggregate=agg)


def _render(fn, *args, ansi=False, unicode=True, **kw) -> str:
    buf, cs = io.StringIO(), "standard" if ansi else None
    ck = {"file": buf, "width": 160, "no_color": not ansi, "color_system": cs}
    with rep.use_console(Console(**ck, force_terminal=ansi), unicode=unicode):
        fn(*args, **kw)
    return buf.getvalue()


def _cells(out: str, needle: str) -> list[str]:
    ln = next(line for line in out.splitlines() if needle in line and "│" in line)
    return [c.strip() for c in ln.split("│")[1:-1]]


@pytest.mark.parametrize("val", [None, 0.0, 0.04, 12.5])
def test_validation_and_roundtrip(val: float | None) -> None:
    raw = _a(tool=val, turns=[_t("bash", val)]).model_dump_json()
    rec = sr.AttemptRecord.model_validate_json(raw)
    assert rec.tool_seconds == val
    assert [t.duration_seconds for t in rec.transcript or []] == [val]


@pytest.mark.parametrize("bad", [-0.001, float("nan"), float("inf"), float("-inf")])
def test_invalid_durations_rejected(bad: float) -> None:
    with pytest.raises(ValidationError):
        _a(tool=bad)
    with pytest.raises(ValidationError):
        _t("bash", bad)


def test_legacy_json_loads_defaults() -> None:
    raw = {"attempt": 1, "output": "ok", "duration_seconds": 4.2, "outcome": "pass"}
    raw["transcript"] = [{"role": "tool_use", "content": "", "tool_name": "read"}]
    att = sr.AttemptRecord.model_validate(raw)
    assert att.tool_seconds is None
    assert [t.duration_seconds for t in att.transcript or []] == [None]
    t = sr.UsageTotals.model_validate({"wall_seconds": 4.2, "attempts": 1})
    got = (t.tool_seconds, t.tool_timed_attempts, t.tool_per_attempt, t.tool_share)
    assert got == (0.0, 0, None, None)


_MIXED = [(10, 4.0), (20, 8.0, TF), (30, 24.0, TO), (15, None)]
_TOTAL_CASES = [
    ([(10, None)], (0.0, 0.0, 0, 0, None, None)),
    ([(10, 0.0), (10, 0.0)], (0.0, 0.0, 2, 2, 0.0, 0.0)),
    (_MIXED, (36.0, 12.0, 3, 2, 6.0, 0.6)),
    ([(10, None), (20, 10.0, IE)], (10.0, 0.0, 1, 0, None, 0.5)),
    ([(0.0, 0.0)], (0.0, 0.0, 1, 1, 0.0, None)),
    ([(10, 14.5)], (14.5, 14.5, 1, 1, 14.5, 1.0)),
]


@pytest.mark.parametrize(("rows", "exp"), _TOTAL_CASES)
def test_usage_totals_and_roundtrip(rows, exp) -> None:
    tok = sr.TokenUsage(input_tokens=100)
    atts = [_a(*r, usage=tok if len(r) == 3 and r[2] == TF else None) for r in rows]
    tsk = sr.TaskResult(task_id="t1", task_name="a", attempts=atts)
    tot = sr.UsageTotals.from_task_results([tsk])
    ks = ("tool_seconds", "usable_tool_seconds", "tool_timed_attempts")
    ks += ("usable_tool_timed_attempts", "tool_per_attempt", "tool_share")
    for g in (tot, sr.UsageTotals.model_validate_json(tot.model_dump_json())):
        assert tuple(getattr(g, k) for k in ks) == pytest.approx(exp)


def test_mcp_and_tool_usage_aggregation() -> None:
    assert sr.McpUsage("docs", True, 1, 2, 3).tool_seconds is None
    assert sr.ToolUsage("bash", 2, 0, 0.0).avg_seconds is None
    noise = [_t(role="assistant"), _t("bash"), _t(None, 1.0), _t("", 1.0)]
    noise.append(_t("bash", 2.0, "tool_result"))
    assert sr.ToolUsage.from_run_results(_r(_a(), _a(turns=noise))) == []
    t1 = [_t("mcp__a__s", 1.2), _t("mcp__a__s", 9.9, "tool_result"), _t("mcp__a__f")]
    t1 += [_t("mcp__b__p"), _t("mcp__z__n", 0.0), _t("zeta", 1.5), _t("alpha", 1.5)]
    t2 = [_t("mcp__a__f", 0.8), _t("read", 2.0), _t("read")]
    t3 = [_t("mcp__b__p", 5.0), _t("bash", 15.0), _t("read", 1.0)]
    atts = [_a(turns=t1), _a(turns=t2), _a(out=TO, turns=t3), _a()]
    res = _r(*atts, mcp=["a", "b", "z", "idle"])
    srv = {r.server: r for r in sr.McpUsage.from_run_results(res)}
    assert (srv["a"].calls, srv["a"].tool_seconds) == (3, pytest.approx(2.0))
    assert (srv["b"].calls, srv["b"].tool_seconds) == (1, None)
    assert (srv["z"].tool_seconds, srv["idle"].tool_seconds) == (0.0, None)
    tools = [r for r in sr.ToolUsage.from_run_results(res) if r.tool != "mcp__b__p"]
    got = [(r.tool, r.calls, r.timed_calls, r.total_seconds) for r in tools[:4]]
    exp = [("bash", 1, 1, 15.0), ("read", 3, 2, 3.0)]
    exp += [("alpha", 1, 1, 1.5), ("zeta", 1, 1, 1.5)]
    assert got == exp
    assert tools[1].avg_seconds == pytest.approx(1.5)


def test_comparison_tool_delta() -> None:
    a, b = _r(_a(tool=3.0), _a(tool=3.0)), _r(_a(tool=9.0), _a(tool=9.0))
    none_r, zero_r = _r(_a()), _r(_a(tool=0.0))
    fwd, rev = diff_runs(a, b), diff_runs(b, a)
    assert (fwd.tool_delta, rev.tool_delta) == pytest.approx((12.0, -12.0))
    assert fwd.has_regression is False
    assert json.loads(fwd.model_dump_json())["tool_delta"] == pytest.approx(12.0)
    assert diff_runs(none_r, b).tool_delta is None
    assert diff_runs(a, none_r).tool_delta is None
    assert diff_runs(zero_r, zero_r).tool_delta == 0.0


def test_fmt_tool_duration_tiers() -> None:
    c = {0.0: "0.00s", 0.04: "0.04s", 0.094: "0.09s", 0.1: "0.1s", 2.34: "2.3s"}
    c |= {59.94: "59.9s", 59.95: "1m 0s", 60.0: "1m 0s", 125.0: "2m 5s"}
    c[3660.0] = "1h 1m"
    assert {s: rep._fmt_tool_duration(s) for s in c} == c


def test_reporter_notes_panels_mcp_and_verbose_tools() -> None:
    pr = rep.print_results
    turns = [_t("mcp__docs__g", 0.04), _t("mcp__mail__l"), _t("bash", 3.0)]
    turns += [_t("bash", 1.0), _t("read", 2.4), _t("read"), _t("read")]
    tok, ab = sr.TokenUsage(input_tokens=500, output_tokens=50), ["mcp:removed"]
    a1 = _a(20, 10.0, TF, turns, judge_seconds=2.0, usage=tok)
    a2 = _a(20, 6.0, judge_seconds=4.0)
    res = _r(a1, a2, _a(8), mcp=["docs", "mail"], ablated=ab)
    out = _render(pr, res)
    assert "tool time  16s · 8.0s per attempt · 40% of wall  part of wall" in out
    assert out.index("tokens") < out.index("tool time") < out.index("judge time")
    assert "20.0s (10.0s tools)" in out
    assert "per-call sums, from transcripts" not in out
    assert _cells(out, "Server") == ["Server", "called in", "calls", "time"]
    cols = (_cells(out, "docs")[3], _cells(out, "mail")[3], _cells(out, "removed")[3])
    assert cols == ("0.04s", "—", "")
    v = _render(pr, res, verbose=True)
    assert "Tools  per-call sums, from transcripts · slowest first" in v
    assert _cells(v, "bash") == ["bash", "2", "4.0s", "2.0s"]
    assert _cells(v, "read") == ["read", "1/3", "2.4s", "2.4s"]
    assert v.index("bash") < v.index("read")
    assert "tools)" not in next(ln for ln in v.splitlines() if "attempt 3" in ln)
    ascii_v = _render(pr, res, verbose=True, unicode=False)
    assert "per-call sums, from transcripts - slowest first" in ascii_v
    assert "tool time" not in _render(pr, _r(_a()))
    out_un = _render(pr, _r(_a(20, 10.0, TO)))
    assert "tool time  10s · 50% of wall  part of wall" in out_un
    assert "per attempt" not in out_un.split("tool time", 1)[1]
    out_z = _render(pr, _r(_a(0.0, 0.0)))
    assert "tool time  0s · 0.0s per attempt  part of wall" in out_z
    assert "% of wall" not in out_z
    u = _r(_a(turns=[_t("mcp__docs__g")]), mcp=["docs"])
    assert _cells(_render(pr, u), "Server") == ["Server", "called in", "calls"]
    assert "per-call sums" not in _render(pr, _r(_a()), verbose=True)


def test_reporter_comparison_tools_row() -> None:
    def cmp(x: sr.RunResults, y: sr.RunResults, ansi=False) -> str:
        return _render(rep.print_comparison, diff_runs(x, y), ansi=ansi)

    def tline(x: sr.RunResults, y: sr.RunResults) -> str:
        return next(ln for ln in cmp(x, y, ansi=True).splitlines() if "Tools" in ln)

    a, b = _r(_a(20, 10.0), _a(20, 10.0)), _r(_a(20, 5.0), _a(20, 5.0))
    out = cmp(a, b)
    assert out.index("Wall") < out.index("Tools")
    row = _cells(out, "Tools")
    assert row == ["Tools", "20s  10.0s each", "10s  5.0s each", "-50%"]
    assert "\x1b[32m-50%\x1b[0m" in tline(a, b)
    assert "\x1b[31m+100%\x1b[0m" in tline(b, a)
    z, sub, tiny = _r(_a(tool=0.0)), _r(_a(tool=0.4)), _r(_a(tool=0.03))
    sub_ln = tline(z, sub)
    assert "\x1b[31m+0.4s\x1b[0m" in sub_ln
    assert "+0s" not in sub_ln
    assert "\x1b[31m+0.03s\x1b[0m" in tline(z, tiny)
    assert _cells(cmp(z, z), "Tools")[3] == "—"
    un_row = _cells(cmp(_r(_a(20, 10.0, TO)), b), "Tools")
    assert un_row == ["Tools", "10s", "10s  5.0s each", "—"]
    none_r = _r(_a())
    assert "Tools" not in cmp(none_r, b)
    assert "Tools" not in cmp(a, none_r)
