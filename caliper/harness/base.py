from __future__ import annotations

import contextlib
import json
import math
import os
import re
import selectors
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from abc import ABC, abstractmethod
from collections.abc import Callable, Iterable, Iterator
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import IO, TYPE_CHECKING

from caliper import cancel
from caliper.harness.refusal import CliRefusal, ConfigSignal, RefusalKind, classify
from caliper.schema.results import EffortSource, TokenUsage
from caliper.schema.spec import McpServer, PlantedTurn
from caliper.skills import SkillRef, install_skills
from caliper.workdir import StepCancelled

if TYPE_CHECKING:
    from caliper.harness.cli_config import CliConfig
    from caliper.harness.history import PlantedSession, SessionFormat
    from caliper.harness.user_layer import StagedUserLayer

_DRAIN_TIMEOUT = 1
_REAL_POPEN = subprocess.Popen
_UNSET = object()
_REJECTED_OPT = re.compile(
    r"error: (?:unknown option|unexpected argument|unrecognized arguments)|provided but not defined",
    re.IGNORECASE,
)
_Env = dict[str, str]
_IoBuf = bytes | bytearray | str | None
CommandSpec = tuple[list[str], str | None, Callable[[], None] | None]


class HarnessConfigurationError(RuntimeError):
    """Raised when local backend configuration prevents running."""


class LoginRequired(HarnessConfigurationError):
    def __init__(self, message: str, *, backend: str, command: list[str] | None):
        super().__init__(message)
        self.backend, self.command = backend, command


@dataclass
class ConversationTurn:
    role: str
    content: str
    tool_name: str | None = None
    tool_input: dict | None = None
    tool_output: str | None = None
    duration_seconds: float | None = None


@dataclass
class AttemptResult:
    transcript: list[ConversationTurn]
    final_output: str
    exit_code: int
    duration_seconds: float
    error: str | None = None
    timed_out: bool = False
    resolved_model: str | None = None
    effort: str | None = None  # docs/adr/0045
    effort_source: EffortSource | None = None
    usage: TokenUsage | None = None
    cancelled: bool = False  # docs/adr/0018
    salvaged: bool = False
    refusal: CliRefusal | None = None  # docs/adr/0030
    loaded_user_customizations: list[str] | None = None  # docs/adr/0028
    user_skill_names: list[str] = field(default_factory=list)
    user_skill_paths: dict[str, str] = field(default_factory=dict)
    builtin_skill_names: list[str] | None = None
    tool_seconds: float | None = None  # docs/adr/0050


@dataclass
class RunContext:
    task_id: str
    attempt: int
    prompt: str
    skill_refs: list[SkillRef]
    model: str | None
    timeout: int
    isolated_home: str
    workdir: str  # docs/adr/0046
    extra_path: list[str]
    forbidden_files: list[str] = field(default_factory=list)
    mcp_servers: dict[str, McpServer] | None = None
    user_customizations: bool = False  # docs/adr/0028
    spec_mcp_names: frozenset[str] = frozenset()
    spec_skill_names: frozenset[str] = frozenset()
    history: list[PlantedTurn] | None = None  # docs/adr/0036

    def __post_init__(self) -> None:
        self.skill_refs = list(self.skill_refs or ())
        self.extra_path = list(self.extra_path or ())
        self.forbidden_files = list(self.forbidden_files or ())
        names = {ref.name for ref in self.skill_refs}
        self.spec_skill_names = frozenset(self.spec_skill_names) | names
        mcps = set(self.mcp_servers or ())
        self.spec_mcp_names = frozenset(self.spec_mcp_names) | mcps


@dataclass
class ProcessResult:
    stdout: str
    stderr: str
    returncode: int
    timed_out: bool
    cancelled: bool = False  # docs/adr/0018
    stdout_lines: list[tuple[float, str]] | None = None
    end_monotonic: float | None = None


