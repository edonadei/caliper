from __future__ import annotations

import contextlib
import glob
import hashlib
import json
import logging
import os
import re
import shutil
import sys
import threading
import time
import unicodedata
import uuid
from datetime import datetime
from functools import partial
from pathlib import Path

from caliper.harness import base, history
from caliper.harness.base import stream_events
from caliper.harness.mcp import merge_user_servers, resolve_servers
from caliper.harness.refusal import ConfigSignal
from caliper.schema.spec import PlantedShellCall
from caliper.skills import frontmatter_name

_REFRESH_MS = 5 * 60 * 1000
_JS_ERRORS = ("TypeError:", "SyntaxError:", "ReferenceError:")
_CRASH_RE = re.compile(
    r"typeerror:|syntaxerror:|referenceerror:|node\.js v"
    r"|file:///opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/"
)
_host_refresh = threading.Lock()
# Blocks claude.ai connectors/sync in isolated & judge runs (docs/adr/0026).
NO_ACCOUNT_CONTENT = (
    "--strict-mcp-config",
    "--settings",
    '{"syncClaudeAiSkills":false,"syncClaudeAiPlugins":false}',
)


def preferred_nvm_node_bin() -> str | None:
    nvm = Path.home() / ".nvm/versions/node"
    nodes = nvm.glob("v*/bin/node") if nvm.exists() else ()
    pairs = []
    for node in nodes:
        m = re.fullmatch(r"v(\d+)\.(\d+)\.(\d+)", node.parent.parent.name)
        if m and int(m.group(1)) % 2 == 0:
            pairs.append((tuple(int(p) for p in m.groups()), node.parent))
    return str(max(pairs)[1]) if pairs else None


class _ClaudeSession(history.SessionFormat):
    call_prefix = "toolu_planted"

    def path(self, sess: history.Session) -> Path:
        slug = re.sub(r"[^A-Za-z0-9]", "-", sess.cwd)
        return sess.config_dir / "projects" / slug / f"{sess.id}.jsonl"

    def user(self, text: str) -> list[dict]:
        return [{"role": "user", "content": text}]

    def skill(self, skill: history.PlantedSkill) -> list[dict]:
        lines = [f"<command-name>/{skill.name}</command-name>"]
        if skill.args:
            lines.append(f"<command-args>{skill.args}</command-args>")
        base_dir = f"Base directory for this skill: {skill.skill_md.parent}"
        lines += ["", base_dir, "", skill.body]
        if skill.args:
            lines += ["", f"ARGUMENTS: {skill.args}"]
        return self.user("\n".join(lines))

    def assistant(
        self, text: str | None, calls: list[tuple[str, PlantedShellCall]]
    ) -> list[dict]:
        blocks: list[dict] = [{"type": "text", "text": text}] if text else []
        for tid, call in calls:
            cmd = {"command": call.run}
            blocks.append({"type": "tool_use", "id": tid, "name": "Bash", "input": cmd})
        msgs = [{"role": "assistant", "content": blocks}]
        if calls:
            res = [
                {"type": "tool_result", "tool_use_id": t, "content": c.output}
                for t, c in calls
            ]
            msgs.append({"role": "user", "content": res})
        return msgs

    def envelope(self, msg: dict, prev: dict | None, sess: history.Session) -> dict:
        pid = prev["uuid"] if prev else None
        head = {"type": msg["role"], "uuid": str(uuid.uuid4()), "parentUuid": pid}
        meta = {"sessionId": sess.id, "cwd": sess.cwd, "timestamp": sess.timestamp}
        return {**head, **meta, "message": msg}


CLAUDE_SESSION = _ClaudeSession()


