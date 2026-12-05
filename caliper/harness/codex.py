from __future__ import annotations

import contextlib
import json
import sys
import tempfile
from functools import partial
from pathlib import Path

from caliper.backends import mcp_tool_name
from caliper.chatgpt import LOGIN_COMMAND, RESOURCE, chatgpt_account
from caliper.harness import base, history
from caliper.harness.base import ConversationTurn, stream_events
from caliper.harness.cli_config import TOML, CliConfig
from caliper.harness.refusal import AUTH_MARKERS, ConfigSignal
from caliper.harness.user_layer import copy_user_tree
from caliper.schema.results import TokenUsage
from caliper.schema.spec import PlantedShellCall

CODEX_APP_CLI = Path("/Applications/Codex.app/Contents/Resources/codex")
# Disables hosted apps/plugins in isolated & judge runs (docs/adr/0026).
NO_ACCOUNT_CONNECTORS = ("-c", "features.apps=false", "-c", "features.plugins=false")

# Caliper-owned ChatGPT plan provider (docs/adr/0039).
PLAN_TOKEN_ENV = "CALIPER_CHATGPT_ACCESS_TOKEN"
_PLAN = "model_providers.caliper_chatgpt_plan"
_PLAN_OPTS = (
    'model_provider="caliper_chatgpt_plan"',
    f'{_PLAN}.name="ChatGPT plan"',
    f'{_PLAN}.base_url="{RESOURCE}"',
    f'{_PLAN}.env_key="{PLAN_TOKEN_ENV}"',
    f'{_PLAN}.wire_api="responses"',
    f"{_PLAN}.requires_openai_auth=false",
    f"{_PLAN}.supports_websockets=false",
)
CHATGPT_PLAN_PROVIDER = tuple(arg for opt in _PLAN_OPTS for arg in ("-c", opt))
PLAN_TOKEN_SLACK = 60
PROMPT_TOKEN_LASTING = 120
CODEX_APPS_SERVER = "codex_apps"

CODEX_CONFIG = CliConfig(
    path="config.toml",
    codec=TOML,
    connection_keys=frozenset(
        {
            "model_provider",
            "model_providers",
            "cli_auth_credentials_store",
            "forced_login_method",
            "forced_chatgpt_workspace_id",
            "chatgpt_base_url",
            "openai_base_url",
        }
    ),
    dropped_keys=frozenset({"model"}),  # docs/adr/0012
    # Remote headers become static http_headers (docs/adr/0011).
    entry=lambda srv: {
        ("http_headers" if k == "headers" else k): v for k, v in srv.entry().items()
    },
)

_CODEX_LOGIN_SIGNALS = (
    ConfigSignal(
        (
            *AUTH_MARKERS,
            "401 unauthorized",
            "api key",
            "chatgpt account",
            "sign in again",
        ),
        "Codex CLI cannot run with the current subscription/authentication "
        "configuration.\n\nCaliper uses `codex exec` for `--model codex` and does "
        "not fall back to the OpenAI API. The Codex CLI returned:\n  {text}\n\n"
        "Run `{login}` and verify `codex exec` works in your normal shell, then "
        "retry the eval. For API billing, configure the Codex CLI with an API key "
        "rather than selecting a separate backend.",
        login=True,
    ),
)

