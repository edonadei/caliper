from __future__ import annotations

import contextlib
import json
import re
import sys
import tempfile
from dataclasses import dataclass, field
from functools import partial
from pathlib import Path

from caliper.backends import mcp_tool_name
from caliper.chatgpt import LOGIN_COMMAND, RESOURCE, chatgpt_account
from caliper.harness import base, history
from caliper.harness.base import ConversationTurn, stream_events
from caliper.harness.cli_config import TOML, CliConfig
from caliper.harness.refusal import AUTH_MARKERS, ConfigSignal
from caliper.harness.user_layer import copy_user_tree
from caliper.schema.spec import PlantedShellCall

CODEX_APP_CLI = Path("/Applications/Codex.app/Contents/Resources/codex")
# Disables hosted apps/plugins in isolated & judge runs (docs/adr/0026).
NO_ACCOUNT_CONNECTORS = ("-c", "features.apps=false", "-c", "features.plugins=false")

# Caliper-owned ChatGPT plan provider (docs/adr/0039).
PLAN_TOKEN_ENV = "CALIPER_CHATGPT_ACCESS_TOKEN"
_P = "model_providers.caliper_chatgpt_plan"
_PLAN_OPTS = (
    'model_provider="caliper_chatgpt_plan"',
    f'{_P}.name="ChatGPT plan"',
    f'{_P}.base_url="{RESOURCE}"',
    f'{_P}.env_key="{PLAN_TOKEN_ENV}"',
    f'{_P}.wire_api="responses"',
    f"{_P}.requires_openai_auth=false",
    f"{_P}.supports_websockets=false",
)
CHATGPT_PLAN_PROVIDER = tuple(arg for opt in _PLAN_OPTS for arg in ("-c", opt))
PLAN_TOKEN_SLACK, PROMPT_TOKEN_LASTING, CODEX_APPS_SERVER = 60, 120, "codex_apps"

_CONN_KEYS = frozenset(
    {
        "model_provider",
        "model_providers",
        "cli_auth_credentials_store",
        "forced_login_method",
        "forced_chatgpt_workspace_id",
        "chatgpt_base_url",
        "openai_base_url",
    }
)
# Remote headers become static http_headers (docs/adr/0011); model dropped (0012).
CODEX_CONFIG = CliConfig(
    "config.toml",
    TOML,
    _CONN_KEYS,
    dropped_keys=frozenset({"model"}),
    entry=lambda srv: {
        ("http_headers" if k == "headers" else k): v for k, v in srv.entry().items()
    },
)

_LOGIN_SIGNALS = (
    ConfigSignal(
        rf"{AUTH_MARKERS}|401 unauthorized|api key|chatgpt account|sign in again",
        "Codex CLI cannot run with the current subscription/authentication "
        "configuration.\n\nCaliper uses `codex exec` for `--model codex` and does "
        "not fall back to the OpenAI API. The Codex CLI returned:\n  {text}\n\n"
        "Run `{login}` and verify `codex exec` works in your normal shell, then "
        "retry the eval. For API billing, configure the Codex CLI with an API key "
        "rather than selecting a separate backend.",
        login=True,
    ),
)
_PLAN_SIGNALS = (
    ConfigSignal(
        r"subscription_sharing_(?:user_not_eligible|unsupported_capability|route_not_supported)"
        r"|chatpass_v2_(?:scope_not_authorized|invalid_authorization_context)",
        "Your ChatGPT plan refused this codex run. The Codex CLI returned:\n"
        "  {text}\n\nSome codex features are not available on a plan login. "
        "Run `caliper logout chatgpt` to use your Codex CLI login instead.",
    ),
    ConfigSignal(
        rf"{AUTH_MARKERS}|401 unauthorized|subscription_sharing_invalid_user",
        "Codex could not run on your ChatGPT plan with caliper's login. The "
        "Codex CLI returned:\n  {text}\n\nRun `{login}`, then retry the eval.",
        login=True,
    ),
)
_MODEL_DETAILS = (
    "requires a newer version of Codex",
    "model is not supported",
    "model is not available",
)
_MODEL_RE = re.compile(
    r"requires a newer version of codex|model is not (?:supported|available)"
    r"|please upgrade to the latest app or cli"
)
_NON_TOOL_STDOUT_TYPES = frozenset(
    {"agent_message", "user_message", "reasoning", "todo_list", "error", "hook_prompt"}
)
_ROLLOUT_TOOL_TYPES = frozenset(
    {
        "CommandExecution",
        "McpToolCall",
        "FileChange",
        "WebSearch",
        "ImageView",
        "Extension",
        "SubAgentActivity",
    }
)