@dataclass
class AgentReport:
    transcript: list[ConversationTurn] = field(default_factory=list)
    final_output: str = ""
    cli_errors: list[str] = field(default_factory=list)  # docs/adr/0030
    api_error_status: int | None = None
    resolved_model: str | None = None
    resolved_effort: str | None = None
    exposed_skills: list[str] | None = None
    read_usage: Callable[[], TokenUsage | None] | None = None
    read_mcp_servers: Callable[[], Iterable[str] | None] | None = None
    read_tool_seconds: Callable[[], float | None] | None = None

    def say(self, text: str, *, final: bool = True) -> None:
        self.transcript.append(ConversationTurn("assistant", text))
        if final:
            self.final_output = text

    def tool(
        self,
        name: str | None,
        args: object = None,
        out: object = _UNSET,
        text: str = "",
        *,
        duration_seconds: float | None = None,
    ) -> ConversationTurn:
        inp = args if isinstance(args, dict) else None
        msg = text or f"[tool: {name}]"
        turn = ConversationTurn(
            "tool_use",
            msg,
            name,
            inp,
            duration_seconds=valid_seconds(duration_seconds),
        )
        self.transcript.append(turn)
        if out is not _UNSET:
            self.tool_result(out)
        return turn

    def tool_result(self, output: object, tool_name: str | None = None) -> None:
        out = output if isinstance(output, str) else ""
        self.transcript.append(
            ConversationTurn("tool_result", out, tool_name, tool_output=out)
        )

    @property
    def usage(self) -> TokenUsage | None:
        with contextlib.suppress(Exception):
            return self.read_usage() if self.read_usage else None
        return None

    @property
    def mcp_servers(self) -> Iterable[str] | None:
        with contextlib.suppress(Exception):
            return self.read_mcp_servers() if self.read_mcp_servers else None
        return None

    @property
    def tool_seconds(self) -> float | None:
        with contextlib.suppress(Exception):
            return (
                valid_seconds(self.read_tool_seconds())
                if self.read_tool_seconds
                else None
            )
        return None

    @property
    def answer(self) -> str:
        return self.final_output or last_assistant(self.transcript)


@dataclass
class PromptResult:
    text: str
    resolved_model: str | None = None
    error: str | None = None
    refusal: CliRefusal | None = None  # docs/adr/0030
    seconds: float | None = None


@dataclass
class PromptCall:
    argv: list[str]
    stdin: str | None = None
    read: Callable[[ProcessResult], AgentReport] | None = None
    cleanup: Callable[[], None] | None = None
    cli_errors_only: bool = False


def last_assistant(transcript: list[ConversationTurn]) -> str:
    hits = (t.content for t in reversed(transcript) if t.role == "assistant")
    return next((text for text in hits if text), "")


def json_dict(raw: str | Path) -> dict | None:
    with contextlib.suppress(OSError, ValueError):
        text = raw.read_text("utf-8-sig") if isinstance(raw, Path) else raw
        if isinstance(data := json.loads(text), dict):
            return data
    return None