_PLAN_LOGIN_SIGNALS = (
    ConfigSignal(
        (
            "subscription_sharing_user_not_eligible",
            "subscription_sharing_unsupported_capability",
            "subscription_sharing_route_not_supported",
            "chatpass_v2_scope_not_authorized",
            "chatpass_v2_invalid_authorization_context",
        ),
        "Your ChatGPT plan refused this codex run. The Codex CLI returned:\n"
        "  {text}\n\nSome codex features are not available on a plan login. "
        "Run `caliper logout chatgpt` to use your Codex CLI login instead.",
    ),
    ConfigSignal(
        (*AUTH_MARKERS, "401 unauthorized", "subscription_sharing_invalid_user"),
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
_MODEL_MARKERS = (
    *(text.lower() for text in _MODEL_DETAILS),
    "please upgrade to the latest app or cli",
)


def _message(role: str, text: str) -> dict:
    kind = "input_text" if role == "user" else "output_text"
    return {"type": "message", "role": role, "content": [{"type": kind, "text": text}]}


class _CodexRollout(history.SessionFormat):
    def path(self, session: history.Session) -> Path:
        day = session.now.strftime("%Y/%m/%d")
        stamp = session.now.strftime("%Y-%m-%dT%H-%M-%S")
        return session.config_dir / f"sessions/{day}/rollout-{stamp}-{session.id}.jsonl"

    def header(self, session: history.Session) -> dict:
        meta = {
            "id": session.id,
            "session_id": session.id,
            "timestamp": session.timestamp,
            "cwd": session.cwd,
            "originator": "caliper",
            "cli_version": "",
            "source": "exec",
            "model_provider": "openai",
        }
        return {"timestamp": session.timestamp, "type": "session_meta", "payload": meta}

    def user(self, text: str) -> list[dict]:
        return [_message("user", text)]

    def skill(self, skill: history.PlantedSkill) -> list[dict]:
        mention = f"${skill.name} {skill.args}".rstrip()
        head = f"<skill>\n<name>{skill.name}</name>\n<path>{skill.skill_md}</path>"
        return [
            _message("user", mention),
            _message("user", f"{head}\n{skill.text}\n</skill>"),
        ]

    def assistant(
        self, text: str | None, calls: list[tuple[str, PlantedShellCall]]
    ) -> list[dict]:
        items = [_message("assistant", text)] if text else []
        for cid, call in calls:
            fn = {"type": "function_call", "name": "exec_command", "call_id": cid}
            fn["arguments"] = json.dumps({"cmd": call.run})
            out = {
                "type": "function_call_output",
                "call_id": cid,
                "output": call.output,
            }
            items += [fn, out]
        return items

    def envelope(
        self, message: dict, previous: dict | None, session: history.Session
    ) -> dict:
        head = {"timestamp": session.timestamp, "type": "response_item"}
        return {**head, "payload": message}


CODEX_ROLLOUT = _CodexRollout()


class CodexHarness(base.CliHarness):
    supports_mcp = True
    cli_config = CODEX_CONFIG
    config_home_env = "CODEX_HOME"
    config_home = ".codex"
    user_rules = ("AGENTS.md", "AGENTS.override.md")
    user_settings_file = "config.toml"
    cli_name = "codex"
    cli_path_env_var = "CODEX_CLI_PATH"
    cli_unavailable_message = (
        "Codex CLI is not available for the `codex` backend.\n\n"
        "Caliper runs skills only through CLI agents. Install and authenticate "
        "the Codex CLI to run with `--model codex`. For API billing, configure "
        "the Codex CLI with an API key rather than selecting a separate backend."
    )
    cli_version_timeout = 5
    session_format = CODEX_ROLLOUT
    name = "codex"

    def __init__(self, model: str | None = None, effort: str | None = None) -> None:
        super().__init__(model, effort)
        account = chatgpt_account()
        self._plan_login = account if account.signed_in else None

    @property
    def config_signals(self) -> tuple[ConfigSignal, ...]:
        return _PLAN_LOGIN_SIGNALS if self._plan_login else _CODEX_LOGIN_SIGNALS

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
        codex: str,
        model: str | None,
        flags: tuple[str, ...],
        tail: tuple[str, ...] = (),
    ) -> list[str]:
        cmd = [codex, "exec"]
        if self._effort:
            cmd += ["-c", f"model_reasoning_effort={json.dumps(self._effort)}"]
        if model:
            cmd += ["--model", model]
        cmd += ["--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox"]
        plan = CHATGPT_PLAN_PROVIDER if self._plan_login else ()
        return [*cmd, "--color", "never", *flags, *plan, *tail, "-"]

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> base.CommandSpec:
        flags = ("--json", *self._connector_overrides(ctx))
        tail = ("resume", planted.id) if planted else ()
        cmd = self._exec_argv(self.cli_path() or "codex", ctx.model, flags, tail)
        return cmd, ctx.prompt, None

    @staticmethod
    def _connector_overrides(ctx: base.RunContext) -> tuple[str, ...]:
        if not ctx.user_customizations:
            return NO_ACCOUNT_CONNECTORS
        if CODEX_APPS_SERVER in ctx.spec_mcp_names:
            return ("-c", "features.apps=false")
        return ()

    def _plan_env(self, lasting: int) -> dict[str, str]:
        if self._plan_login is None:
            return {}
        return {PLAN_TOKEN_ENV: self._plan_login.access_token(lasting=lasting)}

    def _environment(self, ctx: base.RunContext) -> dict[str, str]:
        extra = self._plan_env(ctx.timeout + PLAN_TOKEN_SLACK)
        return self._isolated_env(ctx, extra=extra)

    def _read(self, proc: base.ProcessResult, ctx: base.RunContext) -> base.AgentReport:
        report = base.AgentReport()
        latest_usage: dict | None = None
        for event in stream_events(proc.stdout):
            etype, error = event.get("type"), event.get("error")
            if etype in ("error", "turn.failed") or isinstance(error, dict):
                msg = event.get("message")
                if not isinstance(msg, str) and isinstance(error, dict):
                    msg = error.get("message")
                if isinstance(msg, str) and msg.strip():
                    report.cli_errors.append(msg.strip())
            if etype == "turn.completed" and isinstance(u := event.get("usage"), dict):
                latest_usage = u
            if not isinstance(item := event.get("item"), dict):
                continue
            if item.get("type") == "agent_message":
                if text := item.get("text", ""):
                    report.transcript.append(ConversationTurn("assistant", text))
                    report.final_output = text
            elif etype == "item.completed":
                report.transcript.extend(self._item_turns(item))
        if latest_usage is not None:
            report.read_usage = partial(_usage, latest_usage)
        home = self.attempt_config_home(ctx)
        report.resolved_effort = _rollout_effort(home)
        report.read_mcp_servers = partial(_configured_servers, home)
        return report

    def _item_turns(self, item: dict) -> list[ConversationTurn]:
        status = f"status={item['status']}" if item.get("status") else None
        if item.get("type") == "command_execution":
            cmd, exit_code = item.get("command", ""), item.get("exit_code")
            code = None if exit_code is None else f"exit_code={exit_code}"
            parts = [p for p in (item.get("aggregated_output", ""), code, status) if p]
            args = {"command": cmd} if cmd else {}
            use = ConversationTurn.tool_use("shell", args, f"[tool: shell] {cmd}")
            return [use, ConversationTurn.tool_result("\n".join(parts))]
        if item.get("server") and (tool := item.get("tool") or item.get("tool_name")):
            name = mcp_tool_name(self.name, str(item["server"]), str(tool))
            raw_args = item.get("arguments")
            args = raw_args if isinstance(raw_args, dict) else item
            turns = [ConversationTurn.tool_use(name, args)]
            res = item.get("result")
            res = item.get("output") if res is None else res
            raw = (res, item.get("error") or None, status)
            parts = [
                v if isinstance(v, str) else json.dumps(v) for v in raw if v is not None
            ]
            if parts:
                turns.append(ConversationTurn.tool_result("\n".join(parts)))
            return turns
        return [ConversationTurn.tool_use(str(item.get("type") or "tool"), item)]

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        if not (codex := self.cli_path()):
            raise base.HarnessConfigurationError("codex CLI not found")
        with tempfile.NamedTemporaryFile(suffix=".txt", delete=False) as output_file:
            output_path = Path(output_file.name)
        flags = ("--output-last-message", str(output_path), *NO_ACCOUNT_CONNECTORS)
        return base.PromptCall(
            self._exec_argv(codex, model, flags),
            stdin=prompt,
            read=lambda proc: self._read_last_message(proc, output_path, prompt),
            cleanup=lambda: output_path.unlink(missing_ok=True),
        )

    def _prompt_environment(self) -> dict[str, str]:
        return {**super()._prompt_environment(), **self._plan_env(PROMPT_TOKEN_LASTING)}

    def _prompt_cli_text(
        self, proc: base.ProcessResult, report: base.AgentReport
    ) -> str:
        return "\n".join(report.cli_errors)

    def _read_last_message(
        self, proc: base.ProcessResult, output_path: Path, prompt: str
    ) -> base.AgentReport:
        file_text = ""
        if output_path.exists():
            file_text = output_path.read_text(encoding="utf-8").strip()
        raw = file_text or proc.stdout.strip()
        if proc.returncode != 0:
            stderr = proc.stderr.replace(prompt.strip(), "")
            detail = _extract_codex_error(stderr) or _extract_codex_error(raw)
            return base.AgentReport(cli_errors=[detail] if detail else [])
        return base.AgentReport([ConversationTurn("assistant", raw)] if raw else [])

    def login_command(self) -> list[str]:
        if self._plan_login is not None:
            return list(LOGIN_COMMAND)
        return [self.cli_path() or "codex", "login"]

    def _diagnose(
        self, proc: base.ProcessResult, report: base.AgentReport, cli_text: str
    ) -> str | None:
        lowered = cli_text.lower()
        if any(marker in lowered for marker in _MODEL_MARKERS):
            lines = [line.strip() for line in cli_text.splitlines() if line.strip()]
            errs = [line for line in lines if line.startswith("ERROR:")][:2]
            details = [
                line
                for line in lines
                if any(pat in line for pat in _MODEL_DETAILS)
                and not line.startswith(("stream error:", "ERROR:"))
            ][:2]
            picks = list(dict.fromkeys([*errs, *details]))[:5]
            summary = "\n  ".join(picks) if picks else cli_text[:500]
            return (
                "Codex CLI cannot run the requested model with this account or "
                f"installed version.\n\nCaliper ran {{cli}}, which returned:\n"
                f"  {summary}\n\nWith no model named, the one Codex picks can come "
                "from your Codex config.\n\nIf the `codex` in your shell is newer, "
                "set CODEX_CLI_PATH to it. Otherwise upgrade the Codex CLI or app, "
                "or pass a model this CLI and account support as `--model "
                "codex:<model>`, then retry the eval."
            )
        if (
            sys.platform == "darwin"
            and proc.returncode != 0
            and "operation not permitted" in lowered
        ):
            return (
                "Codex CLI was blocked by the operating system while running under "
                f"Caliper.\n\nThe Codex CLI returned:\n  {cli_text}"
            )
        return None


def _usage(usage: dict) -> TokenUsage:
    # OpenAI input_tokens includes cached_input_tokens; subtract to keep fields disjoint.
    raw_input, cached = usage.get("input_tokens"), usage.get("cached_input_tokens")
    return TokenUsage(
        input_tokens=None if raw_input is None else raw_input - (cached or 0),
        output_tokens=usage.get("output_tokens"),
        cache_read_tokens=cached,
        cache_creation_tokens=None,
    )


def _configured_servers(codex_home: Path) -> set[str] | None:
    names = CODEX_CONFIG.servers(codex_home)
    features = CODEX_CONFIG.read(codex_home).get("features")
    features = features if isinstance(features, dict) else {}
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
        msg = err.get("message") if isinstance(err, dict) else None
        if isinstance(msg, str) and msg:
            return f"codex judge failed: {msg}"
        if is_err:
            return f"codex judge failed: {text}"
    return None


def _rollout_effort(config_home: Path) -> str | None:
    effort = None
    for rollout in sorted((config_home / "sessions").rglob("rollout-*.jsonl")):
        with contextlib.suppress(OSError):
            for line in rollout.read_text(encoding="utf-8").splitlines():
                event = base.json_dict(line)
                if not event or event.get("type") != "turn_context":
                    continue
                payload = event.get("payload")
                level = payload.get("effort") if isinstance(payload, dict) else None
                if isinstance(level, str) and level:
                    effort = level
    return effort