class ClaudeCodeHarness(base.CliHarness):
    name = "claude-code"
    supports_mcp = True
    speaks_modern_mcp = True
    salvages_raw_stdout = False
    user_rules = ("CLAUDE.md",)
    user_settings_files = ("settings.json",)
    # Direct children only; skips ~/.claude/skills/synced/ cache (matches claude).
    recursive_user_skills = False
    skill_name_from_dir = True
    effort_setting = ("settings.json", "effortLevel")
    stderr_mode = "nonzero_empty"
    synced_skill_prefix = "anthropic-skills:"
    cli_name = "claude"
    login_args = ("auth", "login")
    activation_tool_names = frozenset({"Skill"})
    env_passthrough = (*base.CliHarness.env_passthrough, "CLAUDE_CODE_OAUTH_TOKEN")
    config_home_env = "CLAUDE_CONFIG_DIR"
    config_home = ".claude"
    exports_config_home = False  # docs/adr/0038
    session_format = CLAUDE_SESSION
    config_signals = (
        ConfigSignal(
            r"not logged in|please run /login|failed to authenticate"
            r"|oauth session expired|invalid api key|api error 401",
            "Claude Code is not logged in for the evaluation harness.\n\n"
            "caliper runs Claude Code in an isolated HOME so each attempt has no "
            "session history. The Claude CLI returned:\n  {text}\n\n"
            "Run `{login}` and retry the eval. If `claude -p 'Reply OK'` works in "
            "your normal shell but caliper still fails, the harness is not finding "
            "or copying the credential store that your Claude Code install uses.",
            login=True,
        ),
        ConfigSignal(
            r"does not have access to claude code|disabled claude subscription access"
            r"|use an anthropic api key instead",
            "Claude Code cannot run with the current account or organization "
            "configuration.\n\nThe Claude CLI returned:\n  {text}\n\n"
            "Your organization may have disabled Claude subscription access for "
            "Claude Code, or this account may not have Claude Code access. Use an "
            "Anthropic API key for eval runs, or ask your admin to enable Claude "
            "Code access for the account, then rerun caliper.",
        ),
    )

    def __init__(self, model: str | None = None, effort: str | None = None) -> None:
        super().__init__(model, effort)
        self._host_refresh_tried = False

    def _credentials_file(self, ctx: base.RunContext) -> Path:
        return self.attempt_config_home(ctx) / ".credentials.json"

    def seed_files(self, ctx: base.RunContext) -> list[Path]:
        files = [Path(ctx.isolated_home) / ".claude.json", self._credentials_file(ctx)]
        if ctx.user_customizations:
            files.append(self.attempt_config_home(ctx) / "settings.json")
        return files

    def user_path(self, isolated: Path, ctx: base.RunContext) -> Path:
        selected = self.selected_config_home()
        if selected and isolated == Path(ctx.isolated_home) / ".claude.json":
            return selected / ".claude.json"
        return super().user_path(isolated, ctx)

    def stage_plugins(self, ctx: base.RunContext) -> tuple[list[str], dict[str, str]]:
        target = self.attempt_config_home(ctx)
        current = registry = self.user_config_home() / "plugins/installed_plugins.json"
        if not registry.is_file():
            return [], {}
        selected: dict[str, list[dict]] = {}
        skills: dict[str, str] = {}
        log = logging.getLogger(__name__)

        def load(path: Path) -> dict:
            return json.loads(path.read_text("utf-8"))

        try:
            data = load(registry)
            cfg = target / "settings.json"
            enabled = load(cfg).get("enabledPlugins", {}) if cfg.exists() else {}
            for pid, entries in data["plugins"].items():
                if enabled.get(pid) is not True:
                    continue
                for entry in entries:
                    if entry.get("scope") != "user":
                        continue
                    src = Path(entry["installPath"])
                    if not src.exists():
                        msg = "Skipping Claude Code user plugin %s: installation %s is missing"
                        log.warning(msg, pid, src)
                        continue
                    dest = target / "plugins/cache" / str(len(selected)) / src.name
                    shutil.copytree(src, dest)
                    selected[pid] = [{**entry, "installPath": str(dest)}]
                    current = dest / ".claude-plugin/plugin.json"
                    meta = load(current) if current.exists() else {}
                    ns = meta.get("name", pid.split("@", 1)[0])
                    raw = meta.get("skills", [])
                    extra = [raw] if isinstance(raw, str) else raw
                    if not isinstance(ns, str) or not ns or not isinstance(extra, list):
                        raise ValueError("invalid plugin name or skills field")
                    for rel in (".", "skills", *extra):
                        if not isinstance(rel, str):
                            raise ValueError("plugin skills must be paths")
                        folder = dest / rel
                        direct = folder / "SKILL.md"
                        glob = [] if rel == "." else list(folder.glob("*/SKILL.md"))
                        for skill in [direct] if direct.is_file() else glob:
                            current = skill
                            name = (
                                frontmatter_name(skill.read_text("utf-8"))
                                or skill.parent.name
                            )
                            cmd = name if name.startswith(f"{ns}:") else f"{ns}:{name}"
                            skills[cmd] = str(skill)
                            if skill.is_relative_to(target):
                                skills[cmd] = skill.relative_to(target).as_posix()
                    current = registry
                    break
            out = target / "plugins/installed_plugins.json"
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_text(json.dumps({**data, "plugins": selected}), encoding="utf-8")
        except (OSError, ValueError, KeyError, TypeError, AttributeError) as exc:
            kind = "user plugins" if current == registry else "plugin metadata"
            msg = f"Cannot stage Claude Code {kind} from {current}: {exc}"
            raise base.HarnessConfigurationError(msg) from exc
        return [f"plugin:{pid}" for pid in selected], skills

    def _prepare(self, ctx: base.RunContext) -> None:
        creds = self._credentials_file(ctx)

        def oauth() -> tuple[dict, dict] | None:
            data = base.json_dict(creds)
            if data and isinstance(o := data.get("claudeAiOauth"), dict):
                return data, o
            return None

        def reseed() -> None:
            if sys.platform == "darwin" and self._seed_credentials_from_keychain(creds):
                return
            if (src := self.user_path(creds, ctx)).exists():
                shutil.copy2(src, creds)

        def expiring() -> bool:
            pair = oauth()
            exp = pair[1].get("expiresAt") if pair else None
            limit = time.time() * 1000 + _REFRESH_MS
            return isinstance(exp, (int, float)) and exp < limit

        if sys.platform == "darwin":  # #180: Keychain beats stale file
            self._seed_credentials_from_keychain(creds)
        if expiring() and not self._host_refresh_tried:  # #324
            with _host_refresh:
                reseed()
                if expiring() and not self._host_refresh_tried:
                    self._host_refresh_tried = True
                    self.run_prompt("Reply OK", model=ctx.model, cwd=ctx.workdir)
                    reseed()
        if (pair := oauth()) and "refreshToken" in pair[1]:
            del pair[1]["refreshToken"]
            creds.write_text(json.dumps(pair[0]), encoding="utf-8")
        if ctx.user_customizations and ctx.spec_mcp_names:
            self._drop_shadowed_user_servers(ctx)

    def _drop_shadowed_user_servers(self, ctx: base.RunContext) -> None:
        path = Path(ctx.isolated_home) / ".claude.json"
        cfg = base.json_dict(path)
        if not cfg or not isinstance(srvs := cfg.get("mcpServers"), dict):
            return
        if (kept := merge_user_servers(srvs, {}, ctx)) != srvs:
            cfg["mcpServers"] = kept
            path.write_text(json.dumps(cfg, indent=2), encoding="utf-8")

    def _claude_argv(
        self, fmt: str, prompt: str, model: str | None, extra: list[str]
    ) -> list[str]:
        flags = self._model_flags(model)
        return ["claude", "-p", "--output-format", fmt, *extra, *flags, "--", prompt]

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> base.CommandSpec:
        servers = {
            name: ({"type": srv.type, **srv.entry()} if srv.is_remote else srv.entry())
            for name, srv in resolve_servers(ctx.mcp_servers or {}).items()
        }
        mcp_file = Path(ctx.isolated_home) / ".caliper-mcp.json"
        base.write_private(mcp_file, json.dumps({"mcpServers": servers}))
        extra = ["--verbose", "--dangerously-skip-permissions"]
        extra += ["--mcp-config", str(mcp_file)]
        extra += () if ctx.user_customizations else NO_ACCOUNT_CONTENT
        extra += ["--resume", planted.id] if planted else ()
        cmd = self._claude_argv("stream-json", ctx.prompt, ctx.model, extra)
        return cmd, None, lambda: mcp_file.unlink(missing_ok=True)

    def _environment(self, ctx: base.RunContext) -> dict[str, str]:
        env = self._isolated_env(ctx)
        if not self._credentials_file(ctx).exists():
            self._passthrough(env, ("ANTHROPIC_API_KEY", "OPENAI_API_KEY"))
        return env

    def _path_prefixes(self) -> list[str]:
        prefixes = [nvm] if (nvm := preferred_nvm_node_bin()) else []
        if sys.platform == "darwin":
            dirs = ("/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin")
            prefixes += [p for p in dirs if Path(p).is_dir()]
        return prefixes

    def _diagnose(
        self, proc: base.ProcessResult, report: base.AgentReport, cli_text: str
    ) -> str | None:
        if report.api_error_status == 404:
            part = f" '{self._model}'" if self._model else ""
            head = f"Claude Code cannot run the requested model{part}."
            hint = (
                "Pass `--model claude-code:<model>` with a model this account can use, "
                "or `--model claude-code` for the CLI default, then retry the eval."
            )
            said = next(iter(report.cli_errors), cli_text)
            return self._cli_error(head, said, hint)
        if proc.returncode == 0:
            return None
        low = cli_text.lower()
        if "claude-code/cli.js" in low and _CRASH_RE.search(low):
            lines = [raw.strip() for raw in cli_text.splitlines() if raw.strip()]
            err = next((ln for ln in lines if ln.startswith(_JS_ERRORS)), None)
            node = next((ln for ln in lines if ln.startswith("Node.js ")), None)
            stack = [ln for ln in lines if "claude-code/cli.js:" in ln]
            raw = (stack[0] if stack else None, err, node, *stack[1:4])
            picks = list(dict.fromkeys(x for x in raw if x))
            fb = re.sub(r"\s+", " ", cli_text).strip()[:500]
            summary = "\n  ".join(picks[:6]) if picks else fb
            head = (
                "Claude Code exited before the eval attempt could run because the "
                "Claude CLI crashed during startup."
            )
            hint = (
                "Fix the local Claude Code CLI or Node.js runtime, then rerun caliper. "
                "You can confirm the same failure outside caliper with "
                "`claude --version` or `claude -p 'Reply OK'`."
            )
            return self._cli_error(head, summary, hint)
        if "api key" in low and "anthropic" in low:
            return (
                "Claude Code exited before the eval attempt could run because it could "
                f"not resolve Anthropic authentication.\n\nThe Claude CLI returned:\n  {cli_text}\n\n"
                "Set `ANTHROPIC_API_KEY` or complete Claude Code login, then rerun caliper."
            )
        return None

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        argv = self._claude_argv("json", prompt, model, list(NO_ACCOUNT_CONTENT))
        return base.PromptCall(argv)

    def _spawn_path(self, *, prompt: bool = False) -> str | None:
        if prompt:
            return self._prompt_environment().get("PATH")
        return os.pathsep.join([*self._path_prefixes(), os.environ.get("PATH", "")])

    def _prompt_environment(self) -> dict[str, str]:
        env = dict(os.environ)
        if nvm := preferred_nvm_node_bin():
            env["PATH"] = nvm + os.pathsep + env.get("PATH", "")
        return env

    def _read_prompt(self, proc: base.ProcessResult) -> base.AgentReport:
        report = self._read(proc)
        if not report.answer and proc.returncode == 0:
            report.final_output = proc.stdout.strip()
        env = base.json_dict(proc.stdout.strip())
        if env and isinstance(usage := env.get("modelUsage"), dict) and usage:
            report.resolved_model = next(iter(usage))
        return report

    def _seed_credentials_from_keychain(self, dst: Path) -> bool:
        service = "Claude Code-credentials"
        if cfg_dir := os.environ.get(self.config_home_env or "", ""):
            digest = hashlib.sha256(unicodedata.normalize("NFC", cfg_dir).encode())
            service = f"{service}-{digest.hexdigest()[:8]}"
        cmd = ["security", "find-generic-password", "-s", service, "-w"]
        if out := self._capture_output(cmd, timeout=5):
            base.write_private(dst, out)
        return bool(out)

    def _read(
        self, proc: base.ProcessResult, ctx: base.RunContext | None = None
    ) -> base.AgentReport:
        report, init, first_result = base.AgentReport(), None, None
        session_id: str | None = None
        pending: dict[str, tuple[float | None, base.ConversationTurn, bool]] = {}
        turns_by_id: dict[str, base.ConversationTurn] = {}
        top_intervals: list[tuple[float, float]] = []
        seen_top_tool = False
        events = (
            base.timed_stream_events(proc)
            if proc.stdout_lines is not None
            else ((None, ev) for ev in stream_events(proc.stdout))
        )
        for ts, ev in events:
            ts_f = base.finite_number(ts)
            if session_id is None:
                raw_sid = ev.get("session_id") or ev.get("sessionId")
                if isinstance(raw_sid, str) and raw_sid:
                    session_id = raw_sid
            etype = ev.get("type", "")
            is_top = ev.get("parent_tool_use_id") is None
            if etype == "system" and ev.get("subtype") == "init":
                init = init or ev
            elif etype == "assistant":
                msg = ev.get("message")
                content = msg.get("content", []) if isinstance(msg, dict) else []
                for blk in content if isinstance(content, list) else ():
                    if not isinstance(blk, dict):
                        continue
                    if (btype := blk.get("type")) == "text":
                        report.say(blk["text"], final=False)
                    elif btype == "tool_use":
                        turn = report.tool(blk.get("name"), blk.get("input"))
                        seen_top_tool |= is_top
                        if isinstance(tid := blk.get("id"), str) and tid:
                            pending.setdefault(tid, (ts_f, turn, is_top))
                            turns_by_id.setdefault(tid, turn)
            elif etype in ("user", "tool_result"):
                msg = ev.get("message")
                raw_c = msg.get("content") if isinstance(msg, dict) else None
                blocks = [ev] if etype == "tool_result" else raw_c
                for blk in blocks if isinstance(blocks, list) else ():
                    if not (isinstance(blk, dict) and blk.get("type") == "tool_result"):
                        continue
                    val = blk.get("content")
                    if isinstance(val, list):
                        parts = (c.get("text", "") for c in val if isinstance(c, dict))
                        val = " ".join(parts)
                    report.tool_result(val)
                    tid = blk.get("tool_use_id")
                    if (
                        isinstance(tid, str)
                        and (entry := pending.pop(tid, None)) is not None
                    ):
                        start_ts, turn, entry_top = entry
                        if (
                            start_ts is not None
                            and ts_f is not None
                            and ts_f >= start_ts
                        ):
                            turn.duration_seconds = base.valid_seconds(ts_f - start_ts)
                            if entry_top:
                                top_intervals.append((start_ts, ts_f))
            elif etype == "result":
                report.final_output = res = ev.get("result", "")
                first_result = first_result or ev
                is_err, st = bool(ev.get("is_error")), ev.get("api_error_status")
                code = st if is_err and isinstance(st, int) else None
                report.api_error_status = code
                if is_err:
                    msg = res.strip() if isinstance(res, str) else ""
                    if code is not None:
                        msg = f"API error {code}: {msg}".strip()
                    if msg:
                        report.cli_errors.append(msg)
        if (
            proc.timed_out
            and (end := base.finite_number(proc.end_monotonic)) is not None
        ):
            for start_ts, turn, entry_top in pending.values():
                if start_ts is not None and end >= start_ts:
                    turn.duration_seconds = base.valid_seconds(end - start_ts)
                    if entry_top:
                        top_intervals.append((start_ts, end))
        session_had_ts = False
        if proc.stdout_lines is None and ctx is not None and session_id is not None:
            sess_intervals, sess_seen_top, session_had_ts = _session_jsonl_timing(
                self.attempt_config_home(ctx), session_id, turns_by_id
            )
            top_intervals.extend(sess_intervals)
            seen_top_tool |= sess_seen_top
        parsed_ok = bool(report.transcript) or (
            first_result is not None and not first_result.get("is_error")
        )
        if top_intervals:
            report.read_tool_seconds = partial(base.merge_intervals, top_intervals)
        elif (
            not seen_top_tool
            and (proc.stdout_lines is not None or session_had_ts)
            and parsed_ok
        ):
            report.read_tool_seconds = lambda: 0.0
        if first_result and isinstance(u := first_result.get("usage"), dict):
            cache = ("cache_read_input_tokens", "cache_creation_input_tokens")
            report.read_usage = partial(base.sum_usage, [u], cache=cache)
        if init is not None:
            if isinstance(srvs := init.get("mcp_servers"), list):
                names = [
                    s["name"]
                    for s in srvs
                    if isinstance(s, dict)
                    and isinstance(s.get("name"), str)
                    and s.get("status") != "disabled"
                ]
                report.read_mcp_servers = lambda: names
            if isinstance(skills := init.get("skills"), list):
                report.exposed_skills = [s for s in skills if isinstance(s, str)]
        return report


