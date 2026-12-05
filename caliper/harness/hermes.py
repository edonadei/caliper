from __future__ import annotations

import contextlib
import json
import math
import os
import re
import shutil
import sys
import tempfile
import time
from collections.abc import Generator, Iterable
from dataclasses import replace
from functools import partial
from pathlib import Path

from caliper.backends import mcp_tool_name
from caliper.harness import base, history, refusal
from caliper.harness.base import CliHarness, ConversationTurn, stream_events
from caliper.harness.cli_config import YAML, CliConfig

_ATTEMPT_MARKER = ".caliper-attempt"
_CONN_KEYS = frozenset(
    {"model", "provider", "providers", "custom_providers", "terminal"}
)
# Neutralizes MCP servers when isolated (docs/adr/0005, docs/adr/0028); standalone on Win (0037).
HERMES_CONFIG = CliConfig(
    "config.yaml",
    YAML,
    _CONN_KEYS,
    pinned=lambda: {"gateway": {"standalone": True}} if sys.platform == "win32" else {},
)


def _signal(
    markers: str, head: str, fix: str, *, login: bool = False
) -> refusal.ConfigSignal:
    msg = (
        f"{head}\n\nCaliper reuses `$HERMES_HOME` (else `~/.hermes`) and runs `hermes -z`. "
        f"The hermes CLI returned:\n  {{text}}\n\n{fix}, verify `hermes -z 'Reply OK'` "
        "works in your normal shell, then rerun caliper."
    )
    return refusal.ConfigSignal(markers, msg, login=login)


def user_hermes_home() -> Path:
    """Default hermes home: `%LOCALAPPDATA%\\hermes` on Windows, `~/.hermes` elsewhere."""
    if sys.platform != "win32":
        return Path.home() / ".hermes"
    return base.env_dir("LOCALAPPDATA", "AppData/Local") / "hermes"


