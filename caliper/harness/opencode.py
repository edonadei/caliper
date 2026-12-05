from __future__ import annotations

import contextlib
import json
import os
import re
import secrets
import sqlite3
import string
from collections.abc import Callable, Iterator
from datetime import datetime
from pathlib import Path

from caliper.backends import mcp_tool_name
from caliper.harness import base, history, mcp, refusal, user_layer
from caliper.harness.base import CliHarness, ConversationTurn, stream_events
from caliper.harness.cli_config import JSONC, CliConfig
from caliper.schema.results import TokenUsage
from caliper.schema.spec import PlantedShellCall
from caliper.skills import frontmatter
from caliper.workdir import StepCancelled

_NO_AUTOUPDATE = {"OPENCODE_DISABLE_AUTOUPDATE": "1"}
_CONFIG_FILES = ("config.json", "opencode.json", "opencode.jsonc")
_MD, _JS_TS = frozenset({".md"}), frozenset({".js", ".ts"})
_USER_DIR_SPECS = (
    (("agent", "agents"), "settings", True, _MD),
    (("command", "commands"), "settings", True, _MD),
    (("mode", "modes"), "settings", False, _MD),
    (("plugin", "plugins"), "plugin", False, _JS_TS),
    (("tool", "tools"), "settings", False, _JS_TS),
)


def _opencode_entry(server: mcp.ResolvedMcpServer) -> dict:
    if server.is_remote:
        extra = {"headers": server.headers} if server.headers else {}
        return {"type": "remote", "url": server.url, **extra}
    extra = {"environment": server.env} if server.env else {}
    return {"type": "local", "command": [server.command, *server.args], **extra}


def _model_string(value: object) -> str | None:
    match value:
        case str() if value.strip():
            return value
        case {"providerID": str(prov), "model": str(model)} if (
            prov.strip() and model.strip()
        ):
            return f"{prov}/{model}"
    return None


def _v2_dict(value: object) -> dict | None:
    if isinstance(value, dict) and not any(
        key in value and not isinstance(value[key], dict) for key in ("type", "enabled")
    ):
        return value
    return None


def _normalize_mcp(cfg: dict) -> None:
    if not isinstance(mcp_cfg := cfg.get("mcp"), dict):
        return
    servers, timeout = (
        _v2_dict(mcp_cfg.get("servers")),
        _v2_dict(mcp_cfg.get("timeout")),
    )
    if timeout and not (timeout.keys() & {"startup", "catalog", "execution"}):
        timeout = None
    if servers is None and timeout is None:
        return
    cleaned = dict(mcp_cfg)
    if servers is not None:
        cleaned.pop("servers")
    if timeout is not None:
        cleaned.pop("timeout")
    cfg["mcp"] = {**(servers or {}), **cleaned}
    if timeout and "startup" not in timeout:
        catalog, exp = timeout.get("catalog"), cfg.get("experimental")
        if (
            isinstance(catalog, int)
            and catalog == timeout.get("execution")
            and (exp is None or isinstance(exp, dict))
        ):
            cfg["experimental"] = {"mcp_timeout": catalog, **(exp or {})}


def _normalize_config(config: dict) -> dict:
    """Apply OpenCode's per-file V2 shorthands before merging across config files."""
    cfg = dict(config)
    _normalize_mcp(cfg)
    if isinstance(perm := cfg.get("permission"), str):
        cfg["permission"] = {"*": perm}
    if isinstance(cfg.get("model"), dict) and (model := _model_string(cfg["model"])):
        cfg["model"] = model
    if isinstance(skills := cfg.get("skills"), list) and all(
        isinstance(item, str) for item in skills
    ):
        urls = [
            val for val in skills if val.lower().startswith(("http://", "https://"))
        ]
        cfg["skills"] = {
            "paths": [val for val in skills if val not in urls],
            "urls": urls,
        }
    for v2_key, v1_key in (("agents", "agent"), ("commands", "command")):
        entries, current = cfg.pop(v2_key, None), cfg.get(v1_key)
        if not isinstance(entries, dict) or (
            v1_key in cfg and not isinstance(current, dict)
        ):
            continue
        merged = dict(current) if isinstance(current, dict) else {}
        for name, spec in entries.items():
            if name not in merged and isinstance(spec, dict):
                lowered = dict(spec)
                if v2_key == "agents" and "system" in lowered:
                    lowered.setdefault("prompt", lowered.pop("system"))
                if isinstance(lowered.get("model"), dict) and (
                    model := _model_string(lowered["model"])
                ):
                    lowered["model"] = model
                merged[name] = lowered
        if merged or isinstance(current, dict):
            cfg[v1_key] = merged
    return cfg


