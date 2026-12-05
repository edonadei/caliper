from __future__ import annotations

import contextlib
import json
import os
import sys
from pathlib import Path

from caliper.backends import mcp_tool_name
from caliper.harness import base, history, refusal
from caliper.harness.base import CliHarness, ConversationTurn, stream_events
from caliper.harness.cli_config import JSON, CliConfig
from caliper.schema.results import TokenUsage

# Shares config/mcp_config.json with the Antigravity app; Streamable HTTP only.
AGY_MCP_CONFIG = CliConfig("config/mcp_config.json", JSON, frozenset(), "mcpServers")
_NO_AUTOUPDATE = {"AGY_CLI_DISABLE_AUTO_UPDATE": "1"}


class AntigravityHarness(CliHarness):
    """CLI-subprocess backend for Google's Antigravity CLI (`agy`, docs/adr/0013)."""

    def __init__(self, model: str | None = None, effort: str | None = None) -> None:
        self._model = model
        self._effort = effort

    salvages_raw_stdout = False
    supports_mcp = True
    cli_config = AGY_MCP_CONFIG
    # Protobuf steps in agy's own SQLite format, no import path (docs/adr/0036).
    history_unsupported_hint = (
        "Antigravity cannot resume planted turns: agy stores conversations only in "
        "its own SQLite format, with no import. Run tasks with history: on "
        "--model claude-code, --model codex, --model pi or --model opencode, or "
        "remove history: to run on antigravity."
    )
    cli_name = "agy"
    cli_path_env_var = "AGY_CLI_PATH"
    config_home = ".gemini"
    user_rules = ("AGENTS.md", "GEMINI.md", "config/AGENTS.md", "config/GEMINI.md")
    user_settings_file = "antigravity-cli/settings.json"
    recursive_user_skills = False
    cli_unavailable_message = (
        "Antigravity CLI is not available for the `antigravity` backend.\n\n"
        "Install it (`curl -fsSL https://antigravity.google/cli/install.sh | bash`), "
        "run `agy` once to sign in, or set `AGY_CLI_PATH`, then rerun caliper."
    )
    env_passthrough = (
        *CliHarness.env_passthrough,
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "GEMINI_API_KEY",
        "GOOGLE_GEMINI_BASE_URL",
        "AGY_ADC_AUTH",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GOOGLE_CLOUD_PROJECT",
        "GOOGLE_CLOUD_QUOTA_PROJECT",
        "GOOGLE_CLOUD_LOCATION",
    )

    @property
    def name(self) -> str:
        return "antigravity"

    def cli_candidates(self) -> tuple[Path, ...]:
        if sys.platform == "win32":
            local = os.environ.get("LOCALAPPDATA")
            return (Path(local, "agy/bin/agy.exe"),) if local else ()
        return (Path.home() / ".local/bin/agy",)

    def seed_files(self, ctx: base.RunContext) -> list[Path]:
        # Settings pick the provider (docs/adr/0012); ADC lives in Roaming on Windows.
        sub = "AppData/Roaming" if sys.platform == "win32" else ".config"
        adc = Path(
            ctx.isolated_home, sub, "gcloud/application_default_credentials.json"
        )
        return [self.attempt_config_home(ctx) / "antigravity-cli/settings.json", adc]

    def user_path(self, isolated: Path, ctx: base.RunContext) -> Path:
        if sys.platform == "win32" and (
            appdata := os.environ.get("APPDATA", "").strip()
        ):
            roaming = Path(ctx.isolated_home, "AppData/Roaming")
            with contextlib.suppress(ValueError):
                return Path(appdata) / isolated.relative_to(roaming)
        return super().user_path(isolated, ctx)

    def skills_root(self, ctx: base.RunContext) -> Path:
        return self.attempt_config_home(ctx) / "antigravity-cli/skills"

    def user_skill_sources(self, ctx: base.RunContext) -> list[Path]:
        home, base_dirs = self.user_config_home(), super().user_skill_sources(ctx)
        return [*base_dirs, home / "config/skills", home / "skills"]

    def _prepare(self, ctx: base.RunContext) -> None:
        # macOS reads the login keychain from $HOME/Library/Keychains (docs/adr/0038).
        if sys.platform != "darwin":
            return
        keychains = Path.home() / "Library/Keychains"
        link = Path(ctx.isolated_home, "Library/Keychains")
        if keychains.is_dir() and not link.is_symlink():
            link.parent.mkdir(parents=True, exist_ok=True)
            link.symlink_to(keychains, target_is_directory=True)

    def _invocation(
        self, cli: str, prompt: str, model: str | None, *extra: str
    ) -> tuple[list[str], str]:
        cmd = [cli, "--input-format", "stream-json", "--output-format", "stream-json"]
        if model:
            cmd += ["--model", model]
        if self._effort:
            cmd += ["--effort", self._effort]
        payload = json.dumps({"event": "user", "message": {"content": prompt}}) + "\n"
        return [*cmd, *extra], payload

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> tuple[list[str], str | None, None]:
        cli = self.cli_path() or "agy"
        flag = "--dangerously-skip-permissions"
        cmd, stdin = self._invocation(cli, ctx.prompt, ctx.model, flag)
        return cmd, stdin, None

    def _environment(self, ctx: base.RunContext) -> dict[str, str]:
        extra = dict(_NO_AUTOUPDATE)
        if sys.platform == "win32":
            roaming = Path(ctx.isolated_home, "AppData/Roaming")
            extra["APPDATA"] = str(roaming)
            extra["LOCALAPPDATA"] = str(roaming.parent / "Local")
        return self._isolated_env(ctx, extra=extra)

    def _read(self, proc: base.ProcessResult, ctx: base.RunContext) -> base.AgentReport:
        report, home = _read_stream(proc.stdout), self.attempt_config_home(ctx)
        report.read_mcp_servers = lambda: AGY_MCP_CONFIG.servers(home)
        return report

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        if not (agy := self.cli_path()):
            raise base.HarnessConfigurationError("agy CLI not found")
        cmd, stdin = self._invocation(agy, prompt, model)
        return base.PromptCall(cmd, stdin=stdin)

    def _prompt_environment(self) -> dict[str, str]:
        return {**super()._prompt_environment(), **_NO_AUTOUPDATE}

    def _read_prompt(self, proc: base.ProcessResult) -> base.AgentReport:
        return _read_stream(proc.stdout)

    # No login_command(): bare `agy` opens its TUI instead of signing in and exiting.
    config_signals = (
        refusal.ConfigSignal(
            ("gemini_api_key environment variable is not set",),
            "Antigravity CLI needs GEMINI_API_KEY for its Gemini provider.\n\n"
            'Export `GEMINI_API_KEY`, or remove `"modelProvider": "gemini"` from '
            "`~/.gemini/antigravity-cli/settings.json` to use account login, then "
            "rerun caliper. The agy CLI returned:\n  {text}",
        ),
        refusal.ConfigSignal(
            (
                *refusal.AUTH_MARKERS,
                "not logged into antigravity",
                "no stored credentials",
            ),
            "Antigravity CLI cannot run with the current authentication.\n\n"
            "Caliper ran {cli}, which returned:\n  {text}\n\n"
            "Run that `agy` once with no arguments to sign in (or configure "
            "`GEMINI_API_KEY` / ADC), verify `agy -p 'Reply OK'`, then rerun caliper.",
            login=True,
        ),
    )

    def _diagnose(
        self, proc: base.ProcessResult, report: base.AgentReport, cli_text: str
    ) -> str | None:
        if proc.returncode == 0:
            return None
        for line in cli_text.splitlines():
            if "invalid model selection" in line:
                return (
                    "Antigravity CLI cannot run the requested model.\n\n"
                    f"Caliper ran {{cli}}, which returned:\n  {line.strip()}\n\n"
                    "Run `agy models` and pass `--model antigravity:<model>`, then retry."
                )
        return None