class HermesHarness(CliHarness):
    """CLI-subprocess backend for Nous Research's `hermes` agent (docs/adr/0005)."""

    name = "hermes"
    supports_mcp = True
    # Hermes SQLite import drops tool results (docs/adr/0036).
    history_unsupported_hint = (
        "Hermes cannot resume planted turns faithfully: its session import drops "
        "tool calls and output. Use --model claude-code, --model codex, --model pi "
        "or --model opencode, or remove history:."
    )
    cli_config = HERMES_CONFIG
    config_home_env = "HERMES_HOME"
    config_home = ".hermes"
    # Auth only; omit SOUL.md/MEMORY.md to normalize hermes (docs/adr/0005).
    seed_names = ("auth.json", ".env")
    user_settings_files = ("config.yaml",)
    bundled_manifest = ".bundled_manifest"
    stderr_mode = "nonzero"
    cli_name = "hermes"
    cli_path_env_var = "HERMES_CLI_PATH"
    login_args = ("model",)
    cli_unavailable_message = (
        "hermes CLI is not available for the `hermes` backend.\n\n"
        "Install Hermes (`curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash`) "
        "and authenticate (`hermes auth add <provider>` or `hermes model`), or set "
        "`HERMES_CLI_PATH`, then rerun caliper."
    )
    cli_version_timeout = 15
    activation_tool_names = frozenset({"skill_view"})
    config_signals = (
        _signal(
            r"no access token found|nous portal login|relogin|no (?:active|default) model"
            r"|no model selected|no anthropic credentials found",
            "hermes has no usable model/provider configured.",
            "Pick and authenticate a provider with `{login}` (or pass `--model hermes:<model>`)",
            login=True,
        ),
        # Bare "quota" is left to spending-cap handling (docs/adr/0030).
        _signal(
            r"(?:no|missing) api key|no credentials|auth is missing|access_token"
            r"|out of extra usage|(?:insufficient|no) credits",
            "hermes cannot run with the current provider/credential configuration.",
            "Point `config.yaml` at a funded provider",
        ),
        _signal(
            refusal.AUTH_MARKERS,
            "hermes cannot run with the current authentication configuration.",
            "Authenticate via `hermes auth add <provider>` or `{login}`",
            login=True,
        ),
    )
    model_error_on_zero = True
    model_error = (
        r"(?s)\A(?=.*model)(?=.*(?:404|not found|does not exist|unknown model|invalid model)).{1,500}",
        "hermes could not run the requested model.",
        "Check `--model hermes:<provider>/<model>` (`hermes -z 'Reply OK' --model <model>`), "
        "then rerun caliper.",
    )

    @contextlib.contextmanager
    def _attempt_scope(self, ctx: base.RunContext) -> Generator[None, None, None]:
        # On Windows, link .hermes to a profile under the hermes root (docs/adr/0037).
        if sys.platform != "win32":
            yield
            return
        import _winapi

        profiles = user_hermes_home() / "profiles"
        profiles.mkdir(parents=True, exist_ok=True)
        cutoff = time.time() - 86400
        for leftover in profiles.glob("caliper-*"):
            marker = leftover / _ATTEMPT_MARKER
            with contextlib.suppress(OSError):
                if marker.is_file() and leftover.stat().st_mtime < cutoff:
                    _remove_attempt_home(leftover)
        home = Path(tempfile.mkdtemp(prefix="caliper-", dir=profiles))
        link = self.attempt_config_home(ctx)
        try:
            (home / _ATTEMPT_MARKER).write_text("", encoding="utf-8")
            (home / "config.yaml").write_text(
                YAML.dumps(HERMES_CONFIG.pinned()), encoding="utf-8"
            )
            link.parent.mkdir(parents=True, exist_ok=True)
            _winapi.CreateJunction(str(home), str(link))
        except BaseException:
            shutil.rmtree(home, ignore_errors=True)
            raise
        try:
            yield
        finally:
            if (cli := self.cli_path()) and (home / "gateway.lock").exists():
                with contextlib.suppress(Exception):
                    self._execute(
                        [cli, "gateway", "stop"],
                        env=self._environment(ctx),
                        cwd=ctx.workdir,
                        timeout=30,
                        stdin=None,
                    )
            if os.path.lexists(link):
                link.rmdir()
            _remove_attempt_home(home)

    def user_config_home(self) -> Path:
        return self.selected_config_home() or user_hermes_home()

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> base.CommandSpec:
        # Run oneshot to stderr, then export JSONL session to stdout (docs/adr/0013).
        flags = ' --model "$CALIPER_MODEL"' if ctx.model else ""
        flags += ' --reasoning "$CALIPER_EFFORT"' if self._effort else ""
        script = (
            f'"$CALIPER_HERMES" -z "$CALIPER_PROMPT"{flags} --yolo --ignore-rules 1>&2\n'
            'rc=$?\n"$CALIPER_HERMES" sessions export - 2>/dev/null\nexit $rc\n'
        )
        shell = "sh" if sys.platform == "win32" else "/bin/sh"
        return [shell, "-c", script], None, None

    def _environment(self, ctx: base.RunContext) -> dict[str, str]:
        extra = {
            "CALIPER_HERMES": self._cli(),
            "CALIPER_PROMPT": ctx.prompt,
            "HERMES_DISABLE_LAZY_INSTALLS": "1",
        }
        if ctx.model:
            extra["CALIPER_MODEL"] = ctx.model
        if self._effort:
            extra["CALIPER_EFFORT"] = self._effort
        if sys.platform == "win32":
            home = self.attempt_config_home(ctx)
            extra["HERMES_HOME"] = str(Path(os.path.realpath(home)))
            if local := os.environ.get("LOCALAPPDATA"):
                extra["LOCALAPPDATA"] = local
        return self._isolated_env(ctx, extra=extra)

    def _recover_timed_out(
        self, proc: base.ProcessResult, ctx: base.RunContext, env: dict[str, str]
    ) -> base.ProcessResult:
        cmd = [env["CALIPER_HERMES"], "sessions", "export", "-"]
        with contextlib.suppress(OSError, ValueError, KeyError, TypeError):
            exp = self._execute(cmd, env=env, cwd=ctx.workdir, timeout=5, stdin=None)
            if exp.cancelled:
                return replace(proc, cancelled=True)  # docs/adr/0018
            ok = exp.returncode == 0 and not exp.timed_out
            if (
                ok
                and (rec := _load_export(exp.stdout))
                and _read_turns(rec, base.AgentReport())
            ):
                return replace(proc, stdout=exp.stdout)
        return proc

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        flags = self._model_flags(model, "--reasoning")
        cmd = [self._cli(required=True), "-z", prompt, *flags, "--ignore-rules"]
        return base.PromptCall(cmd)

    def _read(self, proc: base.ProcessResult, ctx: base.RunContext) -> base.AgentReport:
        home = self.attempt_config_home(ctx)
        report = base.AgentReport(read_mcp_servers=lambda: HERMES_CONFIG.servers(home))
        if (rec := _load_export(proc.stdout)) is None:
            return report
        _read_turns(rec, report, report.mcp_servers or ())
        cache = ("cache_read_tokens", "cache_write_tokens")
        report.read_usage = partial(base.sum_usage, [rec], cache=cache)
        if isinstance(model := rec.get("model"), str) and model:
            report.resolved_model = model
        with contextlib.suppress(TypeError, ValueError):
            match json.loads(rec.get("model_config") or "{}"):
                case {"reasoning_config": {"effort": str(effort)}} if effort:
                    report.resolved_effort = effort
        return report

    def _cli_text(self, proc: base.ProcessResult, report: base.AgentReport) -> str:
        # Oneshot prints replies to stderr; ignore stderr once a real answer exists.
        answer = base.last_assistant(report.transcript)
        if answer and not answer.lower().startswith("your request was not processed"):
            return ""
        return super()._cli_text(proc, base.AgentReport())