_ISO_FRAC_RE = re.compile(r"(\d{2}:\d{2}:\d{2})\.(\d+)")


def _normalize_iso(raw: str) -> str:
    # Python 3.10 fromisoformat only accepts 3 or 6 fractional digits and no Z.
    normalized = f"{raw[:-1]}+00:00" if raw.endswith(("Z", "z")) else raw
    return _ISO_FRAC_RE.sub(
        lambda m: f"{m[1]}.{m[2][:6].ljust(6, '0')}", normalized, count=1
    )


def _iso_epoch(raw: object) -> float | None:
    if not isinstance(raw, str) or not raw:
        return None
    with contextlib.suppress(ValueError):
        ts = datetime.fromisoformat(_normalize_iso(raw)).timestamp()
        return base.finite_number(ts)
    return None


def _session_jsonl_timing(
    config_home: Path,
    session_id: str,
    turns_by_id: dict[str, base.ConversationTurn],
) -> tuple[list[tuple[float, float]], bool, bool]:
    """Read tool intervals from a persisted Claude session JSONL when untimed."""
    projects = config_home / "projects"
    if (
        not projects.is_dir()
        or Path(session_id).name != session_id
        or session_id in (".", "..")
    ):
        return [], False, False
    matches = sorted(projects.glob(f"*/{glob.escape(session_id)}.jsonl"))
    if not matches:
        return [], False, False
    pending: dict[str, tuple[float, bool]] = {}
    intervals: list[tuple[float, float]] = []
    seen_top = had_ts = False
    for path in matches:
        with contextlib.suppress(OSError, UnicodeDecodeError):
            for ev in base.stream_events(path.read_text("utf-8")):
                row_ts = _iso_epoch(ev.get("timestamp"))
                if row_ts is not None:
                    had_ts = True
                etype = ev.get("type")
                msg = ev.get("message")
                content = msg.get("content") if isinstance(msg, dict) else None
                if not isinstance(content, list):
                    continue
                if etype == "assistant":
                    is_top = (
                        not ev.get("isSidechain")
                        and ev.get("parent_tool_use_id") is None
                        and ev.get("parentToolUseId") is None
                    )
                    for blk in content:
                        if not (
                            isinstance(blk, dict) and blk.get("type") == "tool_use"
                        ):
                            continue
                        tid = blk.get("id")
                        if isinstance(tid, str) and tid.startswith(
                            _ClaudeSession.call_prefix
                        ):
                            continue
                        seen_top |= is_top
                        if isinstance(tid, str) and tid and row_ts is not None:
                            pending.setdefault(tid, (row_ts, is_top))
                elif etype == "user":
                    for blk in content:
                        if not (
                            isinstance(blk, dict) and blk.get("type") == "tool_result"
                        ):
                            continue
                        tid = blk.get("tool_use_id")
                        if (
                            isinstance(tid, str)
                            and (entry := pending.pop(tid, None)) is not None
                            and row_ts is not None
                        ):
                            start_ts, entry_top = entry
                            if row_ts >= start_ts:
                                dur = base.valid_seconds(row_ts - start_ts)
                                if (
                                    turn := turns_by_id.get(tid)
                                ) is not None and turn.duration_seconds is None:
                                    turn.duration_seconds = dur
                                if entry_top:
                                    intervals.append((start_ts, row_ts))
    return intervals, seen_top, had_ts
