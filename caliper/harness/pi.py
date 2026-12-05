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

from caliper.backends import mcp_tool_name
from caliper.harness import base, history, mcp, refusal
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


def _escape_pi_literal(value: str) -> str:
    esc = value.replace("$", "$$")
    return "$" + esc if esc.startswith("!") else esc


def _pi_mcp_entry(server: mcp.ResolvedMcpServer) -> dict:
    """Format a declared MCP server for pi's mcp.json (docs/adr/0049)."""
    entry = server.entry()
    for key in ("env", "headers"):
        if isinstance(tbl := entry.get(key), dict):
            entry[key] = {k: _escape_pi_literal(v) for k, v in tbl.items()}
    return entry


# Native mcp.json (docs/adr/0049); Streamable HTTP only for remotes.
PI_MCP_CONFIG = CliConfig(
    "mcp.json", JSON, frozenset(), "mcpServers", entry=_pi_mcp_entry
)


class PiHarness(CliHarness):
    """CLI-subprocess backend for the `pi` coding agent (docs/adr/0013, 0049)."""

    name = "pi"
    supports_mcp = True
    cli_config = PI_MCP_CONFIG
    cli_name = "pi"
    cli_path_env_var = "PI_CLI_PATH"
    config_home_env = "PI_CODING_AGENT_DIR"
    config_home = ".pi/agent"
    user_rules = (
        "AGENTS.override.md",
        "AGENTS.md",
        "CLAUDE.md",
        "SYSTEM.md",
        "APPEND_SYSTEM.md",
    )
    user_settings_files = ("settings.json",)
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

    def seed_files(self, ctx: base.RunContext) -> list[Path]:
        files = super().seed_files(ctx)
        if ctx.user_customizations:
            files.append(self.attempt_config_home(ctx) / "mcp-auth.json")
        return files

    def _prepare(self, ctx: base.RunContext) -> None:
        home = self.attempt_config_home(ctx)
        real_settings = self.user_path(home / PI_CONFIG.path, ctx)
        PI_CONFIG.write(ctx, home, backend=self.name, real=real_settings)
        _resolve_credentials(home / "models.json")
        if ctx.user_customizations:
            _resolve_mcp_credentials(home / "mcp.json", ctx.spec_mcp_names)

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        flags = ("--no-session", *JUDGE_FLAGS)
        argv = self._argv(self._cli(required=True), prompt, model, flags)
        return base.PromptCall(argv)

    def _read(
        self, proc: base.ProcessResult, ctx: base.RunContext | None = None
    ) -> base.AgentReport:
        home = self.attempt_config_home(ctx) if ctx else None
        servers = PI_MCP_CONFIG.servers(home) if home else set()
        srvs = sorted(servers, key=len, reverse=True)
        ordered = [(s, f"mcp__{re.sub(r'[^A-Za-z0-9_]', '_', s)}__") for s in srvs]

        def norm_tool(raw: object) -> str | None:
            if not isinstance(raw, str) or not raw:
                return None
            for srv, pfx in ordered:
                if raw.startswith(pfx):
                    return mcp_tool_name(self.name, srv, raw[len(pfx) :])
            return raw

        report, usages = base.AgentReport(), []
        pending: dict[str, tuple[float | None, base.ConversationTurn, bool]] = {}
        live_intervals: list[tuple[float, float]] = []
        native_top_durations: list[float] = []
        seen_top_tool = False
        events = (
            base.timed_stream_events(proc)
            if proc.stdout_lines is not None
            else ((None, ev) for ev in stream_events(proc.stdout))
        )
        for ts, ev in events:
            ts_f = base.finite_number(ts)
            etype = ev.get("type")
            is_top = not ev.get("parentToolCallId")
            if etype == "tool_execution_start":
                raw_tool = ev.get("toolName")
                turn = report.tool(norm_tool(raw_tool) or raw_tool, ev.get("args"))
                if isinstance(cid := ev.get("toolCallId"), str) and cid:
                    pending.setdefault(cid, (ts_f, turn, is_top))
                if is_top:
                    seen_top_tool = True
            elif etype == "tool_execution_end":
                res = ev.get("result")
                out = (
                    _flatten_text(res.get("content")) if isinstance(res, dict) else res
                )
                report.tool_result(out, norm_tool(ev.get("toolName")))
                dur_ms = base.finite_number(ev.get("durationMs"))
                native_s = (
                    base.valid_seconds(dur_ms / 1000.0) if dur_ms is not None else None
                )
                cid = ev.get("toolCallId")
                entry = pending.pop(cid, None) if isinstance(cid, str) else None
                start_ts: float | None = None
                entry_top = is_top
                if entry is not None:
                    start_ts, turn, started_top = entry
                    entry_top = started_top and is_top
                    live_s = (
                        base.valid_seconds(ts_f - start_ts)
                        if start_ts is not None
                        and ts_f is not None
                        and ts_f >= start_ts
                        else None
                    )
                    turn.duration_seconds = native_s if native_s is not None else live_s
                elif is_top:
                    seen_top_tool = True
                if entry_top:
                    if (
                        native_s is not None
                        and ts_f is not None
                        and (start_ts is None or ts_f <= start_ts)
                    ):
                        live_intervals.append((ts_f - native_s, ts_f))
                    elif start_ts is not None and ts_f is not None and ts_f >= start_ts:
                        live_intervals.append((start_ts, ts_f))
                    if native_s is not None:
                        native_top_durations.append(native_s)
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
        if (
            proc.timed_out
            and (end := base.finite_number(proc.end_monotonic)) is not None
        ):
            for start_ts, turn, entry_top in pending.values():
                if start_ts is not None and end >= start_ts:
                    turn.duration_seconds = base.valid_seconds(end - start_ts)
                    if entry_top:
                        live_intervals.append((start_ts, end))
        if live_intervals:
            report.read_tool_seconds = partial(base.merge_intervals, live_intervals)
        elif native_top_durations:
            total = float(sum(native_top_durations))
            report.read_tool_seconds = lambda: total
        elif (
            not seen_top_tool
            and proc.stdout_lines is not None
            and bool(report.transcript)
        ):
            report.read_tool_seconds = lambda: 0.0
        if usages:
            # pi's input is non-cached; cacheRead/cacheWrite are disjoint.
            keys, cache = ("input", "output"), ("cacheRead", "cacheWrite")
            report.read_usage = partial(base.sum_usage, usages, keys, cache)
        if ctx is not None:
            report.read_mcp_servers = lambda: servers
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


