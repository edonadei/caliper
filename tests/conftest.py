"""Shared fakes: the backend and judge doubles, and the CLI-agent boundary.

:class:`ScriptedHarness` and :class:`ScriptedJudge` stand in for a backend and
a judge at the run seam, so a runner test states only the result it is about
(:func:`agent_result`, :func:`failed_result`, :func:`in_turn`).

A real harness reaches the outside world twice, and a test that fakes a CLI wants to
answer both from one function:

* short capability probes (``codex --version``) still go through
  ``subprocess.run``;
* the agent spawn goes through ``subprocess.Popen``, so a run can kill what is
  in flight when it is cancelled (see :mod:`caliper.cancel`).

:func:`patch_cli_calls` routes both at one ``fake_run(cmd, **kwargs)`` that
returns a :class:`subprocess.CompletedProcess`, adapting it to the slice of the
Popen protocol ``CliHarness._execute`` uses. The fake is called with
``subprocess.run``-shaped keywords (``input``, ``timeout``, ``cwd``, ``env``),
not Popen's, so a test can keep asserting on the arguments it cares about
without knowing which of the two calls it is answering.
"""

from __future__ import annotations

import importlib
import json
import os
import subprocess
import threading
from collections.abc import Callable, Iterable
from dataclasses import replace
from pathlib import Path

import pytest

from caliper import cancel
from caliper.backends import BACKENDS
from caliper.harness.base import (
    AttemptResult,
    ConversationTurn,
    HarnessBackend,
    ProcessResult,
    RunContext,
)
from caliper.judge.base import JudgeResult
from caliper.schema.results import AttemptRecord, Outcome, TaskResult


def agent_result(**overrides) -> AttemptResult:
    """A clean attempt: the agent said "done" and exited 0.

    A test overrides only the fields it is about (``exit_code``,
    ``resolved_model``, ``cancelled``, …).
    """
    fields = {
        "transcript": [ConversationTurn(role="assistant", content="done")],
        "final_output": "done",
        "exit_code": 0,
        "duration_seconds": 0.1,
    }
    fields.update(overrides)
    return AttemptResult(**fields)


def failed_result(error: str = "agent failed", **overrides) -> AttemptResult:
    """An attempt whose agent exited nonzero with nothing to judge."""
    fields = {"transcript": [], "final_output": "", "exit_code": 1, "error": error}
    fields.update(overrides)
    return agent_result(**fields)


def in_turn(*results: AttemptResult) -> Callable[[RunContext], AttemptResult]:
    """A :class:`ScriptedHarness` script: each result in order, then the last again."""
    queue = list(results)
    lock = threading.Lock()

    def next_result(ctx: RunContext) -> AttemptResult:
        with lock:
            return replace(queue.pop(0) if len(queue) > 1 else queue[0])

    return next_result


class ScriptedHarness(HarnessBackend):
    """The backend double: answers every attempt from a script, and records it.

    ``script`` is the :class:`AttemptResult` every invocation returns, or a
    function of the :class:`RunContext` for one that depends on it (the attempt
    number, the workdir, a sequence to step through). ``contexts`` holds what
    each invocation was handed, in the order they arrived.
    """

    def __init__(
        self,
        script: AttemptResult | Callable[[RunContext], AttemptResult] | None = None,
        *,
        name: str = "scripted",
        model: str | None = None,
        effort: str | None = None,
        supports_mcp: bool = False,
        mcp_unsupported_hint: str | None = None,
        supports_history: bool = False,
        cli_version: str | None = None,
    ) -> None:
        self.script = script if script is not None else agent_result()
        self._name = name
        self._model = model
        self._effort = effort
        self.supports_mcp = supports_mcp
        self.mcp_unsupported_hint = mcp_unsupported_hint
        self._supports_history = supports_history
        self._cli_version = cli_version
        self.contexts: list[RunContext] = []
        # Attempts run on worker threads (docs/adr/0018).
        self._lock = threading.Lock()

    @property
    def name(self) -> str:
        return self._name

    @property
    def supports_history(self) -> bool:
        return self._supports_history

    @property
    def calls(self) -> int:
        return len(self.contexts)

    @property
    def attempts(self) -> list[int]:
        return [ctx.attempt for ctx in self.contexts]

    def cli_version(self, *, prompt: bool = False) -> str | None:
        return self._cli_version

    def run(self, ctx: RunContext) -> AttemptResult:
        with self._lock:
            self.contexts.append(ctx)
        if callable(self.script):
            return self.script(ctx)
        # A shallow copy: each attempt gets its own result object, though the
        # transcript's turns are shared (nothing downstream mutates them).
        return replace(self.script)


