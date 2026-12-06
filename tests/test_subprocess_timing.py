"""Subprocess line-arrival timing and shared harness timing primitives."""

from __future__ import annotations

import math
import os
import subprocess
import sys
import time
import uuid
from pathlib import Path

import pytest
from conftest import patch_cli_calls, run_context, timed_proc

from caliper import cancel
from caliper.harness import base

NAN, INF = float("nan"), float("inf")
BAD = (True, False, NAN, INF, -INF, None, "1.5", [1.0], {"s": 1.0})


class _DummyHarness(base.CliHarness):
    config_home, name = ".dummy", "dummy"
    report: base.AgentReport | None = None

    def _command(self, ctx, planted):
        return [sys.executable, "-c", "print('ok')"], None, None

    def _read(self, proc: base.ProcessResult, ctx) -> base.AgentReport:
        return self.report or base.AgentReport(final_output=proc.stdout)


def _run_py(script: str, cwd: Path, timeout: int = 10, mode: str = "native"):
    cmd, env = [sys.executable, "-u", "-c", script], dict(os.environ)
    if mode == "native":
        return _DummyHarness()._execute(cmd, env=env, cwd=str(cwd), timeout=timeout)
    tag, pipe = uuid.uuid4().hex, subprocess.PIPE
    kw = {"stdin": subprocess.DEVNULL, "stdout": pipe, "stderr": pipe, "text": True}
    kw |= {
        "encoding": "utf-8",
        "env": {**env, cancel.PROCESS_TAG: tag},
        "cwd": str(cwd),
    }
    popen = subprocess.Popen(cmd, start_new_session=True, **kw)
    with popen, cancel.track(popen, process_tag=tag):
        return base._communicate_windows(popen, time.monotonic() + timeout)


@pytest.mark.parametrize(
    ("raw", "fin", "sec"),
    [(0, 0.0, 0.0), (-0.0, -0.0, 0.0), (1.25, 1.25, 1.25), (-0.001, -0.001, None)]
    + [(3, 3.0, 3.0), (1e-6, 1e-6, 1e-6), (-3.5, -3.5, None)]
    + [(v, None, None) for v in BAD],
)
def test_finite_number_and_valid_seconds(raw, fin, sec) -> None:
    got_f, got_s = base.finite_number(raw), base.valid_seconds(raw)
    assert (got_f, got_s) == (fin, sec)
    assert fin is None or isinstance(got_f, float)
    if sec is not None:
        assert isinstance(got_s, float)
        assert math.copysign(1.0, got_s) == 1.0


@pytest.mark.parametrize(
    ("spans", "want"),
    [
        ([], 0.0),
        ([(1.0, 3.5)], 2.5),
        ([(1.0, 2.0), (4.0, 6.5)], 3.5),
        ([(1.0, 4.0), (2.5, 6.0), (1.5, 3.0)], 5.0),
        ([(5.0, 7.0), (1.0, 3.0), (3.0, 5.5), (1.0, 3.0)], 6.0),
        ([(2.0, 2.0), (5.0, 1.0), (False, True)], 0.0),
        ([(NAN, 2), (1, NAN), (-INF, 2), (1, INF), (False, True), (10, 12.5)], 2.5),
    ],
)
def test_merge_intervals(spans, want: float) -> None:
    assert base.merge_intervals(spans) == pytest.approx(want)
    assert base.merge_intervals(p for p in spans) == pytest.approx(want)


def test_timed_stream_events_and_custom_parser() -> None:
    t = base.timed_stream_events
    p = timed_proc([(10.0, {"n": 1}), (10.2, "bad"), (10.3, "[1,2]"), (10.5, {"n": 2})])
    p.stdout = '{"ignored": true}'
    assert list(t(p)) == [(10.0, {"n": 1}), (10.5, {"n": 2})]
    assert list(t(base.ProcessResult('{"x": 1}', "", 0, False, stdout_lines=[]))) == []
    u = base.ProcessResult('{"a": 1}\ntext\n42\n{"b": 2}\n', "", 0, False)
    assert list(t(u)) == [(None, {"a": 1}), (None, {"b": 2})]
    seen: list[str] = []
    got = list(t(u, lambda s: iter([seen.append(s) or {"ok": 1}])))
    assert (got, seen) == ([(None, {"ok": 1})], [u.stdout])
    assert timed_proc([(1.0, {"x": 1})], timed_out=True).returncode == 124
    assert timed_proc([(1.0, "hi")], returncode=2).returncode == 2


@pytest.mark.parametrize(
    ("raw", "want"),
    [(0.75, 0.75), (0, 0.0), (-1.0, None), (NAN, None), (INF, None), (True, None)],
)
def test_agent_report_sanitizes_tool_durations(raw, want) -> None:
    rep = base.AgentReport(read_tool_seconds=lambda: raw)
    turn = rep.tool("bash", {"cmd": "ls"}, "out", duration_seconds=raw)
    assert turn is rep.transcript[0]
    assert (turn.duration_seconds, rep.tool_seconds) == (want, want)
    assert rep.transcript[1].tool_output == "out"