def _load_export(stdout: str) -> dict | None:
    if not (stripped := stdout.strip()):
        return None
    return base.json_dict(stripped) or next(
        (obj for obj in stream_events(stripped) if "messages" in obj), None
    )


def _parse_tool_args(raw: object) -> dict | None:
    if isinstance(raw, dict):
        return raw
    if isinstance(raw, str) and raw.strip():
        parsed = base.json_dict(raw)
        return parsed if parsed is not None else {"raw": raw}
    return None


def _unwrap_tool_call(args: dict | None) -> list[tuple[str, dict | None]]:
    """Expand Hermes' deferred `tool_call` bridge into its inner calls."""
    if not isinstance(args, dict):
        return []
    raw_calls = args.get("calls")
    if raw_calls is None:
        if isinstance(inner := args.get("name"), str) and inner.strip():
            return [(inner.strip(), _parse_tool_args(args.get("arguments")))]
        return []
    if isinstance(raw_calls, str):
        with contextlib.suppress(ValueError):
            raw_calls = json.loads(raw_calls)
    if isinstance(raw_calls, dict):
        raw_calls = [raw_calls]
    if not isinstance(raw_calls, list) or not raw_calls:
        return []
    calls: list[tuple[str, dict | None]] = []
    for entry in raw_calls:
        if not isinstance(entry, dict):
            return []
        inner = entry.get("name")
        if not isinstance(inner, str) or not inner.strip():
            return []
        calls.append((inner.strip(), _parse_tool_args(entry.get("arguments"))))
    return calls


def _mcp_name_prefixes(servers: Iterable[str]) -> list[tuple[str, str]]:
    """Longest-first `(wire_prefix, declared_server)` pairs for sanitized names."""
    ordered = sorted(
        set(servers),
        key=lambda srv: (-len(srv), re.sub(r"[^A-Za-z0-9_]", "_", srv) != srv),
    )
    pairs = [(f"mcp__{re.sub(r'[^A-Za-z0-9_]', '_', srv)}__", srv) for srv in ordered]
    return pairs if any(pfx != f"mcp__{srv}__" for pfx, srv in pairs) else []