# Preserves provider definitions and default model when isolated (docs/adr/0012).
OPENCODE_CONFIG = CliConfig(
    path="opencode.json",
    codec=JSONC,
    connection_keys=frozenset(
        {"provider", "enabled_providers", "disabled_providers", "model", "small_model"}
    ),
    servers_key="mcp",
    entry=_opencode_entry,
    source_paths=_CONFIG_FILES,
    normalize=_normalize_config,
)


class OpenCodeHarness(CliHarness):
    """CLI-subprocess backend for the `opencode` coding agent."""

    def __init__(self, model: str | None = None, effort: str | None = None) -> None:
        self._model = model
        self._effort = effort

    supports_mcp = True
    cli_config = OPENCODE_CONFIG
    config_home = ".config/opencode"
    data_home = ".local/share/opencode"
    user_rules = ("AGENTS.md",)
    user_settings_files = _CONFIG_FILES
    activation_tool_names = frozenset({"skill"})
    cli_name = "opencode"
    cli_path_env_var = "OPENCODE_CLI_PATH"
    cli_unavailable_message = (
        "opencode CLI is not available for the `opencode` backend.\n\n"
        "Install opencode (`npm install -g opencode-ai`) and authenticate "
        "(`opencode auth login`), or set `OPENCODE_CLI_PATH`, then rerun caliper."
    )

    @property
    def name(self) -> str:
        return "opencode"

    def _default_config_home(self) -> Path:
        return _xdg("XDG_CONFIG_HOME", ".config") / "opencode"

    def _ensure_ready(self, ctx: base.RunContext) -> None:
        # Validate XDG homes up front so missing dirs fail early (docs/adr/0038).
        for variable in ("XDG_CONFIG_HOME", "XDG_DATA_HOME"):
            selected = os.environ.get(variable, "").strip()
            if selected and not Path(selected).expanduser().is_dir():
                raise base.HarnessConfigurationError(
                    f"{variable} is set to {selected}, which is not a directory.\n\n"
                    f"Point {variable} at an existing directory or unset it, then rerun."
                )
        super()._ensure_ready(ctx)

    def user_data_home(self) -> Path:
        return _xdg("XDG_DATA_HOME", ".local/share") / "opencode"

    def user_path(self, isolated: Path, ctx: base.RunContext) -> Path:
        data_root = Path(ctx.isolated_home, self.data_home)
        with contextlib.suppress(ValueError):
            return self.user_data_home() / isolated.relative_to(data_root)
        return super().user_path(isolated, ctx)

    def seed_files(self, ctx: base.RunContext) -> list[Path]:
        return [Path(ctx.isolated_home, self.data_home, "auth.json")]

    def user_skill_sources(self, ctx: base.RunContext) -> list[Path]:
        return [*super().user_skill_sources(ctx), self.user_config_home() / "skill"]

    def stage_plugins(self, ctx: base.RunContext) -> tuple[list[str], dict[str, str]]:
        real, home = self.user_config_home(), self.attempt_config_home(ctx)
        files: list[str] = []
        for names, kind, recursive, suffixes in _USER_DIR_SPECS:
            for name in names:
                if (real / name).is_dir():
                    user_layer.copy_user_tree(real / name, copied := home / name)
                    if any(_walk_files(copied, recursive=recursive, suffixes=suffixes)):
                        files.append(f"{kind}:{name}/")
        return files, {}

    def _has_wellknown_auth(self, ctx: base.RunContext) -> bool:
        auth = Path(ctx.isolated_home, self.data_home, "auth.json")
        with contextlib.suppress(OSError, UnicodeDecodeError, json.JSONDecodeError):
            entries = json.loads(auth.read_text(encoding="utf-8-sig"))
            return isinstance(entries, dict) and any(
                isinstance(val, dict) and val.get("type") == "wellknown"
                for val in entries.values()
            )
        return False

    def _prepare(self, ctx: base.RunContext) -> None:
        if not self._has_wellknown_auth(ctx):
            return
        if not ctx.user_customizations:
            raise base.HarnessConfigurationError(
                "opencode's wellknown login imports remote settings that Caliper cannot "
                "isolate.\n\nRun with --user-customizations or configure API/OAuth "
                "credentials via `opencode auth login`, then retry."
            )
        if ctx.spec_mcp_names or ctx.mcp_servers:
            raise base.HarnessConfigurationError(
                "opencode's wellknown login imports remote MCP settings that Caliper "
                "cannot merge with declared or ablated mcp: servers.\n\nConfigure "
                "API/OAuth credentials via `opencode auth login` or drop `mcp:`, then retry."
            )

    @property
    def session_format(self) -> history.SessionFormat:
        return _OpenCodeSession(version=self.cli_version)

    def _run_argv(self, cli: str, model: str | None, *, auto: bool) -> list[str]:
        # Fixed title avoids extra small-model call; ERROR logs surface failure causes.
        cmd = [cli, "run", "--format", "json", "--print-logs", "--log-level", "ERROR"]
        cmd += ["--title", "caliper"] + (["--auto"] if auto else [])
        if model:
            cmd += ["--model", model]
        if self._effort:
            cmd += ["--variant", self._effort]
        return cmd

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> tuple[list[str], str | None, None]:
        home = self.attempt_config_home(ctx)
        model = ctx.model or (_resume_model(home) if planted else None)
        cmd = self._run_argv(self.cli_path() or "opencode", model, auto=True)
        if planted is not None:
            self._import(planted, ctx)
            cmd += ["--session", planted.id]
        return cmd, ctx.prompt, None

    def _import(self, planted: history.PlantedSession, ctx: base.RunContext) -> None:
        cmd = [self.cli_path() or "opencode", "import", str(planted.path)]
        env = self._environment(ctx)
        proc = self._execute(
            cmd, env=env, cwd=ctx.workdir, timeout=ctx.timeout, stdin=None
        )
        if proc.cancelled:
            raise StepCancelled("history import")
        if proc.timed_out:
            raise base.HarnessConfigurationError(
                f"opencode could not import planted history: timed out after {ctx.timeout}s"
            )
        if proc.returncode != 0:
            said = re.sub(r"\x1b\[[0-9;]*m", "", proc.stderr or proc.stdout).strip()
            raise base.HarnessConfigurationError(
                f"opencode could not import planted history.\n\nCaliper ran {' '.join(cmd)}:\n  {said}"
            )

    def _environment(self, ctx: base.RunContext) -> dict[str, str]:
        return self._isolated_env(ctx, extra=_NO_AUTOUPDATE)

    def _read(self, proc: base.ProcessResult, ctx: base.RunContext) -> base.AgentReport:
        servers = OPENCODE_CONFIG.servers(self.attempt_config_home(ctx))
        report = _read_stream(proc.stdout, self.name, servers)
        if not self._has_wellknown_auth(ctx):
            report.read_mcp_servers = lambda: servers
        db_path = Path(ctx.isolated_home, self.data_home, "opencode.db")
        report.resolved_effort = _session_variant(db_path)
        return report

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        if not (opencode := self.cli_path()):
            raise base.HarnessConfigurationError("opencode CLI not found")
        return base.PromptCall(
            self._run_argv(opencode, model, auto=False), stdin=prompt
        )

    def _prompt_environment(self) -> dict[str, str]:
        return {**super()._prompt_environment(), **_NO_AUTOUPDATE}

    def _read_prompt(self, proc: base.ProcessResult) -> base.AgentReport:
        return _read_stream(proc.stdout, self.name, set())

    def login_command(self) -> list[str]:
        return [self.cli_path() or "opencode", "auth", "login"]

    config_signals = (
        refusal.ConfigSignal(
            (*refusal.AUTH_MARKERS, "invalid x-api-key", "api key"),
            "opencode cannot run with the current authentication configuration.\n\n"
            "Caliper reuses `$XDG_DATA_HOME/opencode/auth.json` (else "
            "`~/.local/share/opencode/auth.json`); shell API keys do not reach attempts. "
            "opencode returned:\n  {text}\n\nRun `{login}`, verify `opencode run 'Reply OK'`, "
            "then rerun caliper.",
            login=True,
        ),
    )

    def _diagnose(
        self, proc: base.ProcessResult, report: base.AgentReport, cli_text: str
    ) -> str | None:
        if proc.returncode == 0 or not (
            said := re.search(r'Model not found: [^"\n]*', cli_text)
        ):
            return None
        return (
            "opencode cannot run the requested model.\n\n"
            f"Caliper ran {{cli}}, which returned:\n  {said[0]}\n\n"
            "Run `opencode models`, pass `--model opencode:<provider>/<model>`, or "
            "log in via `opencode auth login`, then retry."
        )


