from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import uuid
from pathlib import Path

from caliper.harness import base, history, refusal
from caliper.harness.base import CliHarness, ConversationTurn, stream_events
from caliper.schema.results import TokenUsage
from caliper.schema.spec import PlantedShellCall

_PROVIDER_DIAGNOSIS = (
    "pi cannot run with the current provider/credential configuration.\n\n"
    "Caliper copies `$PI_CODING_AGENT_DIR` (else `~/.pi/agent`) auth/settings verbatim. "
    "The pi CLI returned:\n  {text}\n\n"
    "pi defaults to `google`; pass `--model pi:<model>` for an authenticated provider "
    "or configure pi's default provider directly, then rerun caliper."
)


class PiHarness(CliHarness):
    """CLI-subprocess backend for the `pi` coding agent (docs/adr/0013)."""

    def __init__(self, model: str | None = None, effort: str | None = None) -> None:
        self._model = model
        self._effort = effort

    # Permanent by design (docs/adr/0010); supports_mcp stays False.
    mcp_unsupported_hint = (
        "The pi agent has no MCP support, and this is by design. Wrap the capability "
        "as a CLI tool with a README or a pi extension, or measure MCP-based skills "
        "on `--model claude-code`."
    )
    cli_name = "pi"
    cli_path_env_var = "PI_CLI_PATH"
    config_home_env = "PI_CODING_AGENT_DIR"
    config_home = ".pi/agent"
    cli_unavailable_message = (
        "pi CLI is not available for the `pi` backend.\n\n"
        "Install `@earendil-works/pi-coding-agent` (`npm install -g "
        "@earendil-works/pi-coding-agent`) and authenticate, or set `PI_CLI_PATH`, "
        "then rerun caliper."
    )

    @property
    def name(self) -> str:
        return "pi"

    def seed_files(self, ctx: base.RunContext) -> list[Path]:
        # Copied verbatim; models.json credentials resolve on host in _prepare (docs/adr/0040).
        home = self.attempt_config_home(ctx)
        return [home / name for name in ("auth.json", "settings.json", "models.json")]

    @property
    def session_format(self) -> history.SessionFormat:
        return PI_SESSION

    def _argv(
        self, cli: str, prompt: str, model: str | None, session: list[str]
    ) -> list[str]:
        cmd = [cli, "--print", "--mode", "json", *session, "--approve"]
        if model:
            cmd += ["--model", model]
        if self._effort:
            cmd += ["--thinking", self._effort]
        return [*cmd, "--", prompt]

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> tuple[list[str], str | None, None]:
        session = ["--session", str(planted.path)] if planted else ["--no-session"]
        cmd = self._argv(self.cli_path() or "pi", ctx.prompt, ctx.model, session)
        return cmd, None, None

    def _prepare(self, ctx: base.RunContext) -> None:
        _resolve_credentials(self.attempt_config_home(ctx) / "models.json")

    def _environment(self, ctx: base.RunContext) -> dict[str, str]:
        return self._isolated_env(ctx)

    def _read(self, proc: base.ProcessResult, ctx: base.RunContext) -> base.AgentReport:
        return _read_stream(proc.stdout)

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        if not (pi := self.cli_path()):
            raise base.HarnessConfigurationError("pi CLI not found")
        return base.PromptCall(self._argv(pi, prompt, model, ["--no-session"]))

    def _read_prompt(self, proc: base.ProcessResult) -> base.AgentReport:
        return _read_stream(proc.stdout)

    config_signals = (
        refusal.ConfigSignal(
            (
                "no api key",
                "no credentials",
                "missing api key",
                "set an api key",
                "no provider",
                "unknown provider",
            ),
            _PROVIDER_DIAGNOSIS,
        ),
        refusal.ConfigSignal(
            (
                *refusal.AUTH_MARKERS,
                "oauth refresh failed",
                "invalid_grant",
                "refresh token",
            ),
            "pi cannot run with the current authentication configuration.\n\n"
            "Caliper reuses credentials from `$PI_CODING_AGENT_DIR` (else `~/.pi/agent`). "
            "The pi CLI returned:\n  {text}\n\nAuthenticate pi (`pi` then `/login`, or "
            "set the API key), verify `pi --print 'Reply OK'`, then rerun caliper.",
            login=True,
        ),
    )

    def _diagnose(
        self, proc: base.ProcessResult, report: base.AgentReport, cli_text: str
    ) -> str | None:
        lowered = cli_text.lower()
        if "provider" in lowered and "api key" in lowered:
            return _PROVIDER_DIAGNOSIS.replace("{text}", cli_text)
        if proc.returncode == 0:
            return None
        for line in cli_text.splitlines():
            if line.startswith("Error: Model ") and "not found" in line:
                return (
                    "pi cannot run the requested model.\n\n"
                    f"Caliper ran {{cli}}, which returned:\n  {line.strip()}\n\n"
                    "Run `pi --list-models` and pass `--model pi:<model>`, then retry."
                )
        return None


