from __future__ import annotations

import contextlib
import json
import os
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
from typing import IO, TYPE_CHECKING, TypeVar

from caliper import cancel
from caliper.harness.refusal import CliRefusal, ConfigSignal, RefusalKind, classify
from caliper.schema.results import EffortSource, TokenUsage
from caliper.schema.spec import McpServer, PlantedTurn
from caliper.skills import SkillRef, frontmatter_name, install_skills
from caliper.workdir import StepCancelled

if TYPE_CHECKING:
    from caliper.harness.cli_config import CliConfig
    from caliper.harness.history import PlantedSession, SessionFormat
    from caliper.harness.user_layer import StagedUserLayer

_POST_KILL_DRAIN_TIMEOUT = 1
_REAL_POPEN = subprocess.Popen
_Fact = TypeVar("_Fact")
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

    @classmethod
    def tool_use(
        cls, name: str | None, args: dict | None = None, content: str | None = None
    ) -> ConversationTurn:
        text = f"[tool: {name}]" if content is None else content
        return cls("tool_use", text, name, args)

    @classmethod
    def tool_result(cls, output: str) -> ConversationTurn:
        return cls("tool_result", output, tool_output=output)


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
        mcp = set(self.mcp_servers or ())
        self.spec_mcp_names = frozenset(self.spec_mcp_names) | mcp


@dataclass
class ProcessResult:
    stdout: str
    stderr: str
    returncode: int
    timed_out: bool
    cancelled: bool = False  # docs/adr/0018

    @property
    def error(self) -> str | None:
        return "timeout" if self.timed_out else (self.stderr or None)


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

    @staticmethod
    def _opt(read: Callable[[], _Fact | None] | None) -> _Fact | None:
        try:
            return read() if read else None
        except Exception:  # noqa: BLE001 - optional provenance must not fail attempt
            return None

    @property
    def usage(self) -> TokenUsage | None:
        return self._opt(self.read_usage)

    @property
    def mcp_servers(self) -> Iterable[str] | None:
        return self._opt(self.read_mcp_servers)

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


def last_assistant(transcript: list[ConversationTurn]) -> str:
    for turn in reversed(transcript):
        if turn.role == "assistant" and turn.content:
            return turn.content
    return ""


def json_dict(raw: str | Path) -> dict | None:
    try:
        text = raw.read_text(encoding="utf-8") if isinstance(raw, Path) else raw
        data = json.loads(text)
    except (OSError, ValueError):
        return None
    return data if isinstance(data, dict) else None