def _read_stream(stdout: str, backend: str, servers: set[str]) -> base.AgentReport:
    report = base.AgentReport()
    transcript = report.transcript
    usages: list[dict] = []
    ordered = [
        (srv, re.sub(r"[^a-zA-Z0-9_-]", "_", srv) + "_")
        for srv in sorted(servers, key=len, reverse=True)
    ]
    for event in stream_events(stdout):
        etype = event.get("type")
        part = raw if isinstance(raw := event.get("part"), dict) else {}
        if etype == "error" and isinstance(err := event.get("error"), dict):
            data = err.get("data")
            msg = data.get("message") if isinstance(data, dict) else None
            if isinstance(data, dict) and isinstance(msg, str) and msg.strip():
                status, name = data.get("statusCode"), err.get("name") or "error"
                label = f"{name} ({status})" if isinstance(status, int) else str(name)
                report.cli_errors.append(f"{label}: {msg.strip()}")
        elif etype == "text":
            if isinstance(text := part.get("text"), str) and text.strip():
                transcript.append(ConversationTurn("assistant", text.strip()))
                report.final_output = text.strip()
        elif etype == "tool_use":
            tool = part.get("tool")
            if isinstance(tool, str):
                for srv, prefix in ordered:
                    if tool.startswith(prefix):
                        tool = mcp_tool_name(backend, srv, tool[len(prefix) :])
                        break
            state = raw_s if isinstance(raw_s := part.get("state"), dict) else {}
            args = state.get("input")
            raw_out = state.get("output")
            out = raw_out if isinstance(raw_out, str) else state.get("error")
            out = out if isinstance(out, str) else ""
            tool_in = args if isinstance(args, dict) else None
            transcript.append(
                ConversationTurn("tool_use", f"[tool: {tool}]", tool, tool_in)
            )
            transcript.append(ConversationTurn("tool_result", out, tool_output=out))
        elif etype == "step_finish" and isinstance(tokens := part.get("tokens"), dict):
            usages.append(tokens)
    if usages:
        # input is non-cached; fold reasoning back into output_tokens.
        def add(rows: list[dict], key: str) -> int:
            return sum(row[key] for row in rows if isinstance(row.get(key), int))

        caches = [raw for item in usages if isinstance(raw := item.get("cache"), dict)]
        report.read_usage = lambda: TokenUsage(
            input_tokens=add(usages, "input"),
            output_tokens=add(usages, "output") + add(usages, "reasoning"),
            cache_read_tokens=add(caches, "read"),
            cache_creation_tokens=add(caches, "write"),
        )
    return report