def _read_stream(stdout: str) -> base.AgentReport:
    report = base.AgentReport()
    transcript = report.transcript
    usages: list[dict] = []
    deltas: dict[object, list[str]] = {}
    for event in stream_events(stdout):
        kind = event.get("event")
        if kind == "result" and isinstance(res := event.get("result"), dict):
            if isinstance(resp := res.get("response"), str) and resp.strip():
                report.final_output = resp.strip()
            if res.get("status") != "SUCCESS" and isinstance(
                err := res.get("error"), str
            ):
                report.cli_errors.append(err.strip())
        elif kind == "step_update" and isinstance(
            step := event.get("step_update"), dict
        ):
            index = step.get("step_index")
            if isinstance(delta := step.get("text_delta"), str):
                deltas.setdefault(index, []).append(delta)
            if step.get("state") != "DONE":
                continue
            if isinstance(usage := step.get("usage"), dict):
                usages.append(usage)
            if step.get("step_type") == "tool":
                info = raw if isinstance(raw := step.get("tool_info"), dict) else {}
                name = info.get("name") or step.get("tool_name")
                params = info.get("parameters")
                if name == "call_mcp_tool" and isinstance(params, dict):
                    srv, tool = params.get("ServerName"), params.get("ToolName")
                    if isinstance(srv, str) and isinstance(tool, str) and srv and tool:
                        # Normalize lazy call_mcp_tool to eager mcp_<server>_<tool> (docs/adr/0043).
                        name = mcp_tool_name("antigravity", srv, tool)
                        if isinstance(args := params.get("Arguments"), dict):
                            params = args
                match info:
                    case {"error": {"message": str(out)}} | {"output": str(out)}:
                        pass
                    case _:
                        out = ""
                tool_in = params if isinstance(params, dict) else None
                transcript.append(
                    ConversationTurn("tool_use", f"[tool: {name}]", name, tool_in)
                )
                transcript.append(ConversationTurn("tool_result", out, tool_output=out))
            elif step.get("step_type") == "agent_response" and (
                text := "".join(deltas.pop(index, [])).strip()
            ):
                transcript.append(ConversationTurn("assistant", text))
    if usages:
        # input_tokens is non-cached; output_tokens already includes thinking_tokens.
        def add(key: str) -> int:
            return sum(item[key] for item in usages if isinstance(item.get(key), int))

        report.read_usage = lambda: TokenUsage(
            input_tokens=add("input_tokens"),
            output_tokens=add("output_tokens"),
            cache_read_tokens=add("cache_read_tokens"),
        )
    return report