class ScriptedJudge:
    """The judge double: answers every attempt with one verdict, and counts calls."""

    backend = "test"
    model = None
    effort = None
    prompt_version = None

    def __init__(self, result: JudgeResult | None = None) -> None:
        self.result = result or JudgeResult(passed=True)
        self.calls = 0
        self._lock = threading.Lock()

    def cli_version(self) -> str | None:
        return None

    def evaluate(self, task, transcript, workdir, history=None) -> JudgeResult:
        with self._lock:
            self.calls += 1
        return self.result


def task_result(
    *outcomes: Outcome,
    task_id: str = "task-001",
    name: str = "One",
    expected: list[str] | None = None,
) -> TaskResult:
    """A task result built from nothing but its attempt outcomes.

    Which is all a task result needs: it derives every count and metric from the
    attempts it is handed, so a test states the outcomes and nothing else.
    """
    return TaskResult(
        task_id=task_id,
        task_name=name,
        attempts=[
            AttemptRecord(attempt=i, output="", duration_seconds=0.0, outcome=outcome)
            for i, outcome in enumerate(outcomes, start=1)
        ],
        activation_expected=expected,
    )


def run_context(**overrides) -> RunContext:
    """A ``RunContext`` with everything a hook needs already filled in.

    Shared so a test that cares about one field (the isolated home, the extra
    path) says only that field, and so the conformance suite can hand the same
    context to all four adapters.
    """
    fields = {
        "task_id": "task-001",
        "attempt": 1,
        "prompt": "Hello",
        "skill_refs": [],
        "model": None,
        "timeout": 12,
        "isolated_home": "/tmp/caliper-test-home",
        "workdir": "/tmp/caliper-test-home/work",
        "extra_path": [],
    }
    return RunContext(**{**fields, **overrides})


def timed_proc(
    entries: Iterable[tuple[float, dict | str]],
    *,
    returncode: int | None = None,
    timed_out: bool = False,
    end_monotonic: float | None = None,
) -> ProcessResult:
    """A ``ProcessResult`` with recorded line-arrival timestamps."""
    lines = [(ts, json.dumps(ev) if isinstance(ev, dict) else ev) for ts, ev in entries]
    rc = (124 if timed_out else 0) if returncode is None else returncode
    return ProcessResult(
        "\n".join(line for _, line in lines),
        "",
        rc,
        timed_out,
        stdout_lines=lines,
        end_monotonic=end_monotonic,
    )


class _FakePopen:
    """The bits of ``Popen`` that ``CliHarness._execute`` touches.

    ``fake_run`` is deliberately not called until :meth:`communicate`. For a
    file-backed stdin, read the payload the real child would have consumed so
    existing prompt assertions can inspect it. A ``TimeoutExpired`` raised by
    the fake propagates untouched to the harness timeout handler.
    """

    def __init__(
        self, fake_run: Callable[..., subprocess.CompletedProcess], cmd, kwargs: dict
    ) -> None:
        self._fake_run = fake_run
        self._cmd = cmd
        # Popen-only plumbing that has no ``subprocess.run`` counterpart.
        # ``stdin`` is kept: run takes it too, and a backend's choice between
        # DEVNULL and a payload is a fact tests assert on.
        self._kwargs = {
            k: v
            for k, v in kwargs.items()
            if k not in ("stdout", "stderr", "start_new_session")
        }
        self._completed: subprocess.CompletedProcess | None = None
        self.pid = 4242

    def __enter__(self) -> _FakePopen:
        return self

    def __exit__(self, *exc_info: object) -> None:
        return None

    def communicate(self, input=None, timeout=None):
        source = self._kwargs.get("stdin")
        if input is None and hasattr(source, "read"):
            source.seek(0)
            input = source.read().decode("utf-8")
        kwargs = dict(self._kwargs, input=input, timeout=timeout)
        # What ``subprocess.run`` would have been given for the same spawn: the
        # two pipes it sets itself, and whatever text handling the caller asked
        # for (already in the Popen kwargs, hence setdefault).
        kwargs.setdefault("capture_output", True)
        kwargs.setdefault("text", True)
        self._completed = self._fake_run(self._cmd, **kwargs)
        return self._completed.stdout, self._completed.stderr

    def poll(self) -> int | None:
        return None if self._completed is None else self._completed.returncode

    @property
    def returncode(self) -> int | None:
        return self.poll()

    def kill(self) -> None:
        return None