def test_defaults_suppression_forwarding_and_fake(monkeypatch, tmp_path: Path) -> None:
    turn = base.ConversationTurn("tool_use", "[tool: b]", "b", {"x": 1}, "ok")
    assert turn.duration_seconds is None
    assert base.AttemptResult([turn], "d", 0, 1.5).tool_seconds is None
    assert base.AgentReport().tool_seconds is None
    assert base.AgentReport(read_tool_seconds=lambda: 1 / 0).tool_seconds is None
    patch_cli_calls(
        monkeypatch,
        lambda c, **kw: subprocess.CompletedProcess(c, 0, '{"a":1}\n', "w\n"),
    )
    proc = _DummyHarness()._execute(["x"], env={}, cwd=str(tmp_path), timeout=5)
    assert (proc.stdout, proc.stderr) == ('{"a":1}', "w")
    assert (proc.stdout_lines, proc.end_monotonic) == (None, None)
    h = _DummyHarness()
    h.report = base.AgentReport([turn], "ok", read_tool_seconds=lambda: 1.4)
    ctx = run_context(isolated_home=str(tmp_path / "h"), workdir=str(tmp_path))
    assert h.run(ctx).tool_seconds == 1.4


@pytest.mark.parametrize("mode", ["native", "windows_threads"])
def test_execute_live_timing_partial_and_crlf(tmp_path: Path, mode: str) -> None:
    script = (
        "import sys, time; o, e = sys.stdout.buffer, sys.stderr.buffer\n"
        "o.write(b'{\"n\":1}\\r\\n'); o.flush(); e.write(b'e1\\r\\n'); e.flush(); time.sleep(0.15)\n"
        "o.write(b'{\"n\":2}\\n{\"n\":3}'); o.flush(); e.write(b'e2'); e.flush()\n"
    )
    before = time.monotonic()
    proc = _run_py(script, tmp_path, mode=mode)
    after = time.monotonic()
    assert (proc.returncode, proc.timed_out, proc.cancelled) == (0, False, False)
    assert (proc.stdout, proc.stderr) == ('{"n":1}\n{"n":2}\n{"n":3}', "e1\ne2")
    assert proc.end_monotonic is not None
    assert before <= proc.end_monotonic <= after
    events = list(base.timed_stream_events(proc))
    assert [ev for _, ev in events] == [{"n": 1}, {"n": 2}, {"n": 3}]
    ts1, ts2, ts3 = (ts for ts, _ in events)
    assert None not in (ts1, ts2, ts3)
    assert before <= ts1 <= ts2 <= ts3 <= proc.end_monotonic
    assert ts2 - ts1 >= 0.1


@pytest.mark.parametrize("mode", ["native", "windows_threads"])
def test_execute_timeout_partial_lines(tmp_path: Path, mode: str) -> None:
    script = "import sys, time; sys.stdout.write('{\"t\":1}\\npartial'); sys.stdout.flush(); time.sleep(10)"
    before = time.monotonic()
    proc = _run_py(script, tmp_path, timeout=2, mode=mode)
    assert (proc.timed_out, proc.cancelled, proc.returncode) == (True, False, 124)
    assert proc.stdout == '{"t":1}\npartial'
    assert proc.stdout_lines is not None
    assert proc.end_monotonic is not None
    assert [ln for _, ln in proc.stdout_lines] == ['{"t":1}', "partial"]
    assert before <= proc.stdout_lines[0][0] <= proc.end_monotonic
    assert proc.end_monotonic - proc.stdout_lines[0][0] >= 0.2


def test_execute_large_multibyte_utf8_and_post_pipe_close(tmp_path: Path) -> None:
    utf8 = "import json, sys; b = json.dumps({'t': '\\u20ac' * 40_000}, ensure_ascii=False).encode(); sys.stdout.buffer.write(b + b'\\n'); sys.stdout.buffer.flush()"
    p1 = _run_py(utf8, tmp_path)
    evs = list(base.timed_stream_events(p1))
    assert (p1.returncode, len(evs), evs[0][1]) == (0, 1, {"t": "€" * 40_000})
    assert evs[0][0] is not None

    exits = "import os, sys, time; print('{\"d\":1}', flush=True); os.close(1); os.close(2); time.sleep(0.2); sys.exit(7)"
    p2 = _run_py(exits, tmp_path, timeout=5)
    assert (p2.returncode, p2.timed_out, p2.stdout) == (7, False, '{"d":1}')
    assert p2.stdout_lines
    assert p2.end_monotonic is not None
    assert p2.end_monotonic - p2.stdout_lines[0][0] >= 0.1

    hangs = "import os, time; print('before', flush=True); os.close(1); os.close(2); time.sleep(10)"
    p3 = _run_py(hangs, tmp_path, timeout=2)
    assert (p3.timed_out, p3.cancelled, p3.returncode) == (True, False, 124)
    assert p3.stdout == "before"
    assert p3.end_monotonic is not None
    assert [ln for _, ln in p3.stdout_lines or ()] == ["before"]
