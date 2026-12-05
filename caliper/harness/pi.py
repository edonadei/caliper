from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import uuid
from collections.abc import Sequence
from functools import partial
from pathlib import Path

from caliper.harness import base, history, refusal
from caliper.harness.base import CliHarness, stream_events
from caliper.harness.cli_config import JSON, CliConfig
from caliper.schema.spec import PlantedShellCall

_PROVIDER_DIAGNOSIS = (
    "pi cannot run with the current provider/credential configuration.\n\n"
    "Caliper reuses `$PI_CODING_AGENT_DIR` (else `~/.pi/agent`) auth, models, and "
    "default provider/model settings. The pi CLI returned:\n  {text}\n\n"
    "pi defaults to `google`; pass `--model pi:<model>` for an authenticated provider "
    "or configure pi's default provider directly, then rerun caliper."
)
_CONN_KEYS = frozenset({"defaultProvider", "defaultModel", "httpProxy"})
# Keeps default provider/model and proxy; strips behavioral/resource keys (docs/adr/0012, 0028).
PI_CONFIG = CliConfig("settings.json", JSON, _CONN_KEYS, servers_key=None)
_ENV_TOKEN = re.compile(r"\$(?:([$!])|\{([^}]*)\}|([A-Za-z_][A-Za-z0-9_]*))")
_NO_USAGE = {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0}
_PI_BASE = {"role": "assistant", "api": "caliper", "provider": "caliper"}
# Text-only judge flags: no tools, MCP, skills, extensions, context, or CWD trust.
JUDGE_FLAGS = (
    "--no-approve",
    "--no-tools",
    "--no-mcp",
    "--no-skills",
    "--no-extensions",
    "--no-prompt-templates",
    "--no-themes",
    "--no-context-files",
)


class _PiSession(history.SessionFormat):
    """Pi JSONL session format (v3) for planted history resume."""

    def path(self, sess: history.Session) -> Path:
        return sess.config_dir / "sessions" / f"{sess.stamp}_{sess.id}.jsonl"

    def header(self, sess: history.Session) -> dict:
        meta = {"type": "session", "version": 3, "id": sess.id}
        return {**meta, "timestamp": sess.timestamp, "cwd": sess.cwd}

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
            cmd = {"command": call.run}
            content.append(
                {"type": "toolCall", "id": cid, "name": "bash", "arguments": cmd}
            )
            out = [{"type": "text", "text": call.output}]
            res = {"role": "toolResult", "toolCallId": cid, "toolName": "bash"}
            results.append({**res, "content": out, "isError": False})
        stop = "toolUse" if calls else "stop"
        meta = {**_PI_BASE, "model": "planted", "usage": _NO_USAGE}
        return [{**meta, "content": content, "stopReason": stop}, *results]

    def envelope(self, msg: dict, prev: dict | None, sess: history.Session) -> dict:
        parent = prev["id"] if prev else None
        head = {"type": "message", "id": uuid.uuid4().hex[:8], "parentId": parent}
        body = {**msg, "timestamp": sess.millis}
        return {**head, "timestamp": sess.timestamp, "message": body}


PI_SESSION = _PiSession()


