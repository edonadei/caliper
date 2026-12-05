from __future__ import annotations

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
from functools import partial
from pathlib import Path

from caliper.harness import base, history
from caliper.harness.base import ConversationTurn, stream_events
from caliper.harness.mcp import merge_user_servers, resolve_servers
from caliper.harness.refusal import ConfigSignal
from caliper.schema.results import TokenUsage
from caliper.schema.spec import PlantedShellCall
from caliper.skills import frontmatter_name

_REFRESH_MS = 5 * 60 * 1000
_JS_ERRORS = ("TypeError:", "SyntaxError:", "ReferenceError:")
_CRASH_MARKERS = (
    *(err.lower() for err in _JS_ERRORS),
    "file:///opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/",
    "node.js v",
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
    pairs = [
        (tuple(int(part) for part in m.groups()), node.parent)
        for node in nodes
        if (m := re.fullmatch(r"v(\d+)\.(\d+)\.(\d+)", node.parent.parent.name))
        and int(m.group(1)) % 2 == 0
    ]
    return str(max(pairs)[1]) if pairs else None


class _ClaudeSession(history.SessionFormat):
    call_prefix = "toolu_planted"

    def path(self, session: history.Session) -> Path:
        slug = re.sub(r"[^A-Za-z0-9]", "-", session.cwd)
        return session.config_dir / "projects" / slug / f"{session.id}.jsonl"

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
                {"type": "tool_result", "tool_use_id": tid, "content": call.output}
                for tid, call in calls
            ]
            msgs.append({"role": "user", "content": res})
        return msgs

    def envelope(
        self, message: dict, previous: dict | None, session: history.Session
    ) -> dict:
        return {
            "type": message["role"],
            "uuid": str(uuid.uuid4()),
            "parentUuid": previous["uuid"] if previous else None,
            "sessionId": session.id,
            "cwd": session.cwd,
            "timestamp": session.timestamp,
            "message": message,
        }


CLAUDE_SESSION = _ClaudeSession()