def _xdg(variable: str, default: str) -> Path:
    selected = os.environ.get(variable, "").strip()
    return Path(selected).expanduser() if selected else Path.home() / default


def _walk_files(
    root: Path, *, recursive: bool, suffixes: frozenset[str]
) -> Iterator[Path]:
    if not root.is_dir():
        return
    if not recursive:
        yield from (
            path
            for path in root.iterdir()
            if path.suffix in suffixes and path.is_file()
        )
        return
    for parent, _, names in os.walk(root, followlinks=True):
        for name in names:
            if (path := Path(parent, name)).suffix in suffixes and path.is_file():
                yield path


def _resume_model(home: Path) -> str | None:
    config = OPENCODE_CONFIG.read(home)
    default = config.get("default_agent")
    agent = default.strip() if isinstance(default, str) and default.strip() else "build"
    if any(
        isinstance(sec := config.get(key), dict)
        and isinstance(entry := sec.get(agent), dict)
        and _model_string(entry.get("model"))
        for key in ("agent", "mode")
    ):
        return None
    for dir_name in ("agent", "agents", "mode", "modes"):
        root = home / dir_name
        recursive = dir_name.startswith("agent")
        for path in _walk_files(root, recursive=recursive, suffixes=_MD):
            with contextlib.suppress(OSError, UnicodeDecodeError):
                meta = frontmatter(path.read_text(encoding="utf-8-sig"))
                rel = path.relative_to(root).with_suffix("").as_posix()
                declared = meta.get("name")
                name = declared if isinstance(declared, str) and declared else rel
                if name == agent and _model_string(meta.get("model")):
                    return None
    if configured := _model_string(config.get("model")):
        return configured
    raise base.HarnessConfigurationError(
        "opencode history: requires a model selected explicitly or configured.\n\n"
        'Pass `--model opencode:<provider>/<model>` or set `"model": "<provider>/<model>"` '
        "in opencode's config, then rerun."
    )