def _message(role: str, text: str) -> dict:
    kind = "input_text" if role == "user" else "output_text"
    return {"type": "message", "role": role, "content": [{"type": kind, "text": text}]}


class _CodexRollout(history.SessionFormat):
    def path(self, sess: history.Session) -> Path:
        rel = f"sessions/{sess.now:%Y/%m/%d}/rollout-{sess.stamp}-{sess.id}.jsonl"
        return sess.config_dir / rel

    def header(self, sess: history.Session) -> dict:
        ids = {"id": sess.id, "session_id": sess.id, "timestamp": sess.timestamp}
        src = {"cwd": sess.cwd, "originator": "caliper", "cli_version": ""}
        meta = {**ids, **src, "source": "exec", "model_provider": "openai"}
        return {"timestamp": sess.timestamp, "type": "session_meta", "payload": meta}

    def user(self, text: str) -> list[dict]:
        return [_message("user", text)]

    def skill(self, skill: history.PlantedSkill) -> list[dict]:
        mention = f"${skill.name} {skill.args}".rstrip()
        head = f"<skill>\n<name>{skill.name}</name>\n<path>{skill.skill_md}</path>"
        body = f"{head}\n{skill.text}\n</skill>"
        return [_message("user", mention), _message("user", body)]

    def assistant(
        self, text: str | None, calls: list[tuple[str, PlantedShellCall]]
    ) -> list[dict]:
        items = [_message("assistant", text)] if text else []
        for cid, call in calls:
            fn = {"type": "function_call", "name": "exec_command", "call_id": cid}
            out = {
                "type": "function_call_output",
                "call_id": cid,
                "output": call.output,
            }
            items += [{**fn, "arguments": json.dumps({"cmd": call.run})}, out]
        return items

    def envelope(self, msg: dict, prev: dict | None, sess: history.Session) -> dict:
        return {"timestamp": sess.timestamp, "type": "response_item", "payload": msg}


CODEX_ROLLOUT = _CodexRollout()


