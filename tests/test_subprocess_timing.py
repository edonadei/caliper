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
from conftest import patch_cli_calls, run_context

from caliper import cancel
from caliper.harness.base import (
    AgentReport,
    AttemptResult,
    CliHarness,
    ConversationTurn,
    ProcessResult,
    _communicate_windows,
    finite_number,
    merge_intervals,
    timed_stream_events,
    valid_seconds,
)


class _DummyHarness(CliHarness):
    config_home = ".dummy"

    def __init__(
        self,
        cmd: list[str] | None = None,
        report: AgentReport | None = None,
    ) -> None:
        super().__init__()
        self._cmd = cmd or [sys.executable, "-c", "print('ok')"]
        self._report = report

    @property
    def name(self) -> str:
        return "dummy"

    def _command(self, ctx, planted):
        return self._cmd, None, None

    def _read(self, proc: ProcessResult, ctx) -> AgentReport:
        return self._report or AgentReport(final_output=proc.stdout)


# --- finite_number & valid_seconds --------------------------------------------


@pytest.mark.parametrize(
    ("raw", "expected"),
    [
        (0, 0.0),
        (0.0, 0.0),
        (-0.0, -0.0),
        (-3.5, -3.5),
        (3, 3.0),
        (1.25, 1.25),
    ],
)
def test_finite_number_accepts_finite_numbers(raw: object, expected: float) -> None:
    got = finite_number(raw)
    assert got == expected
    assert isinstance(got, float)


@pytest.mark.parametrize(
    "raw",
    [
        True,
        False,
        float("nan"),
        float("inf"),
        float("-inf"),
        None,
        "1.5",
        [1.0],
        {"seconds": 1.0},
    ],
)
def test_finite_number_rejects_bool_and_non_finite_values(raw: object) -> None:
    assert finite_number(raw) is None


# --- valid_seconds ------------------------------------------------------------


@pytest.mark.parametrize(
    ("raw", "expected"),
    [
        (0, 0.0),
        (0.0, 0.0),
        (-0.0, 0.0),
        (3, 3.0),
        (1.25, 1.25),
        (1e-6, 1e-6),
    ],
)
def test_valid_seconds_accepts_non_negative_finite_numbers(
    raw: object, expected: float
) -> None:
    got = valid_seconds(raw)
    assert got == expected
    assert isinstance(got, float)
    assert math.copysign(1.0, got) == 1.0


@pytest.mark.parametrize(
    "raw",
    [
        -0.001,
        -1,
        True,
        False,
        float("nan"),
        float("inf"),
        float("-inf"),
        None,
        "1.5",
        [1.0],
        {"seconds": 1.0},
    ],
)
def test_valid_seconds_rejects_invalid_values(raw: object) -> None:
    assert valid_seconds(raw) is None


# --- merge_intervals ----------------------------------------------------------


@pytest.mark.parametrize(
    ("intervals", "expected"),
    [
        ([], 0.0),
        ([(1.0, 3.5)], 2.5),
        ([(1.0, 2.0), (4.0, 6.5)], 3.5),
        ([(1.0, 4.0), (2.5, 6.0)], 5.0),
        ([(1.0, 8.0), (2.0, 5.0), (3.0, 4.0)], 7.0),
        ([(1.0, 3.0), (3.0, 5.5)], 4.5),
        ([(5.0, 7.0), (1.0, 3.0), (2.0, 6.0)], 6.0),
        ([(1.0, 3.0), (1.0, 3.0)], 2.0),
        ([(2.0, 2.0), (5.0, 1.0)], 0.0),
        (
            [
                (float("nan"), 2.0),
                (1.0, float("nan")),
                (float("-inf"), 2.0),
                (1.0, float("inf")),
                (3.0, 1.0),
                (10.0, 12.5),
            ],
            2.5,
        ),
    ],
)
def test_merge_intervals(intervals: list[tuple[float, float]], expected: float) -> None:
    assert merge_intervals(intervals) == pytest.approx(expected)