class PiHarness(CliHarness):
    """CLI-subprocess backend for the `pi` coding agent (docs/adr/0013)."""

    name = "pi"
    # Permanent by design (docs/adr/0010); supports_mcp stays False.
    mcp_unsupported_hint = (
        "The pi agent has no MCP support, and this is by design. Wrap the capability "
        "as a CLI tool with a README or a pi extension, or measure MCP-based skills "
        "on `--model claude-code`."
    )
    cli_config = PI_CONFIG
    cli_name = "pi"
    cli_path_env_var = "PI_CLI_PATH"
    config_home_env = "PI_CODING_AGENT_DIR"
    config_home = ".pi/agent"
    # Auth and models only; settings.json is filtered by PI_CONFIG (docs/adr/0012, 0028, 0040).
    seed_names = ("auth.json", "models.json")
    session_format = PI_SESSION
    cli_unavailable_message = (
        "pi CLI is not available for the `pi` backend.\n\n"
        "Install `@earendil-works/pi-coding-agent` (`npm install -g "
        "@earendil-works/pi-coding-agent`) and authenticate, or set `PI_CLI_PATH`, "
        "then rerun caliper."
    )
    config_signals = (
        refusal.ConfigSignal(
            r"(?:no|missing|set an) api key|no credentials|(?:no|unknown) provider"
            r"|provider.*api key|api key.*provider",
            _PROVIDER_DIAGNOSIS,
        ),
        refusal.ConfigSignal(
            rf"{refusal.AUTH_MARKERS}|oauth refresh failed|invalid_grant|refresh token",
            "pi cannot run with the current authentication configuration.\n\n"
            "Caliper reuses credentials from `$PI_CODING_AGENT_DIR` (else `~/.pi/agent`). "
            "The pi CLI returned:\n  {text}\n\nAuthenticate pi (`pi` then `/login`, or "
            "set the API key), verify `pi --print 'Reply OK'`, then rerun caliper.",
            login=True,
        ),
    )
    model_error = (
        r"^Error: Model [^\n]*not found[^\n]*",
        "pi cannot run the requested model.",
        "Run `pi --list-models` and pass `--model pi:<model>`, then retry.",
    )

    def _argv(
        self, cli: str, prompt: str, model: str | None, flags: Sequence[str]
    ) -> list[str]:
        head = [cli, "--print", "--mode", "json", *flags]
        return [*head, *self._model_flags(model, "--thinking"), "--", prompt]

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> base.CommandSpec:
        session = ["--session", str(planted.path)] if planted else ["--no-session"]
        flags = [*session, "--approve"]
        return self._argv(self._cli(), ctx.prompt, ctx.model, flags), None, None

    def _prepare(self, ctx: base.RunContext) -> None:
        _resolve_credentials(self.attempt_config_home(ctx) / "models.json")

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        flags = ("--no-session", *JUDGE_FLAGS)
        argv = self._argv(self._cli(required=True), prompt, model, flags)
        return base.PromptCall(argv)

    def _read(
        self, proc: base.ProcessResult, ctx: base.RunContext | None = None
    ) -> base.AgentReport:
        report, usages = base.AgentReport(), []
        for ev in stream_events(proc.stdout):
            etype = ev.get("type")
            if etype == "tool_execution_start":
                report.tool(ev.get("toolName"), ev.get("args"))
            elif etype == "tool_execution_end":
                res = ev.get("result")
                out = (
                    _flatten_text(res.get("content")) if isinstance(res, dict) else res
                )
                name = ev.get("toolName")
                report.tool_result(
                    out, name if isinstance(name, str) and name else None
                )
            elif etype == "message_end" and isinstance(msg := ev.get("message"), dict):
                if msg.get("role") != "assistant":
                    continue
                if isinstance(usage := msg.get("usage"), dict):
                    usages.append(usage)
                if model := base.qualified_model(msg.get("provider"), msg.get("model")):
                    report.resolved_model = model
                if isinstance(lvl := msg.get("thinkingLevel"), str) and lvl:
                    report.resolved_effort = lvl
                err = msg.get("errorMessage")
                if msg.get("stopReason") == "error" and isinstance(err, str):
                    report.cli_errors.append(err.split("; stack=", 1)[0].strip())
                if text := _flatten_text(msg.get("content")):
                    report.say(text)
        if usages:
            # pi's input is non-cached; cacheRead/cacheWrite are disjoint.
            keys, cache = ("input", "output"), ("cacheRead", "cacheWrite")
            report.read_usage = partial(base.sum_usage, usages, keys, cache)
        return report

    _read_prompt = _read


def _flatten_text(content: object) -> str:
    if isinstance(content, str):
        return content
    if not isinstance(content, list):
        return ""
    blocks = (b for b in content if isinstance(b, dict) and b.get("type") == "text")
    return "".join(b.get("text", "") for b in blocks).strip()


def _dicts(table: object, key: str) -> list[dict]:
    val = table.get(key) if isinstance(table, dict) else None
    seq = (
        val.values() if isinstance(val, dict) else val if isinstance(val, list) else ()
    )
    return [x for x in seq if isinstance(x, dict)]


def _resolve_credentials(models_json: Path) -> None:
    """Resolve host `!command` and `$NAME` values in seeded models.json (docs/adr/0040)."""
    if not (models := base.json_dict(models_json)):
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
            res = _run_cred_cmd(val[1:]) if val.startswith("!") else _interpolate(val)
            if res is None:
                continue
            esc = res.replace("$", "$$")
            tbl[key] = "$" + esc if esc.startswith("!") else esc
            changed = True
    if changed:
        base.write_private(models_json, json.dumps(models, indent=2))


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


def _run_cred_cmd(command: str) -> str | None:
    attempts: list[tuple[str | list[str], str | None, int | None, bool]] = []
    if sys.platform == "win32" and (bash := _windows_bash()):
        wsl = re.fullmatch(
            r"[a-z]:\\windows\\(system32|sysnative)\\bash\.exe", bash.lower()
        )
        item = ([bash, "-s"], command, None, False)
        if not wsl:
            item = ([bash, "-c", command], None, subprocess.DEVNULL, False)
        attempts.append(item)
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
    for var in ("PROGRAMFILES", "PROGRAMFILES(X86)"):
        root = os.environ.get(var)
        if root and (p := Path(root, "Git/bin/bash.exe")).is_file():
            return str(p)
    return shutil.which("bash.exe")