class CodexHarness(base.CliHarness):
    name = "codex"
    supports_mcp = True
    cli_config = CODEX_CONFIG
    config_home_env = "CODEX_HOME"
    config_home = ".codex"
    user_rules = ("AGENTS.md", "AGENTS.override.md")
    user_settings_files = ("config.toml",)
    cli_name = "codex"
    cli_path_env_var = "CODEX_CLI_PATH"
    login_args = ("login",)
    cli_unavailable_message = (
        "Codex CLI is not available for the `codex` backend.\n\n"
        "Caliper runs skills only through CLI agents. Install and authenticate "
        "the Codex CLI to run with `--model codex`. For API billing, configure "
        "the Codex CLI with an API key rather than selecting a separate backend."
    )
    cli_version_timeout = 5
    session_format = CODEX_ROLLOUT

    def __init__(self, model: str | None = None, effort: str | None = None) -> None:
        super().__init__(model, effort)
        account = chatgpt_account()
        self._plan_login = account if account.signed_in else None
        self.config_signals = _PLAN_SIGNALS if self._plan_login else _LOGIN_SIGNALS

    def cli_candidates(self) -> tuple[Path, ...]:
        return (CODEX_APP_CLI,)

    def seed_files(self, ctx: base.RunContext) -> list[Path]:
        return [] if self._plan_login else [self.attempt_config_home(ctx) / "auth.json"]

    def _prepare(self, ctx: base.RunContext) -> None:
        plugins = self.user_config_home() / "plugins"
        if ctx.user_customizations and plugins.is_dir():
            copy_user_tree(plugins, self.attempt_config_home(ctx) / "plugins")

    def _exec_argv(
        self,
        cli: str,
        model: str | None,
        flags: tuple[str, ...],
        tail: tuple[str, ...] = (),
    ) -> list[str]:
        cmd = [cli, "exec"]
        if self._effort:
            cmd += ["-c", f"model_reasoning_effort={json.dumps(self._effort)}"]
        cmd += ["--model", model] if model else []
        cmd += ["--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox"]
        plan = CHATGPT_PLAN_PROVIDER if self._plan_login else ()
        return [*cmd, "--color", "never", *flags, *plan, *tail, "-"]

    @staticmethod
    def _connector_overrides(ctx: base.RunContext) -> tuple[str, ...]:
        if not ctx.user_customizations:
            return NO_ACCOUNT_CONNECTORS
        if CODEX_APPS_SERVER in ctx.spec_mcp_names:
            return ("-c", "features.apps=false")
        return ()

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> base.CommandSpec:
        flags = ("--json", *self._connector_overrides(ctx))
        tail = ("resume", planted.id) if planted else ()
        return self._exec_argv(self._cli(), ctx.model, flags, tail), ctx.prompt, None

    def _plan_env(self, lasting: int) -> dict[str, str]:
        if self._plan_login is None:
            return {}
        return {PLAN_TOKEN_ENV: self._plan_login.access_token(lasting=lasting)}

    def _environment(self, ctx: base.RunContext) -> dict[str, str]:
        extra = self._plan_env(ctx.timeout + PLAN_TOKEN_SLACK)
        return self._isolated_env(ctx, extra=extra)

    def _read(self, proc: base.ProcessResult, ctx: base.RunContext) -> base.AgentReport:
        report, latest_usage = base.AgentReport(), None
        started: dict[str, tuple[float, dict]] = {}
        live_intervals: list[tuple[float, float]] = []
        turn_by_id: dict[str, ConversationTurn] = {}
        completed_tool_ids: set[str] = set()
        seen_tool = False
        events = (
            base.timed_stream_events(proc)
            if proc.stdout_lines is not None
            else ((None, ev) for ev in stream_events(proc.stdout))
        )
        for ts, ev in events:
            ts_f = base.finite_number(ts)
            etype, error = ev.get("type"), ev.get("error")
            if etype in ("error", "turn.failed") or isinstance(error, dict):
                msg = ev.get("message")
                if not isinstance(msg, str) and isinstance(error, dict):
                    msg = error.get("message")
                if isinstance(msg, str) and msg.strip():
                    report.cli_errors.append(msg.strip())
            if etype == "turn.completed" and isinstance(u := ev.get("usage"), dict):
                latest_usage = u
            if not isinstance(item := ev.get("item"), dict):
                continue
            if item.get("type") == "agent_message":
                if text := item.get("text", ""):
                    report.say(text)
            elif etype == "item.started" and _is_stdout_tool(item):
                seen_tool = True
                if isinstance(iid := item.get("id"), str) and iid and ts_f is not None:
                    started.setdefault(iid, (ts_f, item))
            elif etype == "item.completed" and _is_stdout_tool(item):
                seen_tool = True
                turn = _emit_codex_tool(report, self.name, item)
                if isinstance(iid := item.get("id"), str) and iid:
                    completed_tool_ids.add(iid)
                    turn_by_id[iid] = turn
                    if (
                        (entry := started.pop(iid, None)) is not None
                        and ts_f is not None
                        and ts_f >= entry[0]
                    ):
                        turn.duration_seconds = base.valid_seconds(ts_f - entry[0])
                        live_intervals.append((entry[0], ts_f))
        timed_out_open = False
        if (
            proc.timed_out
            and (end := base.finite_number(proc.end_monotonic)) is not None
        ):
            for start_ts, item in started.values():
                if end >= start_ts:
                    _emit_codex_tool(
                        report,
                        self.name,
                        item,
                        duration_seconds=end - start_ts,
                        with_result=False,
                    )
                    live_intervals.append((start_ts, end))
                    timed_out_open = True
        if latest_usage is not None:
            # OpenAI input_tokens includes cached_input_tokens; subtract to keep fields disjoint.
            report.read_usage = partial(
                base.sum_usage,
                [latest_usage],
                cache=("cached_input_tokens", None),
                subtract_cached=True,
            )
        home = self.attempt_config_home(ctx)
        rollout = _rollout_context(home)
        report.resolved_model, report.resolved_effort = rollout.model, rollout.effort
        # Keep epoch rollout intervals separate from monotonic live intervals.
        rollout_covers_all = not timed_out_open and (
            (bool(completed_tool_ids) and completed_tool_ids <= rollout.interval_ids)
            or (not completed_tool_ids and bool(rollout.intervals))
        )
        for iid, turn in turn_by_id.items():
            if (rdur := rollout.durations_by_id.get(iid)) is not None:
                turn.duration_seconds = rdur
        seen_tool |= rollout.tool_count > 0
        if rollout_covers_all:
            report.read_tool_seconds = partial(_rollout_tool_seconds, rollout)
        elif live_intervals:
            report.read_tool_seconds = partial(base.merge_intervals, live_intervals)
        elif rollout.intervals or rollout.fallback_durations:
            report.read_tool_seconds = partial(_rollout_tool_seconds, rollout)
        elif (
            not seen_tool
            and (proc.stdout_lines is not None or rollout.had_events)
            and bool(report.transcript)
        ):
            report.read_tool_seconds = lambda: 0.0
        report.read_mcp_servers = partial(_configured_servers, home)
        return report

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        codex = self._cli(required=True)
        with tempfile.NamedTemporaryFile(suffix=".txt", delete=False) as output_file:
            path = Path(output_file.name)
        flags = ("--output-last-message", str(path), *NO_ACCOUNT_CONNECTORS)
        argv = self._exec_argv(codex, model, flags)
        return base.PromptCall(
            argv,
            prompt,
            lambda proc: self._read_last_message(proc, path, prompt),
            lambda: path.unlink(missing_ok=True),
            cli_errors_only=True,
        )

    def _prompt_environment(self) -> dict[str, str]:
        return {**super()._prompt_environment(), **self._plan_env(PROMPT_TOKEN_LASTING)}

    def _read_last_message(
        self, proc: base.ProcessResult, path: Path, prompt: str
    ) -> base.AgentReport:
        saved = path.read_text("utf-8").strip() if path.exists() else ""
        raw = saved or proc.stdout.strip()
        if proc.returncode != 0:
            err = proc.stderr.replace(prompt.strip(), "")
            detail = _extract_codex_error(err) or _extract_codex_error(raw)
            return base.AgentReport(cli_errors=[detail] if detail else [])
        return base.AgentReport(
            [ConversationTurn("assistant", raw)] if raw else [],
            resolved_model=_codex_header_model(proc.stderr),
        )

    def login_command(self) -> list[str] | None:
        if self._plan_login is not None:
            return list(LOGIN_COMMAND)
        return super().login_command()

    def _diagnose(
        self, proc: base.ProcessResult, report: base.AgentReport, cli_text: str
    ) -> str | None:
        low = cli_text.lower()
        if _MODEL_RE.search(low):
            lines = [ln.strip() for ln in cli_text.splitlines() if ln.strip()]
            errs = [ln for ln in lines if ln.startswith("ERROR:")][:2]
            skip = ("stream error:", "ERROR:")
            hits = [
                ln
                for ln in lines
                if not ln.startswith(skip) and any(p in ln for p in _MODEL_DETAILS)
            ]
            picks = list(dict.fromkeys([*errs, *hits[:2]]))[:5]
            summary = "\n  ".join(picks) if picks else cli_text[:500]
            head = "Codex CLI cannot run the requested model with this account or installed version."
            hint = (
                "With no model named, the one Codex picks can come from your Codex config.\n\n"
                "If the `codex` in your shell is newer, set CODEX_CLI_PATH to it. Otherwise "
                "upgrade the Codex CLI or app, or pass a model this CLI and account support as "
                "`--model codex:<model>`, then retry the eval."
            )
            return self._cli_error(head, summary, hint)
        blocked = proc.returncode != 0 and "operation not permitted" in low
        if sys.platform == "darwin" and blocked:
            return (
                "Codex CLI was blocked by the operating system while running under Caliper.\n\n"
                f"The Codex CLI returned:\n  {cli_text}"
            )
        return None