def test_merge_intervals_accepts_single_pass_generator() -> None:
    gen = (pair for pair in [(2.0, 5.0), (1.0, 3.0), (6.0, 7.5)])
    assert merge_intervals(gen) == pytest.approx(5.5)


def test_merge_intervals_rejects_bool_endpoints() -> None:
    assert merge_intervals([(False, True)]) == 0.0
    assert merge_intervals([(False, True), (10.0, 12.5)]) == pytest.approx(2.5)


# --- timed_stream_events ------------------------------------------------------


def test_timed_stream_events_uses_stdout_lines_when_present() -> None:
    proc = ProcessResult(
        stdout='{"ignored": true}',
        stderr="",
        returncode=0,
        timed_out=False,
        stdout_lines=[
            (10.0, '{"type": "start", "id": 1}'),
            (10.2, "not json"),
            (10.3, "[1, 2, 3]"),
            (10.5, '{"type": "end", "id": 1}'),
        ],
    )

    assert list(timed_stream_events(proc)) == [
        (10.0, {"type": "start", "id": 1}),
        (10.5, {"type": "end", "id": 1}),
    ]


def test_timed_stream_events_honors_empty_stdout_lines_list() -> None:
    proc = ProcessResult(
        stdout='{"fallback": false}',
        stderr="",
        returncode=0,
        timed_out=False,
        stdout_lines=[],
    )

    assert list(timed_stream_events(proc)) == []


def test_timed_stream_events_falls_back_to_stdout_when_untimed() -> None:
    proc = ProcessResult(
        stdout='{"a": 1}\nplain text\n42\n{"b": 2}\n',
        stderr="",
        returncode=0,
        timed_out=False,
    )

    assert list(timed_stream_events(proc)) == [
        (None, {"a": 1}),
        (None, {"b": 2}),
    ]


# --- ConversationTurn, AttemptResult, AgentReport -----------------------------


def test_dataclass_positional_compatibility_and_defaults() -> None:
    turn = ConversationTurn("tool_use", "[tool: bash]", "bash", {"cmd": "ls"}, "ok")
    assert turn.duration_seconds is None

    result = AttemptResult([turn], "done", 0, 1.5)
    assert result.tool_seconds is None

    proc = ProcessResult("out", "err", 0, False)
    assert proc.stdout_lines is None
    assert proc.end_monotonic is None


def test_agent_report_tool_returns_turn_and_sanitizes_duration() -> None:
    report = AgentReport()

    good = report.tool("bash", {"cmd": "ls"}, "files", duration_seconds=0.75)
    zero = report.tool("read", {"path": "a"}, duration_seconds=0)
    bad_neg = report.tool("write", duration_seconds=-1.0)
    bad_nan = report.tool("edit", duration_seconds=float("nan"))
    bad_bool = report.tool("grep", duration_seconds=True)  # bool is an int subclass
    default = report.tool("glob")

    assert good is report.transcript[0]
    assert good.role == "tool_use"
    assert good.tool_name == "bash"
    assert good.duration_seconds == 0.75
    assert report.transcript[1].role == "tool_result"
    assert report.transcript[1].tool_output == "files"
    assert zero.duration_seconds == 0.0
    assert bad_neg.duration_seconds is None
    assert bad_nan.duration_seconds is None
    assert bad_bool.duration_seconds is None
    assert default.duration_seconds is None


def test_agent_report_tool_seconds_suppresses_errors_and_invalid_values() -> None:
    assert AgentReport().tool_seconds is None
    assert AgentReport(read_tool_seconds=lambda: 2.5).tool_seconds == 2.5
    assert AgentReport(read_tool_seconds=lambda: 0).tool_seconds == 0.0
    assert AgentReport(read_tool_seconds=lambda: -0.5).tool_seconds is None
    assert AgentReport(read_tool_seconds=lambda: float("inf")).tool_seconds is None
    assert AgentReport(read_tool_seconds=lambda: float("nan")).tool_seconds is None
    assert AgentReport(read_tool_seconds=lambda: True).tool_seconds is None

    def boom() -> float:
        raise RuntimeError("broken reader")

    assert AgentReport(read_tool_seconds=boom).tool_seconds is None