def write_private(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    path.chmod(0o600)


def stream_events(stdout: str) -> Iterator[dict]:
    for line in stdout.splitlines():
        if (event := json_dict(line)) is not None:
            yield event


def _norm(
    part: bytes | bytearray | str | None, drained: bytes | str | None = None
) -> str:
    out = drained or part or ""
    if isinstance(out, (bytes, bytearray)):
        out = out.decode("utf-8", errors="replace")
    return out.replace("\r\n", "\n").replace("\r", "\n").strip()


def _killed_result(interrupted: bool, stdout: str, stderr: str) -> ProcessResult:
    if interrupted:
        return ProcessResult("", "interrupted", -9, False, cancelled=True)
    return ProcessResult(stdout, stderr, 124, True)


def _run_probe(cmd: list[str], *, timeout: int, env: dict[str, str] | None = None):
    with contextlib.suppress(OSError, subprocess.TimeoutExpired):
        return subprocess.run(
            cmd, capture_output=True, text=True, timeout=timeout, env=env
        )
    return None


def _communicate_windows(proc: subprocess.Popen, deadline: float) -> ProcessResult:
    """Chunk-read Windows pipes so CancelSynchronousIo can release stuck readers."""
    stopped = threading.Event()
    bufs = (bytearray(), bytearray())
    readers: list[tuple[threading.Thread, IO[str]]] = []

    def _drain(fd: int, out: bytearray) -> None:
        with contextlib.suppress(OSError):
            while not stopped.is_set() and (chunk := os.read(fd, 8192)):
                out.extend(chunk)

    for stream, buf, label in (
        (proc.stdout, bufs[0], "stdout"),
        (proc.stderr, bufs[1], "stderr"),
    ):
        if stream is not None:
            args, name = (stream.fileno(), buf), f"caliper-agent-{label}"
            reader = threading.Thread(target=_drain, args=args, name=name, daemon=True)
            reader.start()
            readers.append((reader, stream))

    def _join(until: float) -> bool:
        with contextlib.suppress(subprocess.TimeoutExpired):
            proc.wait(timeout=max(0.0, until - time.monotonic()))
            for reader, _ in readers:
                reader.join(timeout=max(0.0, until - time.monotonic()))
            return not any(reader.is_alive() for reader, _ in readers)
        return False

    while True:
        wait = max(0.001, min(0.1, deadline - time.monotonic()))
        if _join(time.monotonic() + wait):
            out, err = _norm(bufs[0]), _norm(bufs[1])
            return ProcessResult(
                out, err, proc.returncode, False, cancel.was_killed(proc)
            )
        interrupted = cancel.requested()
        if not interrupted and time.monotonic() < deadline:
            continue
        cancel.kill(proc)
        if not _join(time.monotonic() + _POST_KILL_DRAIN_TIMEOUT):
            stopped.set()
            for reader, stream in readers:
                if reader.is_alive():
                    cancel.cancel_synchronous_io(reader)
                stream.close()
            for reader, _ in readers:
                reader.join(timeout=1)
        return _killed_result(interrupted, _norm(bufs[0]), _norm(bufs[1]))


def _stage_prompt(text: str, cwd: str | None) -> IO[bytes]:
    staged = None
    try:
        staged = tempfile.TemporaryFile(dir=cwd)  # noqa: SIM115 - caller owns it
        staged.write(text.encode("utf-8"))
        staged.flush()
        staged.seek(0)
        return staged
    except BaseException as exc:
        if staged is not None:
            staged.close()
        if isinstance(exc, OSError) and cwd is not None:
            return _stage_prompt(text, None)
        raise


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

    @property
    def model(self) -> str | None:
        return self._model

    @property
    def effort(self) -> str | None:
        return self._effort

    @property
    def supports_history(self) -> bool:
        return False

    @abstractmethod
    def run(self, ctx: RunContext) -> AttemptResult: ...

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
    user_settings_file: str | None = None
    user_settings_files: tuple[str, ...] = ()
    recursive_user_skills: bool = True
    synced_skill_prefix: str | None = None
    config_home_env: str | None = None  # docs/adr/0038
    config_home: str
    exports_config_home: bool = True
    cli_name: str | None = None
    cli_path_env_var: str | None = None
    cli_unavailable_message: str | None = None
    cli_version_timeout: int = 10
    env_passthrough: tuple[str, ...] = ("LANG", "LC_ALL", "TERM", "TMPDIR")
    _REJECTED_OPTION_MARKERS = (
        "error: unknown option",
        "error: unexpected argument",
        "error: unrecognized arguments",
        "provided but not defined",
    )

    def __init__(self, model: str | None = None, effort: str | None = None) -> None:
        self._model, self._effort = model, effort

    def run(self, ctx: RunContext) -> AttemptResult:
        ctx = replace(ctx, model=ctx.model or self._model)  # docs/adr/0004
        self._ensure_ready(ctx)
        with self._attempt_scope(ctx):
            staged = self.stage_home(ctx)
            planted = None
            if ctx.history and self.session_format is not None:
                home = self.attempt_config_home(ctx)
                planted = self.session_format.plant(ctx, home, self.skills_root(ctx))
            cmd, stdin, cleanup = self._command(ctx, planted)
            env = self._environment(ctx)
            try:
                if ctx.mcp_servers:
                    from caliper.harness.mcp import preflight_stdio_servers

                    preflight_stdio_servers(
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
            transcript, final_output = report.transcript, report.answer
            refusal = None if proc.timed_out else self._refusal(proc, report)
            if refusal and refusal.kind is RefusalKind.CONFIG:
                raise self._configuration_error(refusal.message, refusal)
            parsed = bool(transcript)
            if not parsed and proc.stdout and self.salvages_raw_stdout:
                transcript = [ConversationTurn("assistant", proc.stdout)]
                final_output = proc.stdout
            effort: str | None = None
            effort_source: EffortSource | None = None
            if effort := report.resolved_effort:
                effort_source = "reported"
            elif effort := self._effort:
                effort_source = "named"
            elif ctx.user_customizations and (effort := self.configured_effort(ctx)):
                effort_source = "config"
            return AttemptResult(
                transcript,
                final_output,
                proc.returncode,
                duration,
                error=self._error_field(proc, final_output),
                timed_out=proc.timed_out,
                resolved_model=report.resolved_model or ctx.model,
                effort=effort,
                effort_source=effort_source,
                usage=report.usage,
                cancelled=proc.cancelled,
                salvaged=not parsed,
                refusal=refusal,
                loaded_user_customizations=staged.loaded(report),
                user_skill_paths=staged.plugin_skill_paths,
                user_skill_names=staged.user_skill_names(report),
                builtin_skill_names=staged.builtin(report),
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
                start = time.monotonic()
                env = self._prompt_environment()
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
                cli_text = self._prompt_cli_text(proc, report)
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
                    suffix = f": {cli_text[:200]}" if cli_text else ""
                    fallback = f"{self.name} judge exited {proc.returncode}{suffix}"
                    detail = next(iter(report.cli_errors), fallback)
                    return PromptResult("", resolved, detail, seconds=secs)
                return PromptResult(report.answer, resolved, seconds=secs)
            finally:
                if call.cleanup:
                    call.cleanup()

        calls = invoke_through_throttles(_once, lambda r: r.refusal)
        last = calls[-1]
        if last.refusal is not None and cancel.requested():
            raise StepCancelled("judge")
        spawned = [call.seconds for call in calls if call.seconds is not None]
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
    def session_format(self) -> SessionFormat | None:
        return None

    @property
    def supports_history(self) -> bool:
        return self.session_format is not None

    @property
    def config_signals(self) -> tuple[ConfigSignal, ...]:
        return ()

    def configured_effort(self, ctx: RunContext) -> str | None:
        return None

    def seed_files(self, ctx: RunContext) -> list[Path]:
        return []

    def _attempt_scope(self, ctx: RunContext) -> contextlib.AbstractContextManager:
        return contextlib.nullcontext()

    def _prepare(self, ctx: RunContext) -> None: ...

    def skills_root(self, ctx: RunContext) -> Path:
        return self.attempt_config_home(ctx) / "skills"

    def attempt_config_home(self, ctx: RunContext) -> Path:
        return Path(ctx.isolated_home) / self.config_home

    def user_config_home(self) -> Path:
        return self.selected_config_home() or self._default_config_home()

    def selected_config_home(self) -> Path | None:
        if not self.config_home_env:
            return None
        raw = os.environ.get(self.config_home_env, "").strip()
        return Path(raw).expanduser() if raw else None

    def _default_config_home(self) -> Path:
        return Path.home() / self.config_home

    def user_path(self, isolated: Path, ctx: RunContext) -> Path:
        try:
            rel = isolated.relative_to(self.attempt_config_home(ctx))
            return self.user_config_home() / rel
        except ValueError:
            return Path.home() / isolated.relative_to(ctx.isolated_home)

    def user_skill_sources(self, ctx: RunContext) -> list[Path]:
        return [self.user_path(self.skills_root(ctx), ctx)]

    def stage_plugins(self, ctx: RunContext) -> tuple[list[str], dict[str, str]]:
        return [], {}

    def user_skill_name(self, path: Path) -> str | None:
        return frontmatter_name(path.read_text())

    def bundled_skill_names(self, source: Path) -> set[str]:
        return set()

    @abstractmethod
    def _command(
        self, ctx: RunContext, planted: PlantedSession | None
    ) -> CommandSpec: ...

    @abstractmethod
    def _environment(self, ctx: RunContext) -> dict[str, str]: ...

    @abstractmethod
    def _read(self, proc: ProcessResult, ctx: RunContext) -> AgentReport: ...

    def _recover_timed_out(
        self, proc: ProcessResult, ctx: RunContext, env: dict[str, str]
    ) -> ProcessResult:
        return proc

    def _refusal(
        self, proc: ProcessResult, report: AgentReport, cli_text: str | None = None
    ) -> CliRefusal | None:
        def diag(txt: str) -> str | None:
            if hit := self._diagnose(proc, report, txt):
                return hit
            if proc.returncode == 0:
                return None
            for raw in txt.splitlines():
                if any(m in raw.lower() for m in self._REJECTED_OPTION_MARKERS):
                    var = self.cli_path_env_var
                    alt = f", or set {var} to a newer one" if var else ""
                    return (
                        f"The {self.name} CLI does not accept an option Caliper passed.\n\n"
                        f"Caliper ran {{cli}}, which returned:\n  {raw.strip()}\n\n"
                        f"Update the CLI{alt}, then rerun caliper."
                    )
            return None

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
            parts.extend(
                line for line in proc.stdout.splitlines() if json_dict(line) is None
            )
        return "\n".join(part.strip() for part in parts if part and part.strip())

    def _error_field(self, proc: ProcessResult, final_output: str) -> str | None:
        return proc.error

    def _prompt_command(self, prompt: str, model: str | None) -> PromptCall:
        raise NotImplementedError(f"{self.name} does not implement _prompt_command")

    def _prompt_environment(self) -> dict[str, str]:
        return dict(os.environ)

    def _read_prompt(self, proc: ProcessResult) -> AgentReport:
        answer = proc.stdout.strip() if proc.returncode == 0 else ""
        return AgentReport([ConversationTurn("assistant", answer)] if answer else [])

    def _prompt_cli_text(self, proc: ProcessResult, report: AgentReport) -> str:
        return self._cli_text(proc, report)

    def cli_candidates(self) -> tuple[Path, ...]:
        return ()

    def cli_path(self) -> str | None:
        cfg = os.environ.get(self.cli_path_env_var) if self.cli_path_env_var else None
        if cfg and Path(cfg).exists():
            return cfg
        if self.cli_name and (on_path := shutil.which(self.cli_name)):
            return on_path
        return next((str(p) for p in self.cli_candidates() if p.exists()), None)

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
        if (selected := self.selected_config_home()) and not selected.is_dir():
            raise HarnessConfigurationError(
                f"{self.config_home_env} is set to {selected}, which is not a "
                f"directory.\n\ncaliper reads {self.name}'s login and config from "
                f"there, as {self.name} itself does. Point {self.config_home_env} "
                f"at your {self.name} config home, or unset it to use the default, "
                "then rerun caliper."
            )
        if not (msg := self.cli_unavailable_message):
            return
        if not (cli := self.cli_path()):
            raise HarnessConfigurationError(msg)
        probe = _run_probe([cli, "--version"], timeout=self.cli_version_timeout)
        if not probe or probe.returncode != 0:
            raise HarnessConfigurationError(f"{msg}\n\nCaliper ran {cli}.")

    def _isolated_env(
        self,
        ctx: RunContext,
        *,
        extra: dict[str, str] | None = None,
        path_prefixes: list[str] | None = None,
    ) -> dict[str, str]:
        prefixes = list(dict.fromkeys([*ctx.extra_path, *(path_prefixes or ())]))
        raw_path = os.environ.get("PATH", "").split(os.pathsep)
        rest = [part for part in raw_path if part and part not in prefixes]
        path_val = os.pathsep.join(prefixes + rest)
        env = {"HOME": ctx.isolated_home, "PATH": path_val, **(extra or {})}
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
        env: dict[str, str],
        cwd: str,
        timeout: int,
        stdin: str | None,
    ) -> ProcessResult:
        tag = uuid.uuid4().hex
        prompt_file = None
        try:
            prompt_file = _stage_prompt(stdin, cwd) if stdin is not None else None
            popen = subprocess.Popen(
                cmd,
                stdin=prompt_file or subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                encoding="utf-8",
                text=True,
                env={**env, cancel.PROCESS_TAG: tag},
                cwd=cwd,
                start_new_session=True,
            )
            with popen as proc, cancel.track(proc, process_tag=tag):
                deadline = time.monotonic() + timeout
                if os.name == "nt" and isinstance(proc, _REAL_POPEN):
                    return _communicate_windows(proc, deadline)
                while True:
                    try:
                        wait = max(0.001, min(0.1, deadline - time.monotonic()))
                        out, err = proc.communicate(timeout=wait)
                        out_s, err_s = _norm(out), _norm(err)
                        return ProcessResult(
                            out_s,
                            err_s,
                            proc.returncode,
                            False,
                            cancel.was_killed(proc),
                        )
                    except subprocess.TimeoutExpired as exc:
                        interrupted = cancel.requested()
                        if not interrupted and time.monotonic() < deadline:
                            continue
                        cancel.kill(proc)
                        try:
                            out, err = proc.communicate(
                                timeout=_POST_KILL_DRAIN_TIMEOUT
                            )
                        except subprocess.TimeoutExpired as drain:
                            out, err = drain.stdout, drain.stderr
                            for pipe in (proc.stdout, proc.stderr):
                                if pipe:
                                    pipe.close()
                        out_s, err_s = _norm(exc.stdout, out), _norm(exc.stderr, err)
                        return _killed_result(interrupted, out_s, err_s)
        except OSError as exc:
            return ProcessResult("", f"{self.name} CLI failed: {exc}", 1, False)
        finally:
            if prompt_file:
                prompt_file.close()

    def _capture_output(self, cmd: list[str], *, timeout: int) -> str | None:
        res = _run_probe(cmd, timeout=timeout)
        return (res.stdout.strip() or None) if res and res.returncode == 0 else None

    @staticmethod
    def _passthrough(env: dict[str, str], keys: tuple[str, ...]) -> dict[str, str]:
        env.update((key, os.environ[key]) for key in keys if key in os.environ)
        return env