def _configured_servers(codex_home: Path) -> set[str] | None:
    names = CODEX_CONFIG.servers(codex_home)
    raw = CODEX_CONFIG.read(codex_home).get("features")
    features = raw if isinstance(raw, dict) else {}
    if (auth := base.json_dict(codex_home / "auth.json")) and auth.get("tokens"):
        if features.get("plugins") is not False:
            return None
        if features.get("apps") is not False:
            names.add(CODEX_APPS_SERVER)
    return names


def _extract_codex_error(output: str) -> str | None:
    for raw in reversed(output.splitlines()):
        if not (line := raw.strip()):
            continue
        is_err = line.startswith("ERROR:")
        text = line.removeprefix("ERROR:").strip() if is_err else line
        payload = base.json_dict(text)
        err = payload.get("error") if payload else None
        if isinstance(err, dict) and isinstance(msg := err.get("message"), str) and msg:
            return f"codex judge failed: {msg}"
        if is_err:
            return f"codex judge failed: {text}"
    return None


def _codex_header_model(stderr: str) -> str | None:
    saw_banner = in_header = False
    for raw in stderr.splitlines():
        line = raw.strip()
        if not saw_banner:
            saw_banner = line.startswith("OpenAI Codex")
            continue
        if line == "--------":
            if in_header:
                break
            in_header = True
        elif in_header:
            if ":" not in line:
                break
            key, _, val = line.partition(":")
            if key.strip() == "model" and (model := val.strip()):
                return model
    return None