def write_private(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.{threading.get_ident()}")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(text)
        tmp.replace(path)
    except BaseException:
        with contextlib.suppress(OSError):
            tmp.unlink()
        raise


def finite_number(val: object) -> float | None:
    if (
        isinstance(val, (int, float))
        and not isinstance(val, bool)
        and math.isfinite(val)
    ):
        return float(val)
    return None


def valid_seconds(val: object) -> float | None:
    num = finite_number(val)
    if num is not None and num >= 0:
        return 0.0 if num == 0 else num
    return None


def merge_intervals(intervals: Iterable[tuple[float, float]]) -> float:
    spans: list[tuple[float, float]] = []
    for raw_lo, raw_hi in intervals:
        lo, hi = finite_number(raw_lo), finite_number(raw_hi)
        if lo is not None and hi is not None and hi > lo:
            spans.append((lo, hi))
    spans.sort()
    if not spans:
        return 0.0
    total = 0.0
    cur_lo, cur_hi = spans[0]
    for lo, hi in spans[1:]:
        if lo <= cur_hi:
            cur_hi = max(cur_hi, hi)
        else:
            total += cur_hi - cur_lo
            cur_lo, cur_hi = lo, hi
    return total + (cur_hi - cur_lo)


def stream_events(stdout: str) -> Iterator[dict]:
    return (ev for line in stdout.splitlines() if (ev := json_dict(line)) is not None)


def timed_stream_events(proc: ProcessResult) -> Iterator[tuple[float | None, dict]]:
    if proc.stdout_lines is not None:
        for ts, line in proc.stdout_lines:
            if (ev := json_dict(line)) is not None:
                yield ts, ev
        return
    for ev in stream_events(proc.stdout):
        yield None, ev


def qualified_model(provider: object, model: object) -> str | None:
    if not isinstance(model, str) or not (m := model.strip()):
        return None
    if isinstance(provider, str) and (p := provider.strip()):
        return m if m.startswith(f"{p}/") else f"{p}/{m}"
    return m


def env_dir(var: str, default: str) -> Path:
    raw = os.environ.get(var, "").strip()
    return Path(raw).expanduser() if raw else Path.home() / default


def sum_usage(
    rows: list[dict],
    keys: tuple[str, str | tuple[str, ...]] = ("input_tokens", "output_tokens"),
    cache: tuple[str | None, str | None] = ("cache_read_tokens", None),
    cache_key: str | None = None,
    *,
    subtract_cached: bool = False,
) -> TokenUsage | None:
    def add(seq: list[dict], key: str | None) -> int | None:
        vals = [
            val
            for row in seq
            if key
            and isinstance(val := row.get(key), int)
            and not isinstance(val, bool)
        ]
        return sum(vals) if vals else None

    okeys = (keys[1],) if isinstance(keys[1], str) else keys[1]
    outs = [v for k in okeys if (v := add(rows, k)) is not None]
    cs = (
        [c for r in rows if isinstance(c := r.get(cache_key), dict)]
        if cache_key
        else rows
    )
    inp, out = add(rows, keys[0]), (sum(outs) if outs else None)
    cr, cw = add(cs, cache[0]), add(cs, cache[1])
    if subtract_cached and inp is not None:
        inp -= cr or 0
    if inp is out is cr is cw is None:
        return None
    return TokenUsage(
        input_tokens=inp,
        output_tokens=out,
        cache_read_tokens=cr,
        cache_creation_tokens=cw,
    )


def _norm(val: _IoBuf, alt: _IoBuf = None) -> str:
    out = alt or val or ""
    if isinstance(out, (bytes, bytearray)):
        out = out.decode("utf-8", "replace")
    return out.replace("\r\n", "\n").replace("\r", "\n").strip()


def _run_probe(cmd: list[str], *, timeout: int, env: _Env | None = None):
    with contextlib.suppress(OSError, subprocess.TimeoutExpired):
        return subprocess.run(
            cmd, capture_output=True, text=True, timeout=timeout, env=env
        )
    return None


def _push_lines(
    chunk: bytes,
    pending: bytearray,
    lines: list[tuple[float, str]],
    now: float,
) -> None:
    pending.extend(chunk)
    if b"\n" not in chunk:
        return
    parts = bytes(pending).split(b"\n")
    pending[:] = parts.pop()
    for raw in parts:
        lines.append((now, raw.decode("utf-8", "replace").rstrip("\r")))


def _flush_lines(
    pending: bytearray, lines: list[tuple[float, str]], now: float
) -> None:
    if pending:
        lines.append((now, pending.decode("utf-8", "replace").rstrip("\r")))
        pending.clear()


def _communicate_fake(proc: subprocess.Popen, deadline: float) -> ProcessResult:
    def step(secs: float) -> tuple[bool, _IoBuf, _IoBuf]:
        try:
            return True, *proc.communicate(timeout=secs)
        except subprocess.TimeoutExpired as exc:
            return False, exc.stdout, exc.stderr

    while True:
        done, out, err = step(max(0.001, min(0.1, deadline - time.monotonic())))
        if done:
            killed = cancel.was_killed(proc)
            return ProcessResult(_norm(out), _norm(err), proc.returncode, False, killed)
        interrupted = cancel.requested()
        if not interrupted and time.monotonic() < deadline:
            continue
        cancel.kill(proc)
        drained, dout, derr = step(_DRAIN_TIMEOUT)
        if not drained:
            for pipe in (getattr(proc, "stdout", None), getattr(proc, "stderr", None)):
                if pipe:
                    pipe.close()
        if interrupted:
            return ProcessResult("", "interrupted", -9, False, cancelled=True)
        return ProcessResult(_norm(out, dout), _norm(err, derr), 124, True)


def _communicate_posix(proc: subprocess.Popen, deadline: float) -> ProcessResult:
    out_buf, err_buf, pending = bytearray(), bytearray(), bytearray()
    timed_lines: list[tuple[float, str]] = []
    sel = selectors.DefaultSelector()

    def unregister(fd: int, is_stdout: bool) -> None:
        with contextlib.suppress(KeyError, ValueError):
            sel.unregister(fd)
        if is_stdout:
            _flush_lines(pending, timed_lines, time.monotonic())

    def drain_ready(timeout: float) -> bool:
        events = sel.select(timeout=timeout)
        if not events:
            return False
        for key, _ in events:
            is_stdout = bool(key.data)
            try:
                chunk = os.read(key.fd, 65536)
            except BlockingIOError:
                continue
            except OSError:
                unregister(key.fd, is_stdout)
                continue
            if not chunk:
                unregister(key.fd, is_stdout)
                continue
            if is_stdout:
                now = time.monotonic()
                out_buf.extend(chunk)
                _push_lines(chunk, pending, timed_lines, now)
            else:
                err_buf.extend(chunk)
        return True

    def step(secs: float) -> bool:
        until = time.monotonic() + secs
        while sel.get_map():
            rem = until - time.monotonic()
            if rem <= 0 or not drain_ready(rem):
                return False
        with contextlib.suppress(subprocess.TimeoutExpired):
            proc.wait(timeout=max(0.0, until - time.monotonic()))
            return True
        return False

    try:
        for is_stdout, stream in ((True, proc.stdout), (False, proc.stderr)):
            if stream is not None:
                fd = stream.fileno()
                os.set_blocking(fd, False)
                sel.register(fd, selectors.EVENT_READ, is_stdout)
        while True:
            if step(max(0.001, min(0.1, deadline - time.monotonic()))):
                end = time.monotonic()
                _flush_lines(pending, timed_lines, end)
                killed = cancel.was_killed(proc)
                return ProcessResult(
                    _norm(out_buf),
                    _norm(err_buf),
                    proc.returncode,
                    False,
                    killed,
                    timed_lines,
                    end,
                )
            interrupted = cancel.requested()
            if not interrupted and time.monotonic() < deadline:
                continue
            cancel.kill(proc)
            drained = step(_DRAIN_TIMEOUT)
            if not drained:
                for key in list(sel.get_map().values()):
                    with contextlib.suppress(KeyError, ValueError):
                        sel.unregister(key.fd)
                for pipe in (proc.stdout, proc.stderr):
                    if pipe is not None:
                        pipe.close()
            end = time.monotonic()
            _flush_lines(pending, timed_lines, end)
            if interrupted:
                return ProcessResult(
                    "", "interrupted", -9, False, cancelled=True, end_monotonic=end
                )
            return ProcessResult(
                _norm(out_buf),
                _norm(err_buf),
                124,
                True,
                stdout_lines=timed_lines,
                end_monotonic=end,
            )
    finally:
        sel.close()


def _communicate_windows(proc: subprocess.Popen, deadline: float) -> ProcessResult:
    stopped, lock = threading.Event(), threading.Lock()
    out_buf, err_buf, pending = bytearray(), bytearray(), bytearray()
    timed_lines: list[tuple[float, str]] = []
    readers: list[tuple[threading.Thread, IO[str]]] = []

    def drain(fd: int, buf: bytearray, *, is_stdout: bool) -> None:
        with contextlib.suppress(OSError):
            while not stopped.is_set() and (chunk := os.read(fd, 8192)):
                now = time.monotonic()
                with lock:
                    buf.extend(chunk)
                    if is_stdout:
                        _push_lines(chunk, pending, timed_lines, now)
        if is_stdout:
            now = time.monotonic()
            with lock:
                _flush_lines(pending, timed_lines, now)

    def step(secs: float) -> bool:
        until = time.monotonic() + secs
        with contextlib.suppress(subprocess.TimeoutExpired):
            proc.wait(timeout=max(0.0, until - time.monotonic()))
            for t, _ in readers:
                t.join(timeout=max(0.0, until - time.monotonic()))
            return not any(t.is_alive() for t, _ in readers)
        return False

    def snapshot() -> tuple[str, str, list[tuple[float, str]], float]:
        end = time.monotonic()
        with lock:
            _flush_lines(pending, timed_lines, end)
            return _norm(out_buf), _norm(err_buf), list(timed_lines), end

    for is_stdout, stream, buf in (
        (True, proc.stdout, out_buf),
        (False, proc.stderr, err_buf),
    ):
        if stream is not None:
            t = threading.Thread(
                target=drain,
                args=(stream.fileno(), buf),
                kwargs={"is_stdout": is_stdout},
                daemon=True,
            )
            t.start()
            readers.append((t, stream))
    while True:
        if step(max(0.001, min(0.1, deadline - time.monotonic()))):
            out, err, lines, end = snapshot()
            killed = cancel.was_killed(proc)
            return ProcessResult(out, err, proc.returncode, False, killed, lines, end)
        interrupted = cancel.requested()
        if not interrupted and time.monotonic() < deadline:
            continue
        cancel.kill(proc)
        drained = step(_DRAIN_TIMEOUT)
        if not drained:
            stopped.set()
            for t, s in readers:
                if t.is_alive():
                    cancel.cancel_synchronous_io(t)
                s.close()
            for t, _ in readers:
                t.join(timeout=1)
        out, err, lines, end = snapshot()
        if interrupted:
            return ProcessResult(
                "", "interrupted", -9, False, cancelled=True, end_monotonic=end
            )
        return ProcessResult(out, err, 124, True, stdout_lines=lines, end_monotonic=end)


def _communicate(proc: subprocess.Popen, deadline: float) -> ProcessResult:
    """Wait with timeout/cancel, recording live stdout line timestamps."""
    if not isinstance(proc, _REAL_POPEN):
        return _communicate_fake(proc, deadline)
    if os.name == "nt":
        return _communicate_windows(proc, deadline)
    return _communicate_posix(proc, deadline)


class HarnessBackend(ABC):
    """Narrow seam depended on by runner and judge (docs/adr/0003)."""

    _model: str | None = None
    _effort: str | None = None
    supports_mcp: bool = False
    speaks_modern_mcp: bool = False  # docs/adr/0035
    mcp_unsupported_hint: str | None = None
    history_unsupported_hint: str | None = None
    activation_tool_names: frozenset[str] = frozenset()  # docs/adr/0014

    @property
    @abstractmethod
    def name(self) -> str: ...
    @abstractmethod
    def run(self, ctx: RunContext) -> AttemptResult: ...

    @property
    def model(self) -> str | None:
        return self._model

    @property
    def effort(self) -> str | None:
        return self._effort

    @property
    def supports_history(self) -> bool:
        return False

    def run_prompt(
        self, prompt: str, *, model: str | None = None, cwd: str, timeout: int = 60
    ) -> PromptResult:
        msg = f"backend {self.name!r} cannot run a bare prompt"
        return PromptResult("", model, msg)

    def login_command(self) -> list[str] | None:
        return None

    def cli_version(self, *, prompt: bool = False) -> str | None:
        return None

    def prompt_cli_missing(self) -> bool:
        return False


class CliHarness(HarnessBackend):
    """Template-method base owning the CLI-agent lifecycle (docs/adr/0020)."""

    salvages_raw_stdout: bool = True
    cli_config: CliConfig | None = None
    user_rules: tuple[str, ...] = ()
    user_settings_files: tuple[str, ...] = ()
    recursive_user_skills: bool = True
    skill_name_from_dir: bool = False
    bundled_manifest: str | None = None
    skills_subdir: str = "skills"
    extra_skill_dirs: tuple[str, ...] = ()
    seed_names: tuple[str, ...] = ()
    synced_skill_prefix: str | None = None
    config_home_env: str | None = None  # docs/adr/0038
    config_home: str
    exports_config_home: bool = True
    cli_name: str | None = None
    cli_path_env_var: str | None = None
    cli_unavailable_message: str | None = None
    cli_version_timeout: int = 10
    env_passthrough: tuple[str, ...] = ("LANG", "LC_ALL", "TERM", "TMPDIR")
    env_extra: tuple[tuple[str, str], ...] = ()
    login_args: tuple[str, ...] = ()
    model_error: tuple[str, str, str] | None = None
    model_error_on_zero: bool = False
    effort_setting: tuple[str, str] | None = None
    stderr_mode: str = "always"
    session_format: SessionFormat | None = None
    config_signals: tuple[ConfigSignal, ...] = ()

    def __init__(self, model: str | None = None, effort: str | None = None) -> None:
        self._model, self._effort = model, effort

    def run(self, ctx: RunContext) -> AttemptResult:
        ctx = replace(ctx, model=ctx.model or self._model)  # docs/adr/0004
        self._ensure_ready(ctx)
        with self._attempt_scope(ctx):
            staged = self.stage_home(ctx)
            home, fmt = self.attempt_config_home(ctx), self.session_format
            planted = None
            if ctx.history and fmt:
                planted = fmt.plant(ctx, home, self.skills_root(ctx))
            cmd, stdin, cleanup = self._command(ctx, planted)
            env = self._environment(ctx)
            try:
                if ctx.mcp_servers:
                    from caliper.harness import mcp

                    mcp.preflight_stdio_servers(
                        ctx.mcp_servers,
                        env=env,
                        cwd=ctx.workdir,
                        timeout=ctx.timeout,
                        speaks_modern=self.speaks_modern_mcp,
                    )
                start = time.monotonic()
                proc = self._execute(
                    cmd, env=env, cwd=ctx.workdir, timeout=ctx.timeout, stdin=stdin
                )
            finally:
                if cleanup:
                    cleanup()
            duration = time.monotonic() - start
            if proc.timed_out:
                proc = self._recover_timed_out(proc, ctx, env)
            report = self._read(proc, ctx)
            refusal = None if proc.timed_out else self._refusal(proc, report)
            if refusal and refusal.kind is RefusalKind.CONFIG:
                raise self._configuration_error(refusal.message, refusal)
            parsed = bool(report.transcript)
            if not parsed and proc.stdout and self.salvages_raw_stdout:
                report.say(proc.stdout)
            effort = report.resolved_effort or self._effort
            src: EffortSource | None = "reported" if report.resolved_effort else None
            if not src and self._effort:
                src = "named"
            if not effort and ctx.user_customizations and self.effort_setting:
                cfg = json_dict(home / self.effort_setting[0]) or {}
                if isinstance(val := cfg.get(self.effort_setting[1]), str) and val:
                    effort, src = val, "config"
            err = "timeout" if proc.timed_out else (proc.stderr or None)
            if not proc.timed_out and self.stderr_mode != "always":
                ok = self.stderr_mode == "nonzero" or not report.answer
                err = (proc.stderr or None) if proc.returncode and ok else None
            return AttemptResult(
                report.transcript,
                report.answer,
                proc.returncode,
                duration,
                error=err,
                timed_out=proc.timed_out,
                resolved_model=report.resolved_model or ctx.model,
                effort=effort,
                effort_source=src,
                usage=report.usage,
                cancelled=proc.cancelled,
                salvaged=not parsed,
                refusal=refusal,
                loaded_user_customizations=staged.loaded(report),
                user_skill_paths=staged.plugin_skill_paths,
                user_skill_names=staged.user_skill_names(report),
                builtin_skill_names=staged.builtin(report),
                tool_seconds=report.tool_seconds,
            )

    def run_prompt(
        self, prompt: str, *, model: str | None = None, cwd: str, timeout: int = 60
    ) -> PromptResult:
        """Run one bare prompt in the caller's environment (docs/adr/0019, 0030)."""
        from caliper.retry import invoke_through_throttles

        req = model or self._model

        def _once() -> PromptResult:
            try:
                call = self._prompt_command(prompt, req)
            except HarnessConfigurationError as exc:
                return PromptResult("", req, str(exc))
            try:
                start, env = time.monotonic(), self._prompt_environment()
                proc = self._execute(
                    call.argv, env=env, cwd=cwd, timeout=timeout, stdin=call.stdin
                )
                secs = time.monotonic() - start
                if proc.timed_out:
                    err = f"{self.name} prompt call timed out after {timeout}s"
                    return PromptResult("", req, err, seconds=secs)
                if proc.cancelled:
                    raise StepCancelled("judge")
                report = (call.read or self._read_prompt)(proc)
                cli_text = self._cli_text(proc, report)
                if call.cli_errors_only:
                    cli_text = "\n".join(report.cli_errors)
                resolved = report.resolved_model or req
                if refusal := self._refusal(proc, report, cli_text):
                    if refusal.kind is RefusalKind.CONFIG:
                        advice = refusal.message.replace("`--model ", "`--judge-model ")
                        msg = f"The {self.name} judge cannot run.\n\n{advice}"
                        raise self._configuration_error(msg, refusal, prompt=True)
                    err = refusal.message
                    if refusal.kind is RefusalKind.THROTTLE:
                        err = f"The {self.name} judge was rate limited: {err}"
                    return PromptResult("", resolved, err, refusal, secs)
                if proc.returncode != 0:
                    sfx = f": {cli_text[:200]}" if cli_text else ""
                    fb = f"{self.name} judge exited {proc.returncode}{sfx}"
                    err = next(iter(report.cli_errors), fb)
                    return PromptResult("", resolved, err, seconds=secs)
                return PromptResult(report.answer, resolved, seconds=secs)
            finally:
                if call.cleanup:
                    call.cleanup()

        calls = invoke_through_throttles(_once, lambda r: r.refusal)
        last = calls[-1]
        if last.refusal is not None and cancel.requested():
            raise StepCancelled("judge")
        spawned = [c.seconds for c in calls if c.seconds is not None]
        return replace(last, seconds=sum(spawned) if spawned else None)

    def stage_home(self, ctx: RunContext) -> StagedUserLayer:
        home = self.attempt_config_home(ctx)
        home.mkdir(parents=True, exist_ok=True)
        for dst in self.seed_files(ctx):
            if (src := self.user_path(dst, ctx)).exists():
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src, dst)
        if self.cli_config is not None:
            real = self.user_path(home / self.cli_config.path, ctx)
            self.cli_config.write(ctx, home, backend=self.name, real=real)
        self._prepare(ctx)
        from caliper.harness import user_layer

        staged = user_layer.stage(self, ctx)
        if ctx.skill_refs:  # docs/adr/0013
            install_skills(ctx.skill_refs, self.skills_root(ctx), ctx.forbidden_files)
        return staged

    @property
    def supports_history(self) -> bool:
        return self.session_format is not None

    def seed_files(self, ctx: RunContext) -> list[Path]:
        return [self.attempt_config_home(ctx) / n for n in self.seed_names]

    def _attempt_scope(self, ctx: RunContext) -> contextlib.AbstractContextManager:
        return contextlib.nullcontext()

    def _prepare(self, ctx: RunContext) -> None: ...

    def skills_root(self, ctx: RunContext) -> Path:
        return self.attempt_config_home(ctx) / self.skills_subdir

    def attempt_config_home(self, ctx: RunContext) -> Path:
        return Path(ctx.isolated_home) / self.config_home

    def user_config_home(self) -> Path:
        return self.selected_config_home() or Path.home() / self.config_home

    def selected_config_home(self) -> Path | None:
        raw = os.environ.get(self.config_home_env or "", "").strip()
        return Path(raw).expanduser() if raw else None

    def user_path(self, isolated: Path, ctx: RunContext) -> Path:
        home = self.attempt_config_home(ctx)
        with contextlib.suppress(ValueError):
            return self.user_config_home() / isolated.relative_to(home)
        return Path.home() / isolated.relative_to(ctx.isolated_home)

    def user_skill_sources(self, ctx: RunContext) -> list[Path]:
        root = self.user_path(self.skills_root(ctx), ctx)
        return [root, *(self.user_config_home() / d for d in self.extra_skill_dirs)]

    def stage_plugins(self, ctx: RunContext) -> tuple[list[str], dict[str, str]]:
        return [], {}

    @abstractmethod
    def _command(
        self, ctx: RunContext, planted: PlantedSession | None
    ) -> CommandSpec: ...
    @abstractmethod
    def _read(self, proc: ProcessResult, ctx: RunContext) -> AgentReport: ...

    def _environment(self, ctx: RunContext) -> _Env:
        return self._isolated_env(ctx)

    def _path_prefixes(self) -> list[str]:
        return []

    def _recover_timed_out(
        self, proc: ProcessResult, ctx: RunContext, env: _Env
    ) -> ProcessResult:
        return proc

    def _model_flags(self, model: str | None, flag: str = "--effort") -> list[str]:
        out = ["--model", model] if model else []
        return [*out, flag, self._effort] if self._effort else out

    def _cli_error(self, head: str, detail: str, hint: str) -> str:
        return f"{head}\n\nCaliper ran {{cli}}, which returned:\n  {detail.strip()}\n\n{hint}"

    def _refusal(
        self, proc: ProcessResult, report: AgentReport, cli_text: str | None = None
    ) -> CliRefusal | None:
        def diag(txt: str) -> str | None:
            if hit := self._diagnose(proc, report, txt):
                return hit
            if self.model_error and (proc.returncode != 0 or self.model_error_on_zero):
                pat, head, hint = self.model_error
                if match := re.search(pat, txt, re.IGNORECASE | re.MULTILINE):
                    return self._cli_error(head, match[0], hint)
            if proc.returncode == 0:
                return None
            bad = next(
                (ln for ln in txt.splitlines() if _REJECTED_OPT.search(ln)), None
            )
            if not bad:
                return None
            var = self.cli_path_env_var
            alt = f", or set {var} to a newer one" if var else ""
            head = f"The {self.name} CLI does not accept an option Caliper passed."
            return self._cli_error(
                head, bad, f"Update the CLI{alt}, then rerun caliper."
            )

        text = self._cli_text(proc, report) if cli_text is None else cli_text
        return classify(text, self.config_signals, diagnose=diag)

    def _configuration_error(
        self, message: str, refusal: CliRefusal, *, prompt: bool = False
    ) -> HarnessConfigurationError:
        if "{cli}" in message:
            cli = self.spawned_cli(prompt=prompt)
            ver = self.cli_version(prompt=prompt) if cli else None
            label = f"{cli} ({ver})" if cli and ver else (cli or f"the {self.name} CLI")
            message = message.replace("{cli}", label)
        if not refusal.login:
            return HarnessConfigurationError(message)
        cmd = self.login_command()
        if cmd is not None:
            message = message.replace("{login}", shlex.join(cmd))
        return LoginRequired(message, backend=self.name, command=cmd)

    def _diagnose(
        self, proc: ProcessResult, report: AgentReport, cli_text: str
    ) -> str | None:
        return None

    def _cli_text(self, proc: ProcessResult, report: AgentReport) -> str:
        parts = list(report.cli_errors)
        if proc.returncode != 0 or not last_assistant(report.transcript):
            parts.append(proc.stderr)
        if not report.transcript:
            parts.extend(ln for ln in proc.stdout.splitlines() if json_dict(ln) is None)
        return "\n".join(part.strip() for part in parts if part and part.strip())

    def _prompt_command(self, prompt: str, model: str | None) -> PromptCall:
        raise NotImplementedError(f"{self.name} does not implement _prompt_command")

    def _prompt_environment(self) -> _Env:
        return {**os.environ, **dict(self.env_extra)}

    def _read_prompt(self, proc: ProcessResult) -> AgentReport:
        answer = proc.stdout.strip() if proc.returncode == 0 else ""
        return AgentReport([ConversationTurn("assistant", answer)] if answer else [])

    def login_command(self) -> list[str] | None:
        if not self.login_args:
            return None
        return [self.spawned_cli() or self.cli_name or self.name, *self.login_args]

    def cli_candidates(self) -> tuple[Path, ...]:
        return ()

    def cli_path(self) -> str | None:
        cfg = os.environ.get(self.cli_path_env_var) if self.cli_path_env_var else None
        if cfg and Path(cfg).exists():
            return cfg
        if self.cli_name and (on_path := shutil.which(self.cli_name)):
            return on_path
        return next((str(p) for p in self.cli_candidates() if p.exists()), None)

    def _cli(self, *, required: bool = False) -> str:
        if (cli := self.cli_path()) or not required:
            return cli or self.cli_name or self.name
        raise HarnessConfigurationError(f"{self.cli_name or self.name} CLI not found")

    def spawned_cli(self, *, prompt: bool = False) -> str | None:
        if (path := self._spawn_path(prompt=prompt)) is not None and self.cli_name:
            return shutil.which(self.cli_name, path=path)
        return self.cli_path()

    def _spawn_path(self, *, prompt: bool = False) -> str | None:
        return None

    def cli_version(self, *, prompt: bool = False) -> str | None:
        if not (cli := self.spawned_cli(prompt=prompt)):
            return None
        path = self._spawn_path(prompt=prompt)
        env = None if path is None else {**os.environ, "PATH": path}
        res = _run_probe([cli, "--version"], timeout=self.cli_version_timeout, env=env)
        text = (res.stdout or res.stderr).strip() if res and res.returncode == 0 else ""
        return text.splitlines()[0] if text else None

    def prompt_cli_missing(self) -> bool:
        return self.cli_name is not None and self.spawned_cli(prompt=True) is None

    def _ensure_ready(self, ctx: RunContext) -> None:
        if (sel := self.selected_config_home()) and not sel.is_dir():
            var = self.config_home_env
            raise HarnessConfigurationError(
                f"{var} is set to {sel}, which is not a directory.\n\n"
                f"caliper reads {self.name}'s login and config from there, as {self.name} "
                f"itself does. Point {var} at your {self.name} config home, or unset it "
                "to use the default, then rerun caliper."
            )
        if not (msg := self.cli_unavailable_message):
            return
        if not (cli := self.cli_path()):
            raise HarnessConfigurationError(msg)
        probe = _run_probe([cli, "--version"], timeout=self.cli_version_timeout)
        if not probe or probe.returncode != 0:
            raise HarnessConfigurationError(f"{msg}\n\nCaliper ran {cli}.")

    def _isolated_env(self, ctx: RunContext, *, extra: _Env | None = None) -> _Env:
        pfx = list(dict.fromkeys([*ctx.extra_path, *self._path_prefixes()]))
        raw = os.environ.get("PATH", "").split(os.pathsep)
        rest = [p for p in raw if p and p not in pfx]
        env = {"HOME": ctx.isolated_home, "PATH": os.pathsep.join(pfx + rest)}
        env.update(self.env_extra)
        if extra:
            env.update(extra)
        if self.config_home_env and self.exports_config_home:
            env.setdefault(self.config_home_env, str(self.attempt_config_home(ctx)))
        if sys.platform == "win32":  # #112
            env.setdefault("USERPROFILE", ctx.isolated_home)
            self._passthrough(env, ("SystemRoot",))
        return self._passthrough(env, self.env_passthrough)

    def _execute(
        self,
        cmd: list[str],
        *,
        env: _Env,
        cwd: str,
        timeout: int,
        stdin: str | None = None,
    ) -> ProcessResult:
        tag = uuid.uuid4().hex
        try:
            with contextlib.ExitStack() as stack:
                stdin_io: IO[bytes] | int = subprocess.DEVNULL
                if stdin is not None:
                    for tmp_dir in (cwd, None):
                        try:
                            pf = stack.enter_context(
                                tempfile.TemporaryFile(dir=tmp_dir)
                            )
                            pf.write(stdin.encode("utf-8"))
                            pf.flush()
                            pf.seek(0)
                            stdin_io = pf
                            break
                        except OSError:
                            if tmp_dir is None:
                                raise
                pipe = subprocess.PIPE
                proc = stack.enter_context(
                    subprocess.Popen(
                        cmd,
                        stdin=stdin_io,
                        stdout=pipe,
                        stderr=pipe,
                        encoding="utf-8",
                        text=True,
                        env={**env, cancel.PROCESS_TAG: tag},
                        cwd=cwd,
                        start_new_session=True,
                    )
                )
                stack.enter_context(cancel.track(proc, process_tag=tag))
                return _communicate(proc, time.monotonic() + timeout)
        except OSError as exc:
            return ProcessResult("", f"{self.name} CLI failed: {exc}", 1, False)

    def _capture_output(self, cmd: list[str], *, timeout: int) -> str | None:
        res = _run_probe(cmd, timeout=timeout)
        return (res.stdout.strip() or None) if res and res.returncode == 0 else None

    @staticmethod
    def _passthrough(env: _Env, keys: tuple[str, ...]) -> _Env:
        env.update((key, os.environ[key]) for key in keys if key in os.environ)
        return env
