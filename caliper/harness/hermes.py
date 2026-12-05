from __future__ import annotations

import contextlib
import json
import os
import re
import shutil
import sys
import tempfile
import time
from collections.abc import Generator
from dataclasses import replace
from pathlib import Path

from caliper.harness import base, history, refusal
from caliper.harness.base import CliHarness, ConversationTurn, stream_events
from caliper.harness.cli_config import YAML, CliConfig
from caliper.schema.results import TokenUsage

_ATTEMPT_MARKER = ".caliper-attempt"


def _pinned_config() -> dict:
    # Standalone Windows profile keeps gateways isolated per attempt (docs/adr/0037).
    return {"gateway": {"standalone": True}} if sys.platform == "win32" else {}


# Neutralizes MCP servers when isolated (docs/adr/0005, docs/adr/0028).
HERMES_CONFIG = CliConfig(
    path="config.yaml",
    codec=YAML,
    connection_keys=frozenset(
        {"model", "provider", "providers", "custom_providers", "terminal"}
    ),
    pinned=_pinned_config,
)


def _signal(
    markers: tuple[str, ...], head: str, fix: str, *, login: bool = False
) -> refusal.ConfigSignal:
    return refusal.ConfigSignal(
        markers,
        f"{head}\n\nCaliper reuses `$HERMES_HOME` (else `~/.hermes`) and runs `hermes -z`. "
        f"The hermes CLI returned:\n  {{text}}\n\n{fix}, verify `hermes -z 'Reply OK'` "
        "works in your normal shell, then rerun caliper.",
        login=login,
    )


def user_hermes_home() -> Path:
    """Default hermes home: `%LOCALAPPDATA%\\hermes` on Windows, `~/.hermes` elsewhere."""
    if sys.platform != "win32":
        return Path.home() / ".hermes"
    local = os.environ.get("LOCALAPPDATA", "").strip()
    return (Path(local) if local else Path.home() / "AppData/Local") / "hermes"