def test_cli_harness_run_forwards_report_tool_seconds(
    monkeypatch, tmp_path: Path
) -> None:
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, stdout="ok", stderr=""),
    )
    report = AgentReport(
        transcript=[ConversationTurn("assistant", "ok")],
        final_output="ok",
        read_tool_seconds=lambda: 1.4,
    )
    ctx = run_context(isolated_home=str(tmp_path / "home"), workdir=str(tmp_path))

    result = _DummyHarness(report=report).run(ctx)

    assert result.tool_seconds == 1.4


def test_fake_popen_leaves_stdout_lines_and_end_monotonic_none(
    monkeypatch, tmp_path: Path
) -> None:
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kw: subprocess.CompletedProcess(
            cmd, 0, stdout='{"a": 1}\n', stderr="warn\n"
        ),
    )

    proc = _DummyHarness()._execute(
        ["fake"], env=dict(os.environ), cwd=str(tmp_path), timeout=5
    )

    assert proc.stdout == '{"a": 1}'
    assert proc.stderr == "warn"
    assert proc.stdout_lines is None
    assert proc.end_monotonic is None


# --- Real subprocess live timing via _execute ---------------------------------


def _run_subprocess(
    cmd: list[str], *, cwd: Path, timeout: int, mode: str
) -> ProcessResult:
    if mode == "native":
        return _DummyHarness()._execute(
            cmd, env=dict(os.environ), cwd=str(cwd), timeout=timeout
        )
    assert mode == "windows_threads"
    tag = uuid.uuid4().hex
    with (
        subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            encoding="utf-8",
            text=True,
            env={**os.environ, cancel.PROCESS_TAG: tag},
            cwd=str(cwd),
            start_new_session=True,
        ) as popen,
        cancel.track(popen, process_tag=tag),
    ):
        return _communicate_windows(popen, time.monotonic() + timeout)


@pytest.mark.parametrize("mode", ["native", "windows_threads"])
def test_execute_records_live_line_arrival_timestamps(
    tmp_path: Path, mode: str
) -> None:
    script = (
        "import json, sys, time\n"
        "sys.stdout.buffer.write(json.dumps({'n': 1}).encode() + b'\\r\\n')\n"
        "sys.stdout.buffer.flush()\n"
        "sys.stderr.buffer.write(b'err one\\r\\n')\n"
        "sys.stderr.buffer.flush()\n"
        "time.sleep(0.15)\n"
        "sys.stdout.buffer.write(json.dumps({'n': 2}).encode() + b'\\n')\n"
        "sys.stdout.buffer.flush()\n"
        "sys.stdout.buffer.write(json.dumps({'n': 3}).encode())\n"
        "sys.stdout.buffer.flush()\n"
        "sys.stderr.buffer.write(b'err two')\n"
        "sys.stderr.buffer.flush()\n"
    )
    before = time.monotonic()

    proc = _run_subprocess(
        [sys.executable, "-u", "-c", script],
        cwd=tmp_path,
        timeout=10,
        mode=mode,
    )

    after = time.monotonic()
    assert proc.returncode == 0
    assert proc.timed_out is False
    assert proc.cancelled is False
    assert proc.stdout == '{"n": 1}\n{"n": 2}\n{"n": 3}'
    assert proc.stderr == "err one\nerr two"
    assert proc.stdout_lines is not None
    assert proc.end_monotonic is not None
    assert before <= proc.end_monotonic <= after

    events = list(timed_stream_events(proc))
    assert [ev for _, ev in events] == [{"n": 1}, {"n": 2}, {"n": 3}]
    ts1, ts2, ts3 = (ts for ts, _ in events)
    assert ts1 is not None
    assert ts2 is not None
    assert ts3 is not None
    assert before <= ts1 <= ts2 <= ts3 <= proc.end_monotonic
    assert ts2 - ts1 >= 0.1