def _identifier(
    prefix: str, now: datetime, counter: int, *, descending: bool = False
) -> str:
    # 12 hex digits of time+counter (sessions descend; messages/parts ascend) + 14 base62.
    value = int(now.timestamp() * 1000) * 0x1000 + counter
    value = (~value if descending else value) & ((1 << 48) - 1)
    chars = string.digits + string.ascii_letters
    return f"{prefix}_{value:012x}{''.join(secrets.choice(chars) for _ in range(14))}"


_PLANTED_MODEL = {"providerID": "caliper", "modelID": "planted"}
_NO_TOKENS = {"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}}


class _OpenCodeSession(history.SessionFormat):
    """OpenCode export JSON document for `opencode import`."""

    def __init__(self, version: Callable[[], str | None] = lambda: None) -> None:
        self._version = version

    def session_id(self, now: datetime) -> str:
        return _identifier("ses", now, 0, descending=True)

    def path(self, session: history.Session) -> Path:
        return session.config_dir / "planted" / f"{session.id}.json"

    def header(self, session: history.Session) -> dict:
        millis = int(session.now.timestamp() * 1000)
        match = re.search(r"\d+\.\d+\.\d+\S*", self._version() or "")
        return {
            "id": session.id,
            "slug": "caliper-planted",
            "projectID": "global",
            "directory": session.cwd,
            "title": "caliper",
            "version": match[0] if match else "0.0.0",
            "time": {"created": millis, "updated": millis},
        }

    def user(self, text: str) -> list[dict]:
        info = {"role": "user", "agent": "build", "model": _PLANTED_MODEL}
        return [{"info": info, "parts": [{"type": "text", "text": text}]}]

    def skill(self, skill: history.PlantedSkill) -> list[dict]:
        text = (
            f"{skill.body.strip()}\n\n\nBase directory for this skill: {skill.skill_md.parent}\n"
            "Relative paths in this skill (e.g., scripts/, references/) are relative to this base directory."
        )
        return self.user(f"{text}\n\n{skill.args}" if skill.args else text)

    def assistant(
        self, text: str | None, calls: list[tuple[str, PlantedShellCall]]
    ) -> list[dict]:
        parts: list[dict] = [{"type": "text", "text": text}] if text else []
        for call_id, call in calls:
            state = {
                "status": "completed",
                "input": {"command": call.run, "description": call.run},
                "output": call.output,
                "title": call.run,
                "metadata": {},
            }
            parts.append(
                {"type": "tool", "tool": "bash", "callID": call_id, "state": state}
            )
        info = {
            "role": "assistant",
            "mode": "build",
            "agent": "build",
            "cost": 0,
            "tokens": _NO_TOKENS,
            **_PLANTED_MODEL,
            "finish": "stop",
        }
        return [{"info": info, "parts": parts}]

    def envelope(
        self, message: dict, previous: dict | None, session: history.Session
    ) -> dict:
        index = 1 if previous is None else previous["_index"] + 1
        millis = int(session.now.timestamp() * 1000)
        msg_id = _identifier("msg", session.now, index * 100)
        info = {**message["info"], "id": msg_id, "sessionID": session.id}
        info["time"] = {"created": millis}
        prev_user = previous["_user"] if previous else None
        if info["role"] == "assistant":
            if prev_user:
                info["parentID"] = prev_user
            info["path"] = {"cwd": session.cwd, "root": session.cwd}
            info["time"]["completed"] = millis
        parts = []
        for offset, raw in enumerate(message["parts"], start=1):
            pid = _identifier("prt", session.now, index * 100 + offset)
            part: dict = {
                **raw,
                "id": pid,
                "sessionID": session.id,
                "messageID": msg_id,
            }
            if part["type"] == "tool":
                part["state"]["time"] = {"start": millis, "end": millis}
            parts.append(part)
        last_user = msg_id if info["role"] == "user" else prev_user
        return {"info": info, "parts": parts, "_index": index, "_user": last_user}

    def render(self, lines: list[dict]) -> str:
        header, *messages = lines
        body = [{"info": msg["info"], "parts": msg["parts"]} for msg in messages]
        return json.dumps({"info": header, "messages": body})


OPENCODE_SESSION = _OpenCodeSession()


def _session_variant(database: Path) -> str | None:
    if not database.is_file():
        return None
    query = "SELECT data FROM message ORDER BY time_created DESC"
    with (
        contextlib.suppress(sqlite3.Error),
        contextlib.closing(sqlite3.connect(database)) as db,
    ):
        for (data,) in db.execute(query):
            with contextlib.suppress(TypeError, ValueError):
                info = json.loads(data)
                if isinstance(info, dict) and info.get("role") == "assistant":
                    val = info.get("variant")
                    return val if isinstance(val, str) and val else None
    return None