def _flatten_text(content: object) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts = [
            blk.get("text", "")
            for blk in content
            if isinstance(blk, dict) and blk.get("type") == "text"
        ]
        return "".join(parts).strip()
    return ""


def _read_stream(stdout: str) -> base.AgentReport:
    report = base.AgentReport()
    transcript = report.transcript
    usages: list[dict] = []
    for event in stream_events(stdout):
        etype = event.get("type")
        if etype == "tool_execution_start":
            name, args = event.get("toolName"), event.get("args")
            tool_in = args if isinstance(args, dict) else None
            transcript.append(
                ConversationTurn("tool_use", f"[tool: {name}]", name, tool_in)
            )
        elif etype == "tool_execution_end":
            res = event.get("result")
            out = res if isinstance(res, str) else ""
            if isinstance(res, dict):
                out = _flatten_text(res.get("content"))
            transcript.append(ConversationTurn("tool_result", out, tool_output=out))
        elif etype == "message_end" and isinstance(msg := event.get("message"), dict):
            if msg.get("role") != "assistant":
                continue
            if isinstance(usage := msg.get("usage"), dict):
                usages.append(usage)
            if isinstance(level := msg.get("thinkingLevel"), str) and level:
                report.resolved_effort = level
            if msg.get("stopReason") == "error" and isinstance(
                err := msg.get("errorMessage"), str
            ):
                report.cli_errors.append(err.split("; stack=", 1)[0].strip())
            if text := _flatten_text(msg.get("content")):
                transcript.append(ConversationTurn("assistant", text))
                report.final_output = text
    if usages:
        # pi's input is non-cached; cacheRead/cacheWrite are disjoint.
        def add(key: str) -> int:
            return sum(item[key] for item in usages if isinstance(item.get(key), int))

        report.read_usage = lambda: TokenUsage(
            input_tokens=add("input"),
            output_tokens=add("output"),
            cache_read_tokens=add("cacheRead"),
            cache_creation_tokens=add("cacheWrite"),
        )
    return report


def _dicts(table: object, key: str) -> list[dict]:
    val = table.get(key) if isinstance(table, dict) else None
    seq = (
        val.values() if isinstance(val, dict) else val if isinstance(val, list) else ()
    )
    return [item for item in seq if isinstance(item, dict)]


def _resolve_credentials(models_json: Path) -> None:
    """Resolve host `!command` and `$NAME` values in seeded models.json (docs/adr/0040)."""
    try:
        models = json.loads(models_json.read_text(encoding="utf-8-sig"))
    except (OSError, ValueError):
        return
    changed = False
    for prov in _dicts(models, "providers"):
        targets: list[tuple[dict, str]] = [(prov, "apiKey")]
        for tbl in (prov, *_dicts(prov, "models"), *_dicts(prov, "modelOverrides")):
            if isinstance(hdrs := tbl.get("headers"), dict):
                targets.extend((hdrs, name) for name in list(hdrs))
        for tbl, key in targets:
            if not isinstance(val := tbl.get(key), str):
                continue
            res = (
                _run_credential_command(val[1:])
                if val.startswith("!")
                else _interpolate(val)
            )
            if res is None:
                continue
            esc = res.replace("$", "$$")
            tbl[key] = "$" + esc if esc.startswith("!") else esc
            changed = True
    if changed:
        models_json.write_text(json.dumps(models, indent=2), encoding="utf-8")
        models_json.chmod(0o600)