class ClaudeCodeHarness(base.CliHarness):
    supports_mcp = True
    speaks_modern_mcp = True
    salvages_raw_stdout = False
    user_rules = ("CLAUDE.md",)
    user_settings_file = "settings.json"
    synced_skill_prefix = "anthropic-skills:"
    cli_name = "claude"
    activation_tool_names = frozenset({"Skill"})
    env_passthrough = (*base.CliHarness.env_passthrough, "CLAUDE_CODE_OAUTH_TOKEN")
    config_home_env = "CLAUDE_CONFIG_DIR"
    config_home = ".claude"
    exports_config_home = False  # docs/adr/0038
    session_format = CLAUDE_SESSION
    name = "claude-code"

    config_signals = (
        ConfigSignal(
            (
                "not logged in",
                "please run /login",
                "failed to authenticate",
                "oauth session expired",
                "invalid api key",
                "api error 401",
            ),
            "Claude Code is not logged in for the evaluation harness.\n\n"
            "caliper runs Claude Code in an isolated HOME so each attempt has no "
            "session history. The Claude CLI returned:\n  {text}\n\n"
            "Run `{login}` and retry the eval. If `claude -p 'Reply OK'` works in "
            "your normal shell but caliper still fails, the harness is not finding "
            "or copying the credential store that your Claude Code install uses.",
            login=True,
        ),
        ConfigSignal(
            (
                "does not have access to claude code",
                "disabled claude subscription access",
                "use an anthropic api key instead",
            ),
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

    def configured_effort(self, ctx: base.RunContext) -> str | None:
        settings = base.json_dict(self.attempt_config_home(ctx) / "settings.json")
        level = settings.get("effortLevel") if settings else None
        return level if isinstance(level, str) and level else None

    def user_path(self, isolated: Path, ctx: base.RunContext) -> Path:
        selected = self.selected_config_home()
        if selected and isolated == Path(ctx.isolated_home) / ".claude.json":
            return selected / ".claude.json"
        return super().user_path(isolated, ctx)

    def user_skill_name(self, path: Path) -> str:
        return path.parent.name

    def stage_plugins(self, ctx: base.RunContext) -> tuple[list[str], dict[str, str]]:
        target = self.attempt_config_home(ctx)
        current = registry = self.user_config_home() / "plugins/installed_plugins.json"
        if not registry.is_file():
            return [], {}
        selected: dict[str, list[dict]] = {}
        skills: dict[str, str] = {}
        log = logging.getLogger(__name__)
        try:
            data = _load_json(registry)
            cfg = target / "settings.json"
            enabled = _load_json(cfg).get("enabledPlugins", {}) if cfg.exists() else {}
            for pid, entries in data["plugins"].items():
                for entry in entries:
                    if enabled.get(pid) is not True or entry.get("scope") != "user":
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
                    meta = _load_json(current) if current.exists() else {}
                    ns = meta.get("name", pid.split("@", 1)[0])
                    raw = meta.get("skills", [])
                    extra = [raw] if isinstance(raw, str) else raw
                    if not isinstance(ns, str) or not ns or not isinstance(extra, list):
                        raise ValueError("invalid plugin name or skills field")
                    for rel in (".", "skills", *extra):
                        if not isinstance(rel, str):
                            raise ValueError("plugin skills must be paths")
                        folder = dest / rel
                        if (direct := folder / "SKILL.md").is_file():
                            found = [direct]
                        else:
                            found = (
                                [] if rel == "." else list(folder.glob("*/SKILL.md"))
                            )
                        for skill in found:
                            current = skill
                            text = skill.read_text(encoding="utf-8")
                            name = frontmatter_name(text) or skill.parent.name
                            cmd = name if name.startswith(f"{ns}:") else f"{ns}:{name}"
                            inside = skill.is_relative_to(target)
                            skills[cmd] = (
                                skill.relative_to(target).as_posix()
                                if inside
                                else str(skill)
                            )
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

        def reseed() -> None:
            if sys.platform == "darwin" and self._seed_credentials_from_keychain(creds):
                return
            if (src := self.user_path(creds, ctx)).exists():
                shutil.copy2(src, creds)

        def expiring() -> bool:
            pair = _oauth_data(creds)
            exp = pair[1].get("expiresAt") if pair else None
            cutoff = time.time() * 1000 + _REFRESH_MS
            return isinstance(exp, (int, float)) and exp < cutoff

        if sys.platform == "darwin":  # #180: Keychain beats stale file
            self._seed_credentials_from_keychain(creds)
        if expiring() and not self._host_refresh_tried:  # #324
            with _host_refresh:
                reseed()
                if expiring() and not self._host_refresh_tried:
                    self._host_refresh_tried = True
                    self.run_prompt("Reply OK", model=ctx.model, cwd=ctx.workdir)
                    reseed()
        if (pair := _oauth_data(creds)) and "refreshToken" in pair[1]:
            del pair[1]["refreshToken"]
            creds.write_text(json.dumps(pair[0]), encoding="utf-8")
        if ctx.user_customizations and ctx.spec_mcp_names:
            self._drop_shadowed_user_servers(ctx)

    def _drop_shadowed_user_servers(self, ctx: base.RunContext) -> None:
        path = Path(ctx.isolated_home) / ".claude.json"
        config = base.json_dict(path)
        if not config or not isinstance(config.get("mcpServers"), dict):
            return
        kept = merge_user_servers(config["mcpServers"], {}, ctx)
        if kept != config["mcpServers"]:
            config["mcpServers"] = kept
            path.write_text(json.dumps(config, indent=2), encoding="utf-8")

    def _claude_argv(
        self, fmt: str, prompt: str, model: str | None, extra: list[str]
    ) -> list[str]:
        cmd = ["claude", "-p", "--output-format", fmt, *extra]
        cmd += ["--model", model] if model else []
        cmd += ["--effort", self._effort] if self._effort else []
        return [*cmd, "--", prompt]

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
        env = self._isolated_env(ctx, path_prefixes=self._path_prefixes())
        if not self._credentials_file(ctx).exists():
            self._passthrough(env, ("ANTHROPIC_API_KEY", "OPENAI_API_KEY"))
        return env

    def _path_prefixes(self) -> list[str]:
        nvm = preferred_nvm_node_bin()
        prefixes = [nvm] if nvm else []
        if sys.platform == "darwin":
            dirs = ("/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin")
            prefixes += [path for path in dirs if Path(path).is_dir()]
        return prefixes

    def _diagnose(
        self, proc: base.ProcessResult, report: base.AgentReport, cli_text: str
    ) -> str | None:
        if report.api_error_status == 404:
            said = next(iter(report.cli_errors), cli_text)
            model_part = f" '{self._model}'" if self._model else ""
            return (
                f"Claude Code cannot run the requested model{model_part}.\n\n"
                f"Caliper ran {{cli}}, which returned:\n  {said}\n\n"
                "Pass `--model claude-code:<model>` with a model this account "
                "can use, or `--model claude-code` for the CLI default, then "
                "retry the eval."
            )
        if proc.returncode == 0:
            return None
        low = cli_text.lower()
        if "claude-code/cli.js" in low and any(m in low for m in _CRASH_MARKERS):
            return (
                "Claude Code exited before the eval attempt could run because the "
                "Claude CLI crashed during startup.\n\n"
                f"Caliper ran {{cli}}, which returned:\n  {_summarize_crash(cli_text)}\n\n"
                "Fix the local Claude Code CLI or Node.js runtime, then rerun caliper. "
                "You can confirm the same failure outside caliper with "
                "`claude --version` or `claude -p 'Reply OK'`."
            )
        if "api key" in low and "anthropic" in low:
            return (
                "Claude Code exited before the eval attempt could run because it could "
                "not resolve Anthropic authentication.\n\n"
                f"The Claude CLI returned:\n  {cli_text}\n\n"
                "Set `ANTHROPIC_API_KEY` or complete Claude Code login, then rerun caliper."
            )
        return None

    def _error_field(self, proc: base.ProcessResult, final_output: str) -> str | None:
        if proc.timed_out:
            return "timeout"
        return (proc.stderr or None) if proc.returncode and not final_output else None

    def _prompt_command(self, prompt: str, model: str | None) -> base.PromptCall:
        extra = list(NO_ACCOUNT_CONTENT)
        return base.PromptCall(self._claude_argv("json", prompt, model, extra))

    def _spawn_path(self, *, prompt: bool = False) -> str | None:
        if prompt:
            return self._prompt_environment().get("PATH")
        return os.pathsep.join([*self._path_prefixes(), os.environ.get("PATH", "")])

    def login_command(self) -> list[str]:
        return [self.spawned_cli() or "claude", "auth", "login"]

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
        usage = env.get("modelUsage") if env else None
        if isinstance(usage, dict) and usage:
            report.resolved_model = next(iter(usage))
        return report

    def _seed_credentials_from_keychain(self, dst: Path) -> bool:
        cfg_dir = os.environ.get(self.config_home_env or "", "")
        service = "Claude Code-credentials"
        if cfg_dir:
            digest = hashlib.sha256(unicodedata.normalize("NFC", cfg_dir).encode())
            service = f"{service}-{digest.hexdigest()[:8]}"
        cmd = ["security", "find-generic-password", "-s", service, "-w"]
        if out := self._capture_output(cmd, timeout=5):
            base.write_private(dst, out)
        return bool(out)

    def _read(
        self, proc: base.ProcessResult, ctx: base.RunContext | None = None
    ) -> base.AgentReport:
        report = base.AgentReport()
        init = first_result = None
        turns = report.transcript
        for event in stream_events(proc.stdout):
            etype = event.get("type", "")
            if etype == "system" and event.get("subtype") == "init":
                init = init or event
            elif etype == "assistant":
                for block in event.get("message", {}).get("content", []):
                    btype = block.get("type")
                    if btype == "text":
                        turns.append(ConversationTurn("assistant", block["text"]))
                    elif btype == "tool_use":
                        name, args = block.get("name"), block.get("input")
                        turns.append(ConversationTurn.tool_use(name, args))
            elif etype in ("user", "tool_result"):
                raw = event.get("message", {}).get("content")
                blocks = [event] if etype == "tool_result" else raw
                for block in blocks if isinstance(blocks, list) else ():
                    if isinstance(block, dict) and block.get("type") == "tool_result":
                        text = _tool_text(block.get("content"))
                        turns.append(ConversationTurn.tool_result(text))
            elif etype == "result":
                report.final_output = event.get("result", "")
                first_result = first_result or event
                is_err = bool(event.get("is_error"))
                status = event.get("api_error_status")
                code = status if is_err and isinstance(status, int) else None
                report.api_error_status = code
                if is_err:
                    res = event.get("result")
                    text = res.strip() if isinstance(res, str) else ""
                    if code is not None:
                        text = f"API error {code}: {text}".strip()
                    if text:
                        report.cli_errors.append(text)
        if first_result is not None:
            report.read_usage = partial(_usage, first_result)
        if init is not None:
            report.read_mcp_servers = partial(_init_servers, init)
            if isinstance(skills := init.get("skills"), list):
                report.exposed_skills = [s for s in skills if isinstance(s, str)]
        return report


def _load_json(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def _oauth_data(path: Path) -> tuple[dict, dict] | None:
    data = base.json_dict(path)
    if data and isinstance(oauth := data.get("claudeAiOauth"), dict):
        return data, oauth
    return None


def _tool_text(raw: object) -> str:
    if isinstance(raw, list):
        return " ".join(c.get("text", "") for c in raw if isinstance(c, dict))
    return raw if isinstance(raw, str) else ""


def _summarize_crash(text: str) -> str:
    lines = [raw.strip() for raw in text.splitlines() if raw.strip()]
    err = next((line for line in lines if line.startswith(_JS_ERRORS)), None)
    node = next((line for line in lines if line.startswith("Node.js ")), None)
    stack = [line for line in lines if "claude-code/cli.js:" in line]
    raw = (stack[0] if stack else None, err, node, *stack[1:4])
    picks = list(dict.fromkeys(item for item in raw if item))
    return "\n  ".join(picks[:6]) if picks else re.sub(r"\s+", " ", text).strip()[:500]


def _usage(result: dict) -> TokenUsage | None:
    if not isinstance(usage := result.get("usage"), dict):
        return None
    return TokenUsage(
        input_tokens=usage.get("input_tokens"),
        output_tokens=usage.get("output_tokens"),
        cache_read_tokens=usage.get("cache_read_input_tokens"),
        cache_creation_tokens=usage.get("cache_creation_input_tokens"),
    )


def _init_servers(init: dict) -> list[str] | None:
    if not isinstance(servers := init.get("mcp_servers"), list):
        return None
    names = [item.get("name") for item in servers if isinstance(item, dict)]
    return [name for name in names if isinstance(name, str)]