@dataclass
class _RolloutData:
    model: str | None = None
    effort: str | None = None
    intervals: list[tuple[float, float]] = field(default_factory=list)
    interval_ids: set[str] = field(default_factory=set)
    durations_by_id: dict[str, float] = field(default_factory=dict)
    fallback_durations: list[float] = field(default_factory=list)
    tool_count: int = 0
    had_events: bool = False


def _is_stdout_tool(item: dict) -> bool:
    itype = item.get("type")
    return not (isinstance(itype, str) and itype in _NON_TOOL_STDOUT_TYPES)


def _emit_codex_tool(
    report: base.AgentReport,
    backend: str,
    item: dict,
    *,
    duration_seconds: float | None = None,
    with_result: bool = True,
) -> ConversationTurn:
    status = f"status={item['status']}" if item.get("status") else None
    if item.get("type") == "command_execution":
        cmd = item.get("command", "")
        args = {"command": cmd} if cmd else {}
        text = f"[tool: shell] {cmd}"
        if not with_result:
            return report.tool(
                "shell", args, text=text, duration_seconds=duration_seconds
            )
        ec = item.get("exit_code")
        code = None if ec is None else f"exit_code={ec}"
        vals = (item.get("aggregated_output", ""), code, status)
        out = "\n".join(p for p in vals if p)
        return report.tool("shell", args, out, text, duration_seconds=duration_seconds)
    if item.get("server") and (tool := item.get("tool") or item.get("tool_name")):
        name = mcp_tool_name(backend, str(item["server"]), str(tool))
        raw_args = item.get("arguments")
        turn = report.tool(
            name,
            raw_args if isinstance(raw_args, dict) else item,
            duration_seconds=duration_seconds,
        )
        if with_result:
            res = (
                item["result"] if item.get("result") is not None else item.get("output")
            )
            raw = (v for v in (res, item.get("error") or None, status) if v is not None)
            if parts := [v if isinstance(v, str) else json.dumps(v) for v in raw]:
                report.tool_result("\n".join(parts))
        return turn
    return report.tool(
        str(item.get("type") or "tool"), item, duration_seconds=duration_seconds
    )


