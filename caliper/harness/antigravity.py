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
        active: dict[int, tuple[float, str | None, object]] = {}
        done_ids: set[int] = set()
        intervals: list[tuple[float, float]] = []
        native: list[float] = []
        seen_tool, timed = False, proc.stdout_lines is not None
        for ts, ev in base.timed_stream_events(proc, stream_events):
            ts_f = base.finite_number(ts)
            kind = ev.get("event")
            if kind == "result" and isinstance(res := ev.get("result"), dict):
                timed |= base.valid_seconds(res.get("duration_seconds")) is not None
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
            idx = step.get("step_index")
            if isinstance(delta := step.get("text_delta"), str):
                deltas.setdefault(idx, []).append(delta)
            state, is_tool = step.get("state"), step.get("step_type") == "tool"
            sid = idx if type(idx) is int else None
            if is_tool and state == "ACTIVE":
                seen_tool = True
                if sid is not None and sid not in done_ids and ts_f is not None:
                    _, name, params = _tool_meta(step)
                    t0, n0, p0 = active.get(sid, (ts_f, None, None))
                    active[sid] = (t0, n0 or name, params if p0 is None else p0)
                continue
            if not (state == "DONE" or (is_tool and state == "ERROR")):
                continue
            if is_tool and sid is not None:
                if sid in done_ids:
                    continue
                done_ids.add(sid)
            if state == "DONE" and isinstance(usage := step.get("usage"), dict):
                usages.append(usage)
            if is_tool:
                seen_tool = True
                a = active.pop(sid, None) if sid is not None else None
                dur = base.valid_seconds(step.get("duration_seconds"))
                if dur is not None:
                    native.append(dur)
                    if ts_f is not None:
                        intervals.append((ts_f - dur, ts_f))
                elif ts_f is not None and a and ts_f >= a[0]:
                    intervals.append((a[0], ts_f))
                    dur = base.valid_seconds(ts_f - a[0])
                info, name, params = _tool_meta(step)
                if state == "DONE" or info or name:
                    err = info["error"] if "error" in info else step.get("error")
                    msg = err.get("message") if isinstance(err, dict) else err
                    out = msg if isinstance(msg, str) else info.get("output")
                    report.tool(name, params, out, duration_seconds=dur)
            elif step.get("step_type") == "agent_response":
                if text := "".join(deltas.pop(idx, [])).strip():
                    report.say(text, final=False)
        end = base.finite_number(proc.end_monotonic) if proc.timed_out else None
        if end is not None:
            for start, name, params in active.values():
                if end >= start:
                    intervals.append((start, end))
                    report.tool(name, params, duration_seconds=end - start)
        if intervals:
            report.read_tool_seconds = partial(base.merge_intervals, intervals)
        elif native:
            report.read_tool_seconds = partial(sum, native, 0.0)
        elif not seen_tool and timed and (report.transcript or report.answer):
            report.read_tool_seconds = lambda: 0.0
        if usages:
            # input_tokens is non-cached; output_tokens already includes thinking_tokens.
            report.read_usage = partial(base.sum_usage, usages)
        if ctx is not None:
            home = self.attempt_config_home(ctx)
            report.read_mcp_servers = lambda: AGY_MCP_CONFIG.servers(home)
        return report

    _read_prompt = _read


def _tool_meta(step: dict) -> tuple[dict, str | None, object]:
    info = raw if isinstance(raw := step.get("tool_info"), dict) else {}
    raw_name = info.get("name") or step.get("tool_name")
    name = raw_name if isinstance(raw_name, str) and raw_name else None
    params = info.get("parameters")
    if name == "call_mcp_tool" and isinstance(params, dict):
        s, t = params.get("ServerName"), params.get("ToolName")
        if isinstance(s, str) and s and isinstance(t, str) and t:
            # Normalize lazy call_mcp_tool to eager mcp_<server>_<tool> (docs/adr/0043).
            name = mcp_tool_name("antigravity", s, t)
            if isinstance(args := params.get("Arguments"), dict):
                params = args
    return info, name, params