class HermesHarness(CliHarness):
    """CLI-subprocess backend for Nous Research's `hermes` agent (docs/adr/0005)."""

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
    user_settings_file = "config.yaml"
    cli_name = "hermes"
    cli_path_env_var = "HERMES_CLI_PATH"
    cli_unavailable_message = (
        "hermes CLI is not available for the `hermes` backend.\n\n"
        "Install Hermes (`curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash`) "
        "and authenticate (`hermes auth add <provider>` or `hermes model`), or set "
        "`HERMES_CLI_PATH`, then rerun caliper."
    )
    cli_version_timeout = 15
    activation_tool_names = frozenset({"skill_view"})

    def __init__(self, model: str | None = None, effort: str | None = None) -> None:
        self._model = model
        self._effort = effort

    @property
    def name(self) -> str:
        return "hermes"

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
        attempt_home = Path(tempfile.mkdtemp(prefix="caliper-", dir=profiles))
        link = self.attempt_config_home(ctx)
        try:
            (attempt_home / _ATTEMPT_MARKER).write_text("")
            (attempt_home / "config.yaml").write_text(YAML.dumps(_pinned_config()))
            link.parent.mkdir(parents=True, exist_ok=True)
            _winapi.CreateJunction(str(attempt_home), str(link))
        except BaseException:
            shutil.rmtree(attempt_home, ignore_errors=True)
            raise
        try:
            yield
        finally:
            if (cli := self.cli_path()) and (attempt_home / "gateway.lock").exists():
                env = self._environment(ctx)
                with contextlib.suppress(Exception):
                    self._execute(
                        [cli, "gateway", "stop"],
                        env=env,
                        cwd=ctx.workdir,
                        timeout=30,
                        stdin=None,
                    )
            if os.path.lexists(link):
                link.rmdir()
            _remove_attempt_home(attempt_home)

    def seed_files(self, ctx: base.RunContext) -> list[Path]:
        # Auth only; omit SOUL.md/MEMORY.md to normalize hermes (docs/adr/0005).
        home = self.attempt_config_home(ctx)
        return [home / "auth.json", home / ".env"]

    def _default_config_home(self) -> Path:
        return user_hermes_home()

    def bundled_skill_names(self, source: Path) -> set[str]:
        manifest = source / ".bundled_manifest"
        if not manifest.is_file():
            return set()
        lines = manifest.read_text().splitlines()
        return {line.split(":", 1)[0].strip() for line in lines if line.strip()}

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> tuple[list[str], str | None, None]:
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
            "CALIPER_HERMES": self.cli_path() or "hermes",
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
            exported = self._execute(
                cmd, env=env, cwd=ctx.workdir, timeout=5, stdin=None
            )
            if exported.cancelled:
                return replace(proc, cancelled=True)  # docs/adr/0018
            if (
                exported.returncode == 0
                and not exported.timed_out
                and (record := _load_export(exported.stdout))
                and _turns(record)[0]
            ):
                return replace(proc, stdout=exported.stdout)
        return proc

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        if not (hermes := self.cli_path()):
            raise base.HarnessConfigurationError("hermes CLI not found")
        cmd = [hermes, "-z"]
        if self._effort:
            cmd += ["--reasoning", self._effort]
        if model:
            cmd += ["--model", model]
        return base.PromptCall([*cmd, prompt, "--ignore-rules"])

    def _read(self, proc: base.ProcessResult, ctx: base.RunContext) -> base.AgentReport:
        home = self.attempt_config_home(ctx)
        report = base.AgentReport(read_mcp_servers=lambda: HERMES_CONFIG.servers(home))
        if (record := _load_export(proc.stdout)) is None:
            return report
        report.transcript, report.final_output = _turns(record)
        vals = {
            "input_tokens": record.get("input_tokens"),
            "output_tokens": record.get("output_tokens"),
            "cache_read_tokens": record.get("cache_read_tokens"),
            "cache_creation_tokens": record.get("cache_write_tokens"),
        }
        if any(val is not None for val in vals.values()):
            report.read_usage = lambda: TokenUsage(**vals)
        if isinstance(model := record.get("model"), str) and model:
            report.resolved_model = model
        with contextlib.suppress(TypeError, ValueError):
            match json.loads(record.get("model_config") or "{}"):
                case {"reasoning_config": {"effort": str(effort)}} if effort:
                    report.resolved_effort = effort
        return report

    def _error_field(self, proc: base.ProcessResult, final_output: str) -> str | None:
        if proc.timed_out:
            return "timeout"
        return (proc.stderr or None) if proc.returncode != 0 else None

    config_signals = (
        _signal(
            (
                "no access token found",
                "nous portal login",
                "relogin",
                "no active model",
                "no model selected",
                "no default model",
                "no anthropic credentials found",
            ),
            "hermes has no usable model/provider configured.",
            "Pick and authenticate a provider with `{login}` (or pass `--model hermes:<model>`)",
            login=True,
        ),
        # Bare "quota" is left to spending-cap handling (docs/adr/0030).
        _signal(
            (
                "no api key",
                "missing api key",
                "no credentials",
                "auth is missing",
                "access_token",
                "out of extra usage",
                "insufficient credits",
                "no credits",
            ),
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

    def login_command(self) -> list[str]:
        return [self.cli_path() or "hermes", "model"]

    def _cli_text(self, proc: base.ProcessResult, report: base.AgentReport) -> str:
        # Oneshot prints replies to stderr; ignore stderr once a real answer exists.
        answer = base.last_assistant(report.transcript)
        if answer and not answer.lower().startswith("your request was not processed"):
            return ""
        return super()._cli_text(proc, base.AgentReport())

    def _diagnose(
        self, proc: base.ProcessResult, report: base.AgentReport, cli_text: str
    ) -> str | None:
        lowered = cli_text.lower()
        if "model" not in lowered or not re.search(
            r"404|not found|does not exist|unknown model|invalid model", lowered
        ):
            return None
        return (
            "hermes could not run the requested model.\n\n"
            f"Caliper ran {{cli}}, which returned:\n  {cli_text.strip()[:500]}\n\n"
            "Check `--model hermes:<provider>/<model>` (`hermes -z 'Reply OK' --model <model>`), "
            "then rerun caliper."
        )


def _load_export(stdout: str) -> dict | None:
    if not (stripped := stdout.strip()):
        return None
    with contextlib.suppress(json.JSONDecodeError):
        if isinstance(obj := json.loads(stripped), dict):
            return obj
    return next((obj for obj in stream_events(stripped) if "messages" in obj), None)


def _parse_arguments(raw: object) -> dict | None:
    if isinstance(raw, dict):
        return raw
    if not (isinstance(raw, str) and raw.strip()):
        return None
    with contextlib.suppress(json.JSONDecodeError):
        if isinstance(parsed := json.loads(raw), dict):
            return parsed
    return {"raw": raw}


def _turns(record: dict) -> tuple[list[ConversationTurn], str]:
    transcript: list[ConversationTurn] = []
    final_output = ""
    for msg in record.get("messages", []):
        if not isinstance(msg, dict):
            continue
        role = msg.get("role")
        text = msg["content"] if isinstance(msg.get("content"), str) else ""
        if role == "assistant":
            if text.strip():
                transcript.append(ConversationTurn("assistant", text))
                final_output = text
            for call in msg.get("tool_calls") or []:
                if isinstance(call, dict) and isinstance(
                    fn := call.get("function"), dict
                ):
                    name = fn.get("name") or "tool"
                    args = _parse_arguments(fn.get("arguments"))
                    transcript.append(
                        ConversationTurn("tool_use", f"[tool: {name}]", name, args)
                    )
        elif role == "tool":
            tool_name = msg.get("tool_name")
            transcript.append(
                ConversationTurn("tool_result", text, tool_name, tool_output=text)
            )
        elif role == "user" and text.strip():
            transcript.append(ConversationTurn("user", text))
    return transcript, final_output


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
