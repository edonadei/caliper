from __future__ import annotations

import contextlib
import json
import os
import sys
from functools import partial
from pathlib import Path

from caliper.backends import mcp_tool_name
from caliper.harness import base, history, refusal
from caliper.harness.base import CliHarness, stream_events
from caliper.harness.cli_config import JSON, CliConfig

# Shares config/mcp_config.json with the Antigravity app; Streamable HTTP only.
AGY_MCP_CONFIG = CliConfig("config/mcp_config.json", JSON, frozenset(), "mcpServers")


class AntigravityHarness(CliHarness):
    """CLI-subprocess backend for Google's Antigravity CLI (`agy`, docs/adr/0013)."""

    name = "antigravity"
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
    skills_subdir = "antigravity-cli/skills"
    extra_skill_dirs = ("config/skills", "skills")
    user_rules = ("AGENTS.md", "GEMINI.md", "config/AGENTS.md", "config/GEMINI.md")
    user_settings_files = ("antigravity-cli/settings.json",)
    recursive_user_skills = False
    env_extra = (("AGY_CLI_DISABLE_AUTO_UPDATE", "1"),)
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
    cli_unavailable_message = (
        "Antigravity CLI is not available for the `antigravity` backend.\n\n"
        "Install it (`curl -fsSL https://antigravity.google/cli/install.sh | bash`), "
        "run `agy` once to sign in, or set `AGY_CLI_PATH`, then rerun caliper."
    )
    # No login_command(): bare `agy` opens its TUI instead of signing in and exiting.
    config_signals = (
        refusal.ConfigSignal(
            "gemini_api_key environment variable is not set",
            "Antigravity CLI needs GEMINI_API_KEY for its Gemini provider.\n\n"
            'Export `GEMINI_API_KEY`, or remove `"modelProvider": "gemini"` from '
            "`~/.gemini/antigravity-cli/settings.json` to use account login, then "
            "rerun caliper. The agy CLI returned:\n  {text}",
        ),
        refusal.ConfigSignal(
            rf"{refusal.AUTH_MARKERS}|not logged into antigravity|no stored credentials",
            "Antigravity CLI cannot run with the current authentication.\n\n"
            "Caliper ran {cli}, which returned:\n  {text}\n\n"
            "Run that `agy` once with no arguments to sign in (or configure "
            "`GEMINI_API_KEY` / ADC), verify `agy -p 'Reply OK'`, then rerun caliper.",
            login=True,
        ),
    )
    model_error = (
        r"^[^\n]*invalid model selection[^\n]*",
        "Antigravity CLI cannot run the requested model.",
        "Run `agy models` and pass `--model antigravity:<model>`, then retry.",
    )

    def cli_candidates(self) -> tuple[Path, ...]:
        if sys.platform != "win32":
            return (Path.home() / ".local/bin/agy",)
        loc = os.environ.get("LOCALAPPDATA")
        return (Path(loc, "agy/bin/agy.exe"),) if loc else ()

    def seed_files(self, ctx: base.RunContext) -> list[Path]:
        # Settings pick the provider (docs/adr/0012); ADC lives in Roaming on Windows.
        sub = "AppData/Roaming" if sys.platform == "win32" else ".config"
        adc = Path(
            ctx.isolated_home, sub, "gcloud/application_default_credentials.json"
        )
        return [self.attempt_config_home(ctx) / "antigravity-cli/settings.json", adc]

    def user_path(self, isolated: Path, ctx: base.RunContext) -> Path:
        appdata = os.environ.get("APPDATA", "").strip()
        if sys.platform == "win32" and appdata:
            roaming = Path(ctx.isolated_home, "AppData/Roaming")
            with contextlib.suppress(ValueError):
                return Path(appdata) / isolated.relative_to(roaming)
        return super().user_path(isolated, ctx)

    def _prepare(self, ctx: base.RunContext) -> None:
        # macOS reads the login keychain from $HOME/Library/Keychains (docs/adr/0038).
        keychains = Path.home() / "Library/Keychains"
        link = Path(ctx.isolated_home, "Library/Keychains")
        if sys.platform == "darwin" and keychains.is_dir() and not link.is_symlink():
            link.parent.mkdir(parents=True, exist_ok=True)
            link.symlink_to(keychains, target_is_directory=True)

    def _invocation(
        self, cli: str, prompt: str, model: str | None, *extra: str
    ) -> tuple[list[str], str]:
        cmd = [cli, "--input-format", "stream-json", "--output-format", "stream-json"]
        cmd += [*self._model_flags(model), *extra]
        return cmd, json.dumps({"event": "user", "message": {"content": prompt}}) + "\n"

    def _command(
        self, ctx: base.RunContext, planted: history.PlantedSession | None
    ) -> base.CommandSpec:
        flag = "--dangerously-skip-permissions"
        cmd, stdin = self._invocation(self._cli(), ctx.prompt, ctx.model, flag)
        return cmd, stdin, None

    def _environment(self, ctx: base.RunContext) -> dict[str, str]:
        if sys.platform != "win32":
            return self._isolated_env(ctx)
        roaming = Path(ctx.isolated_home, "AppData/Roaming")
        extra = {"APPDATA": str(roaming), "LOCALAPPDATA": str(roaming.parent / "Local")}
        return self._isolated_env(ctx, extra=extra)

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        cmd, stdin = self._invocation(self._cli(required=True), prompt, model)
        return base.PromptCall(cmd, stdin=stdin)

    def _read(
        self, proc: base.ProcessResult, ctx: base.RunContext | None = None
    ) -> base.AgentReport:
        report, usages, deltas = base.AgentReport(), [], {}
        active_tools: dict[int, tuple[float, str | None, object]] = {}
        done_tool_indices: set[int] = set()
        live_intervals: list[tuple[float, float]] = []
        native_durations: list[float] = []
        seen_tool = False
        saw_result_duration = False
        events = (
            base.timed_stream_events(proc)
            if proc.stdout_lines is not None
            else ((None, ev) for ev in stream_events(proc.stdout))
        )
        for ts, ev in events:
            ts_f = base.finite_number(ts)
            kind = ev.get("event")
            if kind == "result" and isinstance(res := ev.get("result"), dict):
                if base.valid_seconds(res.get("duration_seconds")) is not None:
                    saw_result_duration = True
                if isinstance(resp := res.get("response"), str) and resp.strip():
                    report.final_output = resp.strip()
                err = res.get("error")
                if res.get("status") != "SUCCESS" and isinstance(err, str):
                    report.cli_errors.append(err.strip())
                continue
            if kind != "step_update" or not isinstance(
                step := ev.get("step_update"), dict
            ):
                continue
            raw_idx = step.get("step_index")
            idx = _step_index(raw_idx)
            if isinstance(delta := step.get("text_delta"), str):
                deltas.setdefault(raw_idx, []).append(delta)
            state, step_type = step.get("state"), step.get("step_type")
            if step_type == "tool":
                if state == "ACTIVE":
                    seen_tool = True
                    if (
                        idx is not None
                        and idx not in done_tool_indices
                        and ts_f is not None
                    ):
                        name, params = _tool_name_and_params(step)
                        if idx not in active_tools:
                            active_tools[idx] = (ts_f, name, params)
                        else:
                            prev_ts, prev_name, prev_params = active_tools[idx]
                            active_tools[idx] = (
                                prev_ts,
                                prev_name or name,
                                prev_params if prev_params is not None else params,
                            )
                    continue
                if state not in ("DONE", "ERROR"):
                    continue
                if idx is not None:
                    if idx in done_tool_indices:
                        continue
                    done_tool_indices.add(idx)
                seen_tool = True
                active_entry = active_tools.pop(idx, None) if idx is not None else None
                active_ts = active_entry[0] if active_entry is not None else None
                dur = base.valid_seconds(step.get("duration_seconds"))
                turn_dur = dur
                if ts_f is not None:
                    if dur is not None:
                        live_intervals.append((ts_f - dur, ts_f))
                    elif active_ts is not None and ts_f >= active_ts:
                        live_intervals.append((active_ts, ts_f))
                        turn_dur = base.valid_seconds(ts_f - active_ts)
                if dur is not None:
                    native_durations.append(dur)
                if state == "DONE" and isinstance(usage := step.get("usage"), dict):
                    usages.append(usage)
                info = raw if isinstance(raw := step.get("tool_info"), dict) else {}
                if state == "DONE" or info or step.get("tool_name"):
                    name, params = _tool_name_and_params(step)
                    err = info.get("error") if "error" in info else step.get("error")
                    msg = err.get("message") if isinstance(err, dict) else err
                    out = msg if isinstance(msg, str) else info.get("output")
                    report.tool(name, params, out, duration_seconds=turn_dur)
                continue
            if state != "DONE":
                continue
            if isinstance(usage := step.get("usage"), dict):
                usages.append(usage)
            if step_type == "agent_response" and (
                text := "".join(deltas.pop(raw_idx, [])).strip()
            ):
                report.say(text, final=False)
        if (
            proc.timed_out
            and (end := base.finite_number(proc.end_monotonic)) is not None
        ):
            for active_ts, name, params in active_tools.values():
                if end >= active_ts:
                    live_intervals.append((active_ts, end))
                    report.tool(name, params, duration_seconds=end - active_ts)
        if live_intervals:
            report.read_tool_seconds = partial(base.merge_intervals, live_intervals)
        elif native_durations:
            report.read_tool_seconds = partial(sum, native_durations, 0.0)
        elif (
            not seen_tool
            and (proc.stdout_lines is not None or saw_result_duration)
            and (bool(report.transcript) or bool(report.final_output))
        ):
            report.read_tool_seconds = lambda: 0.0
        if usages:
            # input_tokens is non-cached; output_tokens already includes thinking_tokens.
            report.read_usage = partial(base.sum_usage, usages)
        if ctx is not None:
            home = self.attempt_config_home(ctx)
            report.read_mcp_servers = lambda: AGY_MCP_CONFIG.servers(home)
        return report

    _read_prompt = _read


def _step_index(val: object) -> int | None:
    return val if isinstance(val, int) and not isinstance(val, bool) else None


def _tool_name_and_params(step: dict) -> tuple[str | None, object]:
    info = raw if isinstance(raw := step.get("tool_info"), dict) else {}
    raw_name = info.get("name") or step.get("tool_name")
    name = raw_name if isinstance(raw_name, str) and raw_name else None
    params = info.get("parameters")
    if name == "call_mcp_tool":
        match params:
            case {"ServerName": str(srv), "ToolName": str(tool)} if srv and tool:
                # Normalize lazy call_mcp_tool to eager mcp_<server>_<tool> (docs/adr/0043).
                name = mcp_tool_name("antigravity", srv, tool)
                if isinstance(args := params.get("Arguments"), dict):
                    params = args
    return name, params