def _normalize_mcp_name(name: str, prefixes: list[tuple[str, str]]) -> str:
    for pfx, srv in prefixes:
        if name.startswith(pfx):
            return mcp_tool_name("hermes", srv, name[len(pfx) :])
    return name


def _epoch(msg: dict) -> float | None:
    ts = msg.get("timestamp")
    if isinstance(ts, (int, float)) and not isinstance(ts, bool) and math.isfinite(ts):
        return float(ts)
    return None


def _read_turns(
    record: dict, report: base.AgentReport, servers: Iterable[str] = ()
) -> bool:
    prefixes = _mcp_name_prefixes(servers)
    # Gate on modern incremental persistence; legacy exports batch-flush timestamps.
    timings_available = (
        isinstance(timings := record.get("timings"), dict)
        and timings.get("available") is True
    )
    intervals: list[tuple[float, float]] = []
    seen_tool = False
    round_start: float | None = None
    round_turns: list[ConversationTurn] = []
    round_ends: list[float] = []

    def close_round() -> None:
        nonlocal round_start
        if round_start is not None and round_ends:
            hi = max(round_ends)
            if hi >= round_start:
                span_dur = base.valid_seconds(hi - round_start)
                if span_dur is not None:
                    intervals.append((round_start, hi))
                    if len(round_turns) == 1 and len(round_ends) == 1:
                        round_turns[0].duration_seconds = span_dur
        round_start = None
        round_turns.clear()
        round_ends.clear()

    for msg in record.get("messages", []):
        if not isinstance(msg, dict):
            continue
        role = msg.get("role")
        text = msg["content"] if isinstance(msg.get("content"), str) else ""
        if role == "tool":
            tname = msg.get("tool_name")
            if isinstance(tname, str):
                tname = _normalize_mcp_name(tname, prefixes)
            report.tool_result(text, tname)
            if (
                timings_available
                and round_turns
                and (end_ts := _epoch(msg)) is not None
            ):
                round_ends.append(end_ts)
            continue
        if timings_available:
            close_round()
        if role == "assistant":
            if text.strip():
                report.say(text)
            turns: list[ConversationTurn] = []
            for call in msg.get("tool_calls") or ():
                if not isinstance(call, dict) or not isinstance(
                    fn := call.get("function"), dict
                ):
                    continue
                raw_name = fn.get("name")
                name = raw_name if isinstance(raw_name, str) and raw_name else "tool"
                args = _parse_tool_args(fn.get("arguments"))
                # Unwrap Hermes' deferred `tool_call` bridge (cf. docs/adr/0043).
                unwrapped = _unwrap_tool_call(args) if name == "tool_call" else []
                for tool_name, tool_args in unwrapped or [(name, args)]:
                    turns.append(
                        report.tool(_normalize_mcp_name(tool_name, prefixes), tool_args)
                    )
            if turns:
                seen_tool = True
                if timings_available:
                    round_start = _epoch(msg)
                    round_turns.extend(turns)
        elif role == "user" and text.strip():
            report.transcript.append(ConversationTurn("user", text))
    if timings_available:
        close_round()
        if intervals:
            report.read_tool_seconds = partial(base.merge_intervals, intervals)
        elif not seen_tool and bool(report.transcript):
            report.read_tool_seconds = lambda: 0.0
    return bool(report.transcript)


def _remove_attempt_home(home: Path) -> None:
    """Remove free entries; keep the marker while any file remains locked."""
    for entry in home.iterdir():
        if entry.name == _ATTEMPT_MARKER:
            continue
        if entry.is_dir() and not entry.is_symlink():
            shutil.rmtree(entry, ignore_errors=True)
        else:
            with contextlib.suppress(OSError):
                entry.unlink()
    if [entry.name for entry in home.iterdir()] == [_ATTEMPT_MARKER]:
        with contextlib.suppress(OSError):
            (home / _ATTEMPT_MARKER).unlink()
            home.rmdir()