def patch_cli_calls(
    monkeypatch, fake_run: Callable[..., subprocess.CompletedProcess]
) -> None:
    """Answer both the probe (``subprocess.run``) and the spawn (``Popen``)."""
    monkeypatch.setattr("caliper.harness.base.subprocess.run", fake_run)
    monkeypatch.setattr(
        "caliper.harness.base.subprocess.Popen",
        lambda cmd, **kwargs: _FakePopen(fake_run, cmd, kwargs),
    )


def _cli_override_env_vars() -> set[str]:
    """Each backend's CLI-path and config-home variables, as the host may set them."""
    names = set()
    for entry in BACKENDS.values():
        module, _, cls = entry.harness.partition(":")
        harness = getattr(importlib.import_module(module), cls)
        names.update((harness.cli_path_env_var, harness.config_home_env))
    # opencode reads its config and logins from the XDG homes.
    names.update(("XDG_CONFIG_HOME", "XDG_DATA_HOME"))
    return names - {None}


_CLI_OVERRIDE_ENV_VARS = _cli_override_env_vars()


@pytest.fixture(autouse=True)
def _clear_host_cli_overrides(monkeypatch):
    for name in _CLI_OVERRIDE_ENV_VARS:
        monkeypatch.delenv(name, raising=False)


@pytest.fixture(autouse=True)
def _isolate_home(monkeypatch, tmp_path_factory):
    """No test reaches the developer's real home directory on any OS.

    On Windows ``Path.home()`` reads ``USERPROFILE`` when it is set, ignoring
    ``HOME``. Syncing ``USERPROFILE`` whenever a test sets ``HOME`` keeps
    ``monkeypatch.setenv("HOME", ...)`` portable across POSIX and Windows.
    """
    home = str(tmp_path_factory.mktemp("home"))
    monkeypatch.setenv("HOME", home)
    monkeypatch.setenv("USERPROFILE", home)
    monkeypatch.setenv("APPDATA", str(Path(home) / "AppData" / "Roaming"))
    real_setenv = monkeypatch.setenv

    def setenv(name: str, value: str, prepend: str | None = None) -> None:
        real_setenv(name, value, prepend=prepend)
        if os.name == "nt" and name == "HOME":
            real_setenv("USERPROFILE", value)
            real_setenv("APPDATA", str(Path(value) / "AppData" / "Roaming"))

    monkeypatch.setenv = setenv


@pytest.fixture(autouse=True)
def _isolate_local_app_data(monkeypatch, tmp_path_factory):
    """No test reaches the developer's real ``%LOCALAPPDATA%``.

    On Windows a hermes attempt home lives under ``%LOCALAPPDATA%\\hermes``
    (docs/adr/0037), so a test that runs hermes there would otherwise write into
    the developer's own hermes root.
    """
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path_factory.mktemp("localappdata")))


@pytest.fixture(autouse=True)
def _isolate_caliper_config(monkeypatch, tmp_path_factory):
    """No test sees the developer's own ``caliper login chatgpt``.

    Signed in, every codex attempt would run on the plan provider instead of the
    seeded ``auth.json`` the codex tests expect.
    """
    config = tmp_path_factory.mktemp("caliper-config")
    monkeypatch.setattr("caliper.chatgpt.config_home", lambda: config)
    monkeypatch.setattr("caliper.config.config_home", lambda: config)
    for name in (
        "CALIPER_TELEMETRY_PROJECT_TOKEN",
        "CALIPER_TELEMETRY_HOST",
        "DO_NOT_TRACK",
    ):
        monkeypatch.delenv(name, raising=False)
    # Telemetry is opt-out: without this, every CLI test would print the
    # first-run notice and then post real events. tests/test_telemetry.py lifts it.
    monkeypatch.setenv("CALIPER_TELEMETRY_DISABLED", "1")


@pytest.fixture(autouse=True)
def _clear_cancellation():
    """No test leaks a cancelled run into the next one.

    ``caliper.cancel`` is process-global (see its module docstring), and a test
    that cancels a run would otherwise leave every later spawn killed on sight.
    """
    yield
    cancel.reset()


@pytest.fixture
def attempt_workdir(tmp_path):
    """A live attempt workdir whose spec dir is ``tmp_path``."""
    from caliper.workdir import AttemptWorkdir

    with AttemptWorkdir(tmp_path) as workdir:
        yield workdir