_ENV_TOKEN = re.compile(r"\$(?:([$!])|\{([^}]*)\}|([A-Za-z_][A-Za-z0-9_]*))")


def _interpolate(value: str) -> str | None:
    referenced = missing = False

    def substitute(match: re.Match[str]) -> str:
        nonlocal referenced, missing
        if match[1]:
            return match[1]
        name = match[2] if match[2] is not None else match[3]
        if match[2] is not None and not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name):
            return match[0]
        if not (resolved := os.environ.get(name)):
            missing = True
            return match[0]
        referenced = True
        return resolved

    result = _ENV_TOKEN.sub(substitute, value)
    return result if referenced and not missing else None


def _run_credential_command(command: str) -> str | None:
    attempts: list[tuple[str | list[str], str | None, int | None, bool]] = []
    if sys.platform == "win32" and (bash := _windows_bash()):
        wsl = re.fullmatch(
            r"[a-z]:\\windows\\(system32|sysnative)\\bash\.exe", bash.lower()
        )
        if wsl:
            attempts.append(([bash, "-s"], command, None, False))
        else:
            attempts.append(([bash, "-c", command], None, subprocess.DEVNULL, False))
    attempts.append((command, None, subprocess.DEVNULL, True))
    for cmd, inp, stdin, shell in attempts:
        try:
            proc = subprocess.run(
                cmd,
                input=inp,
                stdin=stdin,
                shell=shell,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=10,
            )
            return (proc.stdout.strip() or None) if proc.returncode == 0 else None
        except subprocess.TimeoutExpired:
            return None
        except OSError:
            continue
    return None


def _windows_bash() -> str | None:
    for root in (os.environ.get("PROGRAMFILES"), os.environ.get("PROGRAMFILES(X86)")):
        if root and (candidate := Path(root, "Git/bin/bash.exe")).is_file():
            return str(candidate)
    return shutil.which("bash.exe")


_NO_USAGE = {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0}


class _PiSession(history.SessionFormat):
    """Pi JSONL session format (v3) for planted history resume."""

    def path(self, session: history.Session) -> Path:
        stamp = session.now.strftime("%Y-%m-%dT%H-%M-%S")
        return session.config_dir / "sessions" / f"{stamp}_{session.id}.jsonl"

    def header(self, session: history.Session) -> dict:
        return {
            "type": "session",
            "version": 3,
            "id": session.id,
            "timestamp": session.timestamp,
            "cwd": session.cwd,
        }

    def user(self, text: str) -> list[dict]:
        return [{"role": "user", "content": [{"type": "text", "text": text}]}]

    def skill(self, skill: history.PlantedSkill) -> list[dict]:
        block = (
            f'<skill name="{skill.name}" location="{skill.skill_md}">\n'
            f"References are relative to {skill.skill_md.parent}.\n\n{skill.body}\n</skill>"
        )
        return self.user(f"{block}\n\n{skill.args}" if skill.args else block)

    def assistant(
        self, text: str | None, calls: list[tuple[str, PlantedShellCall]]
    ) -> list[dict]:
        content: list[dict] = [{"type": "text", "text": text}] if text else []
        results: list[dict] = []
        for cid, call in calls:
            content.append(
                {
                    "type": "toolCall",
                    "id": cid,
                    "name": "bash",
                    "arguments": {"command": call.run},
                }
            )
            results.append(
                {
                    "role": "toolResult",
                    "toolCallId": cid,
                    "toolName": "bash",
                    "content": [{"type": "text", "text": call.output}],
                    "isError": False,
                }
            )
        said = {
            "role": "assistant",
            "content": content,
            "api": "caliper",
            "provider": "caliper",
            "model": "planted",
            "usage": _NO_USAGE,
            "stopReason": "toolUse" if calls else "stop",
        }
        return [said, *results]

    def envelope(
        self, message: dict, previous: dict | None, session: history.Session
    ) -> dict:
        ts = int(session.now.timestamp() * 1000)
        return {
            "type": "message",
            "id": uuid.uuid4().hex[:8],
            "parentId": previous["id"] if previous else None,
            "timestamp": session.timestamp,
            "message": {**message, "timestamp": ts},
        }


PI_SESSION = _PiSession()