def _resolve_targets(targets: list[tuple[dict, str]]) -> bool:
    changed = False
    for tbl, key in targets:
        if not isinstance(val := tbl.get(key), str):
            continue
        res = _run_cred_cmd(val[1:]) if val.startswith("!") else _interpolate(val)
        if res is None:
            continue
        tbl[key] = _escape_pi_literal(res)
        changed = True
    return changed


def _resolve_credentials(models_json: Path) -> None:
    """Resolve host `!command` and `$NAME` values in seeded models.json (docs/adr/0040)."""
    if not (models := base.json_dict(models_json)):
        return
    targets: list[tuple[dict, str]] = []
    for prov in _dicts(models, "providers"):
        targets.append((prov, "apiKey"))
        for tbl in (prov, *_dicts(prov, "models"), *_dicts(prov, "modelOverrides")):
            if isinstance(hdrs := tbl.get("headers"), dict):
                targets.extend((hdrs, name) for name in list(hdrs))
    if _resolve_targets(targets):
        base.write_private(models_json, json.dumps(models, indent=2))


def _resolve_mcp_credentials(mcp_json: Path, skip: frozenset[str]) -> None:
    """Resolve host `!command` and `$NAME` values in user mcp.json servers."""
    if not (cfg := base.json_dict(mcp_json)):
        return
    srvs = cfg.get("mcpServers")
    if not isinstance(srvs, dict):
        return
    targets: list[tuple[dict, str]] = []
    for name, srv in srvs.items():
        if (
            name in skip
            or not isinstance(srv, dict)
            or srv.get("enabled") is False
            or srv.get("disabled") is True
        ):
            continue
        for key in ("env", "headers"):
            if isinstance(tbl := srv.get(key), dict):
                targets.extend((tbl, k) for k in list(tbl))
        if isinstance(oauth := srv.get("oauth"), dict):
            targets.append((oauth, "clientSecret"))
    if _resolve_targets(targets):
        base.write_private(mcp_json, json.dumps(cfg, indent=2))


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