@pytest.mark.parametrize("mode", ["native", "windows_threads"])
def test_execute_timeout_preserves_partial_stdout_lines_and_end_monotonic(
    tmp_path: Path, mode: str
) -> None:
    script = (
        "import json, sys, time\n"
        "print(json.dumps({'type': 'tool_start', 'id': 't1'}), flush=True)\n"
        "sys.stdout.write('trailing partial')\n"
        "sys.stdout.flush()\n"
        "time.sleep(10)\n"
    )
    before = time.monotonic()

    proc = _run_subprocess(
        [sys.executable, "-u", "-c", script],
        cwd=tmp_path,
        timeout=2,
        mode=mode,
    )

    assert proc.timed_out is True
    assert proc.cancelled is False
    assert proc.returncode == 124
    assert proc.stdout == '{"type": "tool_start", "id": "t1"}\ntrailing partial'
    assert proc.stdout_lines is not None
    assert proc.end_monotonic is not None
    assert [line for _, line in proc.stdout_lines] == [
        '{"type": "tool_start", "id": "t1"}',
        "trailing partial",
    ]
    ts1 = proc.stdout_lines[0][0]
    assert before <= ts1 <= proc.end_monotonic
    assert proc.end_monotonic - ts1 >= 0.2


def test_execute_reassembles_large_multibyte_utf8_lines_across_chunks(
    tmp_path: Path,
) -> None:
    payload = "€" * 40_000
    script = (
        "import json, sys\n"
        "line = json.dumps({'text': '\\u20ac' * 40_000}, ensure_ascii=False).encode('utf-8')\n"
        "sys.stdout.buffer.write(line + b'\\n')\n"
        "sys.stdout.buffer.flush()\n"
    )

    proc = _DummyHarness()._execute(
        [sys.executable, "-u", "-c", script],
        env=dict(os.environ),
        cwd=str(tmp_path),
        timeout=10,
    )

    assert proc.returncode == 0
    assert proc.stdout_lines is not None
    events = list(timed_stream_events(proc))
    assert len(events) == 1
    assert events[0][0] is not None
    assert events[0][1] == {"text": payload}


def test_execute_waits_for_exit_after_pipes_close(tmp_path: Path) -> None:
    script = (
        "import os, sys, time\n"
        "print('{\"done\": true}', flush=True)\n"
        "os.close(1)\n"
        "os.close(2)\n"
        "time.sleep(0.2)\n"
        "sys.exit(7)\n"
    )

    proc = _DummyHarness()._execute(
        [sys.executable, "-u", "-c", script],
        env=dict(os.environ),
        cwd=str(tmp_path),
        timeout=5,
    )

    assert proc.returncode == 7
    assert proc.timed_out is False
    assert proc.stdout == '{"done": true}'
    assert proc.stdout_lines is not None
    assert proc.end_monotonic is not None
    ts, line = proc.stdout_lines[0]
    assert line == '{"done": true}'
    assert proc.end_monotonic - ts >= 0.1


def test_execute_times_out_if_process_hangs_after_closing_pipes(
    tmp_path: Path,
) -> None:
    script = (
        "import os, time\n"
        "print('before close', flush=True)\n"
        "os.close(1)\n"
        "os.close(2)\n"
        "time.sleep(10)\n"
    )

    proc = _DummyHarness()._execute(
        [sys.executable, "-u", "-c", script],
        env=dict(os.environ),
        cwd=str(tmp_path),
        timeout=2,
    )

    assert proc.timed_out is True
    assert proc.cancelled is False
    assert proc.returncode == 124
    assert proc.stdout == "before close"
    assert proc.stdout_lines is not None
    assert [line for _, line in proc.stdout_lines] == ["before close"]
    assert proc.end_monotonic is not None