def _rollout_tool_seconds(rollout: _RolloutData) -> float:
    return base.merge_intervals(rollout.intervals) + sum(rollout.fallback_durations)


def _rust_duration_seconds(raw: object) -> float | None:
    if not isinstance(raw, dict):
        return None
    secs = base.finite_number(raw.get("secs"))
    nanos = base.finite_number(raw.get("nanos"))
    if secs is None or nanos is None or secs < 0 or nanos < 0:
        return None
    return base.valid_seconds(secs + nanos / 1e9)


def _is_subagent_rollout(events: list[dict]) -> bool:
    for ev in events:
        if ev.get("type") != "session_meta" or not isinstance(
            p := ev.get("payload"), dict
        ):
            continue
        if p.get("parent_thread_id"):
            return True
        src = p.get("source")
        if (isinstance(src, dict) and "subagent" in src) or src == "subagent":
            return True
    return False


def _rollout_context(config_home: Path) -> _RolloutData:
    data = _RolloutData()
    for rollout in sorted((config_home / "sessions").rglob("rollout-*.jsonl")):
        with contextlib.suppress(OSError, UnicodeDecodeError):
            events = list(base.stream_events(rollout.read_text("utf-8")))
            if _is_subagent_rollout(events):
                continue
            for ev in events:
                p = ev.get("payload")
                if not isinstance(p, dict):
                    continue
                etype = ev.get("type")
                if etype == "turn_context":
                    if isinstance(m := p.get("model"), str) and (m := m.strip()):
                        data.model = m
                    if isinstance(lvl := p.get("effort"), str) and lvl:
                        data.effort = lvl
                elif etype == "event_msg":
                    data.had_events = True
                    if p.get("type") != "item_completed":
                        continue
                    item = p.get("item")
                    if (
                        not isinstance(item, dict)
                        or item.get("type") not in _ROLLOUT_TOOL_TYPES
                    ):
                        continue
                    data.tool_count += 1
                    iid = item.get("id")
                    raw_s = (
                        p.get("started_at_ms")
                        if p.get("started_at_ms") is not None
                        else item.get("started_at_ms")
                    )
                    raw_e = (
                        p.get("completed_at_ms")
                        if p.get("completed_at_ms") is not None
                        else item.get("completed_at_ms")
                    )
                    s_ms = base.finite_number(raw_s)
                    e_ms = base.finite_number(raw_e)
                    if s_ms is not None and e_ms is not None and e_ms >= s_ms:
                        data.intervals.append((s_ms / 1000.0, e_ms / 1000.0))
                        if isinstance(iid, str) and iid:
                            data.interval_ids.add(iid)
                        dur = base.valid_seconds((e_ms - s_ms) / 1000.0)
                        if dur is not None and isinstance(iid, str) and iid:
                            data.durations_by_id[iid] = dur
                    elif (
                        dur := _rust_duration_seconds(item.get("duration"))
                    ) is not None:
                        data.fallback_durations.append(dur)
                        if isinstance(iid, str) and iid:
                            data.durations_by_id[iid] = dur
    return data
