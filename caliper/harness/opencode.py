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
from functools import partial
from pathlib import Path

from caliper.backends import mcp_tool_name
from caliper.harness import base, history, mcp, refusal, user_layer
from caliper.harness.base import CliHarness, stream_events
from caliper.harness.cli_config import JSONC, CliConfig
from caliper.schema.spec import PlantedShellCall
from caliper.skills import frontmatter
from caliper.workdir import StepCancelled

_CONFIG_FILES = ("config.json", "opencode.json", "opencode.jsonc")
_MD, _JS_TS = frozenset({".md"}), frozenset({".js", ".ts"})
_USER_DIR_SPECS = (
    (("agent", "agents"), "settings", True, _MD),
    (("command", "commands"), "settings", True, _MD),
    (("mode", "modes"), "settings", False, _MD),
    (("plugin", "plugins"), "plugin", False, _JS_TS),
    (("tool", "tools"), "settings", False, _JS_TS),
)
_PLANTED_MODEL = {"providerID": "caliper", "modelID": "planted"}
_NO_TOKENS = {"input": 0, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}}
_ASST_BASE = {"role": "assistant", "mode": "build", "agent": "build", "cost": 0}
_ID_CHARS = string.digits + string.ascii_letters
_CONN_KEYS = frozenset(
    {"provider", "enabled_providers", "disabled_providers", "model", "small_model"}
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
        case {"providerID": str(p), "model": str(m)} if p.strip() and m.strip():
            return f"{p}/{m}"
    return None


def _normalize_config(config: dict) -> dict:
    """Apply OpenCode's per-file V2 shorthands before merging across config files."""

    def v2(val: object) -> dict | None:
        if not isinstance(val, dict):
            return None
        v1 = any(k in val and not isinstance(val[k], dict) for k in ("type", "enabled"))
        return None if v1 else val

    cfg = dict(config)
    if isinstance(mcp_cfg := cfg.get("mcp"), dict):
        servers, timeout = v2(mcp_cfg.get("servers")), v2(mcp_cfg.get("timeout"))
        if timeout and not (timeout.keys() & {"startup", "catalog", "execution"}):
            timeout = None
        pairs = (("servers", servers), ("timeout", timeout))
        if drop := {k for k, v in pairs if v is not None}:
            rest = {k: v for k, v in mcp_cfg.items() if k not in drop}
            cfg["mcp"] = {**(servers or {}), **rest}
            if timeout and "startup" not in timeout:
                cat, exp = timeout.get("catalog"), cfg.get("experimental")
                ok_exp = exp is None or isinstance(exp, dict)
                if isinstance(cat, int) and cat == timeout.get("execution") and ok_exp:
                    cfg["experimental"] = {"mcp_timeout": cat, **(exp or {})}
    if isinstance(perm := cfg.get("permission"), str):
        cfg["permission"] = {"*": perm}
    if isinstance(raw_m := cfg.get("model"), dict) and (m := _model_string(raw_m)):
        cfg["model"] = m
    skills = cfg.get("skills")
    if isinstance(skills, list) and all(isinstance(s, str) for s in skills):
        urls = [v for v in skills if v.lower().startswith(("http://", "https://"))]
        cfg["skills"] = {"paths": [v for v in skills if v not in urls], "urls": urls}
    for v2_key, v1_key in (("agents", "agent"), ("commands", "command")):
        entries, cur = cfg.pop(v2_key, None), cfg.get(v1_key)
        bad_cur = v1_key in cfg and not isinstance(cur, dict)
        if not isinstance(entries, dict) or bad_cur:
            continue
        merged = dict(cur) if isinstance(cur, dict) else {}
        for name, spec in entries.items():
            if name in merged or not isinstance(spec, dict):
                continue
            low = dict(spec)
            if v2_key == "agents" and "system" in low:
                low.setdefault("prompt", low.pop("system"))
            if isinstance(rm := low.get("model"), dict) and (m := _model_string(rm)):
                low["model"] = m
            merged[name] = low
        if merged or isinstance(cur, dict):
            cfg[v1_key] = merged
    return cfg


# Preserves provider definitions and default model when isolated (docs/adr/0012).
OPENCODE_CONFIG = CliConfig(
    "opencode.json",
    JSONC,
    _CONN_KEYS,
    "mcp",
    entry=_opencode_entry,
    source_paths=_CONFIG_FILES,
    normalize=_normalize_config,
)


class OpenCodeHarness(CliHarness):
    """CLI-subprocess backend for the `opencode` coding agent."""

    name = "opencode"
    supports_mcp = True
    cli_config = OPENCODE_CONFIG
    config_home = ".config/opencode"
    data_home = ".local/share/opencode"
    user_rules = ("AGENTS.md",)
    user_settings_files = _CONFIG_FILES
    extra_skill_dirs = ("skill",)
    activation_tool_names = frozenset({"skill"})
    cli_name = "opencode"
    cli_path_env_var = "OPENCODE_CLI_PATH"
    env_extra = (("OPENCODE_DISABLE_AUTOUPDATE", "1"),)
    login_args = ("auth", "login")
    cli_unavailable_message = (
        "opencode CLI is not available for the `opencode` backend.\n\n"
        "Install opencode (`npm install -g opencode-ai`) and authenticate "
        "(`opencode auth login`), or set `OPENCODE_CLI_PATH`, then rerun caliper."
    )
    config_signals = (
        refusal.ConfigSignal(
            rf"{refusal.AUTH_MARKERS}|invalid x-api-key|api key",
            "opencode cannot run with the current authentication configuration.\n\n"
            "Caliper reuses `$XDG_DATA_HOME/opencode/auth.json` (else "
            "`~/.local/share/opencode/auth.json`); shell API keys do not reach attempts. "
            "opencode returned:\n  {text}\n\nRun `{login}`, verify `opencode run 'Reply OK'`, "
            "then rerun caliper.",
            login=True,
        ),
    )
    model_error = (
        r'Model not found: [^"\n]*',
        "opencode cannot run the requested model.",
        "Run `opencode models`, pass `--model opencode:<provider>/<model>`, or "
        "log in via `opencode auth login`, then retry.",
    )

    def __init__(self, model: str | None = None, effort: str | None = None) -> None:
        super().__init__(model, effort)
        self.session_format = _OpenCodeSession(lambda: self.cli_version())

    def user_config_home(self) -> Path:
        return base.env_dir("XDG_CONFIG_HOME", ".config") / "opencode"

    def _ensure_ready(self, ctx: base.RunContext) -> None:
        # Validate XDG homes up front so missing dirs fail early (docs/adr/0038).
        for var in ("XDG_CONFIG_HOME", "XDG_DATA_HOME"):
            sel = os.environ.get(var, "").strip()
            if sel and not Path(sel).expanduser().is_dir():
                raise base.HarnessConfigurationError(
                    f"{var} is set to {sel}, which is not a directory.\n\n"
                    f"Point {var} at an existing directory or unset it, then rerun."
                )
        super()._ensure_ready(ctx)

    def user_data_home(self) -> Path:
        return base.env_dir("XDG_DATA_HOME", ".local/share") / "opencode"

    def user_path(self, isolated: Path, ctx: base.RunContext) -> Path:
        data_root = Path(ctx.isolated_home, self.data_home)
        with contextlib.suppress(ValueError):
            return self.user_data_home() / isolated.relative_to(data_root)
        return super().user_path(isolated, ctx)

    def seed_files(self, ctx: base.RunContext) -> list[Path]:
        return [Path(ctx.isolated_home, self.data_home, "auth.json")]

    def stage_plugins(self, ctx: base.RunContext) -> tuple[list[str], dict[str, str]]:
        real, home, files = self.user_config_home(), self.attempt_config_home(ctx), []
        for names, kind, recursive, suffixes in _USER_DIR_SPECS:
            for name in names:
                if (real / name).is_dir():
                    user_layer.copy_user_tree(real / name, copied := home / name)
                    if any(_walk_files(copied, recursive=recursive, suffixes=suffixes)):
                        files.append(f"{kind}:{name}/")
        return files, {}

    def _has_wellknown_auth(self, ctx: base.RunContext) -> bool:
        path = Path(ctx.isolated_home, self.data_home, "auth.json")
        auth = base.json_dict(path) or {}
        return any(
            isinstance(v, dict) and v.get("type") == "wellknown" for v in auth.values()
        )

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

    def _run_argv(self, cli: str, model: str | None, *, auto: bool) -> list[str]:
        # Fixed title avoids extra small-model call; ERROR logs surface failure causes.
        cmd = [cli, "run", "--format", "json", "--print-logs", "--log-level", "ERROR"]
        cmd += ["--title", "caliper", *(["--auto"] if auto else ())]
        return [*cmd, *self._model_flags(model, "--variant")]

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> base.CommandSpec:
        home = self.attempt_config_home(ctx)
        model = ctx.model or (_resume_model(home) if planted else None)
        cmd = self._run_argv(self._cli(), model, auto=True)
        if planted is not None:
            icmd, env = (
                [self._cli(), "import", str(planted.path)],
                self._environment(ctx),
            )
            proc = self._execute(
                icmd, env=env, cwd=ctx.workdir, timeout=ctx.timeout, stdin=None
            )
            if proc.cancelled:
                raise StepCancelled("history import")
            if proc.timed_out or proc.returncode != 0:
                said = re.sub(r"\x1b\[[0-9;]*m", "", proc.stderr or proc.stdout).strip()
                detail = (
                    f": timed out after {ctx.timeout}s"
                    if proc.timed_out
                    else f".\n\nCaliper ran {' '.join(icmd)}:\n  {said}"
                )
                msg = f"opencode could not import planted history{detail}"
                raise base.HarnessConfigurationError(msg)
            cmd += ["--session", planted.id]
        return cmd, ctx.prompt, None

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        argv = self._run_argv(self._cli(required=True), model, auto=False)
        return base.PromptCall(argv, prompt)

    def _read(
        self, proc: base.ProcessResult, ctx: base.RunContext | None = None
    ) -> base.AgentReport:
        home = self.attempt_config_home(ctx) if ctx else None
        servers = OPENCODE_CONFIG.servers(home) if home else set()
        report, usages = base.AgentReport(), []
        srvs = sorted(servers, key=len, reverse=True)
        ordered = [(s, re.sub(r"[^a-zA-Z0-9_-]", "_", s) + "_") for s in srvs]
        session_id: str | None = None
        seen_parts: set[str] = set()
        intervals: list[tuple[float, float]] = []
        seen_tool = False
        saw_ts = proc.stdout_lines is not None
        events = (
            base.timed_stream_events(proc)
            if proc.stdout_lines is not None
            else ((None, ev) for ev in stream_events(proc.stdout))
        )
        for _, ev in events:
            if base.finite_number(ev.get("timestamp")) is not None:
                saw_ts = True
            etype = ev.get("type")
            part = raw if isinstance(raw := ev.get("part"), dict) else {}
            if (
                isinstance(sid := ev.get("sessionID") or part.get("sessionID"), str)
                and sid
            ):
                session_id = sid
            if etype == "error" and isinstance(err := ev.get("error"), dict):
                data = err.get("data") if isinstance(err.get("data"), dict) else {}
                if isinstance(msg := data.get("message"), str) and msg.strip():
                    st, name = data.get("statusCode"), err.get("name") or "error"
                    label = f"{name} ({st})" if isinstance(st, int) else str(name)
                    report.cli_errors.append(f"{label}: {msg.strip()}")
            elif etype == "text" and isinstance(t := part.get("text"), str):
                if text := t.strip():
                    report.say(text)
            elif etype == "tool_use":
                seen_tool = True
                st = raw_s if isinstance(raw_s := part.get("state"), dict) else {}
                tm = raw_t if isinstance(raw_t := st.get("time"), dict) else {}
                pid = (
                    raw_pid
                    if isinstance(raw_pid := part.get("id"), str) and raw_pid
                    else None
                )
                cid = (
                    raw_cid
                    if isinstance(raw_cid := part.get("callID"), str) and raw_cid
                    else None
                )
                # SessionCompaction.prune re-emits completed parts; skip duplicates.
                if (pid is not None and f"id:{pid}" in seen_parts) or (
                    cid is not None
                    and tm.get("compacted") is not None
                    and f"call:{cid}" in seen_parts
                ):
                    continue
                if pid is not None:
                    seen_parts.add(f"id:{pid}")
                if cid is not None:
                    seen_parts.add(f"call:{cid}")
                tool = part.get("tool")
                if isinstance(tool, str):
                    for srv, pfx in ordered:
                        if tool.startswith(pfx):
                            tool = mcp_tool_name(self.name, srv, tool[len(pfx) :])
                            break
                raw_out = st.get("output")
                out = raw_out if isinstance(raw_out, str) else st.get("error")
                dur: float | None = None
                start_ms = base.finite_number(tm.get("start"))
                end_ms = base.finite_number(tm.get("end"))
                if (
                    start_ms is not None
                    and end_ms is not None
                    and end_ms >= start_ms
                    and (span_dur := base.valid_seconds((end_ms - start_ms) / 1000.0))
                    is not None
                ):
                    dur = span_dur
                    intervals.append((start_ms / 1000.0, end_ms / 1000.0))
                report.tool(tool, st.get("input"), out, duration_seconds=dur)
            elif etype == "step_finish" and isinstance(tok := part.get("tokens"), dict):
                usages.append(tok)
        if intervals:
            report.read_tool_seconds = partial(base.merge_intervals, intervals)
        elif not seen_tool and saw_ts and bool(report.transcript):
            report.read_tool_seconds = lambda: 0.0
        if usages:
            # input is non-cached; fold reasoning back into output_tokens.
            keys = ("input", ("output", "reasoning"))
            report.read_usage = partial(
                base.sum_usage, usages, keys, ("read", "write"), "cache"
            )
        # opencode echoes --variant into opencode.db unvalidated; read model only.
        if ctx is not None:
            if not self._has_wellknown_auth(ctx):
                report.read_mcp_servers = lambda: servers
            db = Path(ctx.isolated_home, self.data_home, "opencode.db")
            report.resolved_model = _db_model(db, session_id=session_id)
        elif session_id is not None:
            db = self.user_data_home() / "opencode.db"
            report.resolved_model = _db_model(db, session_id=session_id)
        return report

    _read_prompt = _read


def _db_model(db: Path, *, session_id: str | None = None) -> str | None:
    if not db.is_file():
        return None
    where = "WHERE session_id = ? " if session_id is not None else ""
    query = f"SELECT data FROM message {where}ORDER BY time_created DESC"
    params: tuple[str, ...] = (session_id,) if session_id is not None else ()
    planted = (_PLANTED_MODEL["providerID"], _PLANTED_MODEL["modelID"])
    with contextlib.suppress(sqlite3.Error, ValueError):
        uri = f"{db.resolve().as_uri()}?mode=ro"
        with contextlib.closing(sqlite3.connect(uri, uri=True, timeout=1.0)) as con:
            for (data,) in con.execute(query, params):
                info = base.json_dict(data) if isinstance(data, str) else None
                if not info or info.get("role") != "assistant":
                    continue
                if (info.get("providerID"), info.get("modelID")) == planted:
                    continue
                return base.qualified_model(info.get("providerID"), info.get("modelID"))
    return None


def _walk_files(
    root: Path, *, recursive: bool, suffixes: frozenset[str]
) -> Iterator[Path]:
    if not root.is_dir():
        return
    if not recursive:
        yield from (p for p in root.iterdir() if p.suffix in suffixes and p.is_file())
        return
    for parent, _, names in os.walk(root, followlinks=True):
        for n in names:
            if (p := Path(parent, n)).suffix in suffixes and p.is_file():
                yield p


def _resume_model(home: Path) -> str | None:
    cfg = OPENCODE_CONFIG.read(home)
    default = cfg.get("default_agent")
    agent = default.strip() if isinstance(default, str) and default.strip() else "build"
    for key in ("agent", "mode"):
        sec = cfg.get(key)
        entry = sec.get(agent) if isinstance(sec, dict) else None
        if isinstance(entry, dict) and _model_string(entry.get("model")):
            return None
    for dir_name in ("agent", "agents", "mode", "modes"):
        root, rec = home / dir_name, dir_name.startswith("agent")
        for path in _walk_files(root, recursive=rec, suffixes=_MD):
            with contextlib.suppress(OSError, UnicodeDecodeError):
                meta = frontmatter(path.read_text("utf-8-sig"))
                rel = path.relative_to(root).with_suffix("").as_posix()
                name = (
                    decl if isinstance(decl := meta.get("name"), str) and decl else rel
                )
                if name == agent and _model_string(meta.get("model")):
                    return None
    if configured := _model_string(cfg.get("model")):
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
    val = int(now.timestamp() * 1000) * 0x1000 + counter
    val = (~val if descending else val) & ((1 << 48) - 1)
    tail = "".join(secrets.choice(_ID_CHARS) for _ in range(14))
    return f"{prefix}_{val:012x}{tail}"


class _OpenCodeSession(history.SessionFormat):
    """OpenCode export JSON document for `opencode import`."""

    def __init__(self, version: Callable[[], str | None] = lambda: None) -> None:
        self._version = version

    def session_id(self, now: datetime) -> str:
        return _identifier("ses", now, 0, descending=True)

    def path(self, sess: history.Session) -> Path:
        return sess.config_dir / "planted" / f"{sess.id}.json"

    def header(self, sess: history.Session) -> dict:
        m = re.search(r"\d+\.\d+\.\d+\S*", self._version() or "")
        ver, ts = (
            (m[0] if m else "0.0.0"),
            {"created": sess.millis, "updated": sess.millis},
        )
        head = {"id": sess.id, "slug": "caliper-planted", "projectID": "global"}
        rest = {"directory": sess.cwd, "title": "caliper", "version": ver, "time": ts}
        return {**head, **rest}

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
        for cid, call in calls:
            inp = {"command": call.run, "description": call.run}
            st = {"status": "completed", "input": inp, "output": call.output}
            st |= {"title": call.run, "metadata": {}}
            parts.append({"type": "tool", "tool": "bash", "callID": cid, "state": st})
        info = {**_ASST_BASE, "tokens": _NO_TOKENS, **_PLANTED_MODEL, "finish": "stop"}
        return [{"info": info, "parts": parts}]

    def envelope(self, msg: dict, prev: dict | None, sess: history.Session) -> dict:
        idx, ms = (1 if prev is None else prev["_index"] + 1), sess.millis
        mid = _identifier("msg", sess.now, idx * 100)
        prev_user = prev["_user"] if prev else None
        info = {**msg["info"], "id": mid, "sessionID": sess.id, "time": {"created": ms}}
        if info["role"] == "assistant":
            if prev_user:
                info["parentID"] = prev_user
            info["path"] = {"cwd": sess.cwd, "root": sess.cwd}
            info["time"]["completed"] = ms
        parts = []
        for offset, raw in enumerate(msg["parts"], start=1):
            pid = _identifier("prt", sess.now, idx * 100 + offset)
            part: dict = {**raw, "id": pid, "sessionID": sess.id, "messageID": mid}
            if part["type"] == "tool":
                part["state"] = {**part["state"], "time": {"start": ms, "end": ms}}
            parts.append(part)
        last_user = mid if info["role"] == "user" else prev_user
        return {"info": info, "parts": parts, "_index": idx, "_user": last_user}

    def render(self, lines: list[dict]) -> str:
        header, *messages = lines
        body = [{"info": m["info"], "parts": m["parts"]} for m in messages]
        return json.dumps({"info": header, "messages": body})


OPENCODE_SESSION = _OpenCodeSession()
