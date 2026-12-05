from __future__ import annotations

import json
import math
import os
import subprocess
import time
from pathlib import Path

import pytest
from conftest import patch_cli_calls, run_context

from caliper.harness.base import (
    HarnessConfigurationError,
    LoginRequired,
    ProcessResult,
)
from caliper.harness.claude_code import ClaudeCodeHarness
from caliper.schema.spec import McpServer
from caliper.skills import resolve_skills


@pytest.fixture(autouse=True)
def _no_host_login(monkeypatch, tmp_path):
    """Keep the operator's own login, and its expiry, out of every test."""
    monkeypatch.setattr(
        ClaudeCodeHarness, "user_config_home", lambda self: tmp_path / "no-login"
    )


def _ok_stream(cmd: list[str]) -> subprocess.CompletedProcess:
    stdout = "\n".join(
        [
            json.dumps(
                {
                    "type": "assistant",
                    "message": {"content": [{"type": "text", "text": "done"}]},
                }
            ),
            json.dumps({"type": "result", "result": "done"}),
        ]
    )
    return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")


def test_claude_harness_accepts_runner_contract_with_extra_path(
    monkeypatch, tmp_path
) -> None:
    skill_dir = tmp_path / "src"
    skill_dir.mkdir()
    (skill_dir / "SKILL.md").write_text(
        "---\nname: reviewer\ndescription: Reviews code.\n---\n\nReview the code."
    )
    refs = resolve_skills([str(skill_dir / "SKILL.md")], tmp_path)
    run_calls = []

    def fake_run(cmd, **kwargs):
        run_calls.append((cmd, kwargs))
        stdout = "\n".join(
            [
                json.dumps(
                    {
                        "type": "assistant",
                        "message": {"content": [{"type": "text", "text": "done"}]},
                    }
                ),
                json.dumps({"type": "result", "result": "done"}),
            ]
        )
        return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

    patch_cli_calls(monkeypatch, fake_run)

    result = ClaudeCodeHarness(model="claude-test").run(
        run_context(
            prompt="Review the diff",
            skill_refs=refs,
            model=None,
            timeout=30,
            isolated_home=str(tmp_path / "home"),
            extra_path=[str(tmp_path / "bin")],
        )
    )

    assert result.exit_code == 0
    assert result.final_output == "done"

    # Installed where the CLI classifies a real skill, under its frontmatter
    # name — not written into .claude/commands/ under a mangled filename, and
    # never pasted into the prompt.
    home = tmp_path / "home"
    assert (home / ".claude" / "skills" / "reviewer" / "SKILL.md").exists()
    assert not (home / ".claude" / "commands").exists()

    cmd, kwargs = next(
        (cmd, kwargs) for cmd, kwargs in run_calls if cmd[:2] == ["claude", "-p"]
    )
    assert cmd[:2] == ["claude", "-p"]
    # The prompt reaches the agent verbatim — no skill text, no invocation.
    assert cmd[-1] == "Review the diff"
    assert "--dangerously-skip-permissions" in cmd
    assert cmd[cmd.index("--model") + 1] == "claude-test"
    assert kwargs["env"]["PATH"].startswith(str(tmp_path / "bin"))


def test_claude_passes_a_flag_shaped_prompt_as_the_task(monkeypatch, tmp_path) -> None:
    """A prompt like ``--version`` is the task, not an option claude acts on."""
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    patch_cli_calls(monkeypatch, fake_run)

    ClaudeCodeHarness().run(
        run_context(prompt="--version", isolated_home=str(tmp_path / "home"))
    )

    cmd = next(cmd for cmd in calls if cmd[:2] == ["claude", "-p"])
    assert cmd[-2:] == ["--", "--version"]


def test_claude_judge_passes_a_flag_shaped_prompt_as_the_message(
    monkeypatch, tmp_path
) -> None:
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    patch_cli_calls(monkeypatch, fake_run)

    ClaudeCodeHarness().run_prompt("--help", cwd=str(tmp_path))

    assert calls[-1][-2:] == ["--", "--help"]


def test_claude_harness_reports_cli_startup_crash_before_auth(
    monkeypatch, tmp_path
) -> None:
    def fake_run(cmd, **kwargs):
        stderr = "\n".join(
            [
                "file:///opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/cli.js:470",
                "TypeError: Cannot read properties of undefined (reading 'prototype')",
                "    at file:///opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/cli.js:470:25515",
                "Node.js v25.1.0",
                "ANTHROPIC_API_KEY",
            ]
        )
        return subprocess.CompletedProcess(cmd, 1, stdout="", stderr=stderr)

    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError) as exc:
        ClaudeCodeHarness().run(
            run_context(
                prompt="hello",
                model=None,
                timeout=30,
                isolated_home=str(tmp_path / "home"),
                extra_path=[],
            )
        )

    message = str(exc.value)
    assert "Claude CLI crashed during startup" in message
    assert "Node.js v25.1.0" in message
    assert "could not resolve Anthropic authentication" not in message


def test_claude_harness_prefers_even_major_nvm_node(monkeypatch, tmp_path) -> None:
    nvm_root = tmp_path / ".nvm" / "versions" / "node"
    node_22_bin = nvm_root / "v22.12.0" / "bin"
    node_25_bin = nvm_root / "v25.1.0" / "bin"
    node_20_bin = nvm_root / "v20.14.0" / "bin"
    for node_bin in (node_22_bin, node_25_bin, node_20_bin):
        node_bin.mkdir(parents=True)
        (node_bin / "node").write_text("")

    monkeypatch.setattr("caliper.harness.claude_code.Path.home", lambda: tmp_path)
    monkeypatch.setenv(
        "PATH", os.pathsep.join(["/opt/homebrew/bin", str(node_22_bin), "/usr/bin"])
    )

    env = ClaudeCodeHarness()._environment(
        run_context(isolated_home=str(tmp_path / "home"))
    )

    assert env["PATH"].split(os.pathsep)[0] == str(node_22_bin)


def test_claude_harness_forwards_the_oauth_token_past_the_api_key_guard(
    monkeypatch, tmp_path
) -> None:
    """A seeded credential file withholds the API keys but not the OAuth token.

    The guard exists so an unfunded key cannot override valid OAuth, which makes
    it the wrong side of the fence for the token `claude setup-token` mints: that
    token *is* the OAuth auth, and the stripped HOME leaves a headless run
    nothing else to present.
    """
    home = tmp_path / "home"
    (home / ".claude").mkdir(parents=True)
    (home / ".claude" / ".credentials.json").write_text("{}")

    monkeypatch.setenv("CLAUDE_CODE_OAUTH_TOKEN", "oauth-token")
    monkeypatch.setenv("ANTHROPIC_API_KEY", "unfunded-key")

    env = ClaudeCodeHarness()._environment(run_context(isolated_home=str(home)))

    assert env["CLAUDE_CODE_OAUTH_TOKEN"] == "oauth-token"
    assert "ANTHROPIC_API_KEY" not in env


def test_claude_harness_materializes_mcp_config(monkeypatch, tmp_path) -> None:
    monkeypatch.setenv("MCP_API_TOKEN", "sk-secret")
    # This test inspects config rendering with a fake agent process; MCP
    # initialization itself is covered by test_mcp.py using real subprocesses.
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )
    captured: dict = {}

    def fake_run(cmd, **kwargs):
        # _prepare may shell out (e.g. macOS keychain); only inspect the agent spawn.
        if cmd[0] != "claude":
            return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="")
        captured["cmd"] = cmd
        idx = cmd.index("--mcp-config")
        path = Path(cmd[idx + 1])
        captured["path"] = path
        # The config exists while the agent runs and holds the resolved secret.
        captured["config"] = json.loads(path.read_text())
        return _ok_stream(cmd)

    patch_cli_calls(monkeypatch, fake_run)
    home = tmp_path / "home"
    home.mkdir()

    ClaudeCodeHarness().run(
        run_context(
            prompt="p",
            model=None,
            timeout=30,
            isolated_home=str(home),
            extra_path=[],
            mcp_servers={
                "echo": McpServer(
                    command="python3",
                    args=["s.py"],
                    env={"API_TOKEN": "${MCP_API_TOKEN}"},
                )
            },
        )
    )

    cmd = captured["cmd"]
    # --strict-mcp-config so the attempt sees only the declared servers.
    assert "--strict-mcp-config" in cmd
    assert captured["config"] == {
        "mcpServers": {
            "echo": {
                "command": "python3",
                "args": ["s.py"],
                "env": {"API_TOKEN": "sk-secret"},
            }
        }
    }
    # The secret-bearing config is removed once the attempt finishes.
    assert not captured["path"].exists()


def test_claude_harness_materializes_remote_mcp_config(monkeypatch, tmp_path) -> None:
    monkeypatch.setenv("GDRIVE_TOKEN", "ya29.secret")
    captured: dict = {}

    def fake_run(cmd, **kwargs):
        if cmd[0] != "claude":
            return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="")
        idx = cmd.index("--mcp-config")
        captured["path"] = Path(cmd[idx + 1])
        captured["config"] = json.loads(captured["path"].read_text())
        return _ok_stream(cmd)

    patch_cli_calls(monkeypatch, fake_run)
    home = tmp_path / "home"
    home.mkdir()

    ClaudeCodeHarness().run(
        run_context(
            prompt="p",
            model=None,
            timeout=30,
            isolated_home=str(home),
            extra_path=[],
            mcp_servers={
                "gdrive": McpServer(
                    type="http",
                    url="https://mcp.example.com/gdrive",
                    headers={"Authorization": "Bearer ${GDRIVE_TOKEN}"},
                )
            },
        )
    )

    # Emitted in Claude Code's remote shape, with the auth header resolved.
    assert captured["config"] == {
        "mcpServers": {
            "gdrive": {
                "type": "http",
                "url": "https://mcp.example.com/gdrive",
                "headers": {"Authorization": "Bearer ya29.secret"},
            }
        }
    }
    # The secret-bearing config is removed once the attempt finishes.
    assert not captured["path"].exists()


def test_claude_harness_errors_on_unset_remote_header_var(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.delenv("GDRIVE_TOKEN", raising=False)

    def fake_run(cmd, **kwargs):
        if cmd[0] == "claude":
            raise AssertionError("agent must not spawn when an MCP env var is unset")
        return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="")

    patch_cli_calls(monkeypatch, fake_run)
    home = tmp_path / "home"
    home.mkdir()

    with pytest.raises(HarnessConfigurationError, match="GDRIVE_TOKEN"):
        ClaudeCodeHarness().run(
            run_context(
                prompt="p",
                model=None,
                timeout=30,
                isolated_home=str(home),
                extra_path=[],
                mcp_servers={
                    "gdrive": McpServer(
                        type="http",
                        url="https://mcp.example.com/gdrive",
                        headers={"Authorization": "Bearer ${GDRIVE_TOKEN}"},
                    )
                },
            )
        )


@pytest.mark.parametrize("mcp_servers", [None, {}], ids=["no-block", "ablated"])
def test_claude_harness_keeps_strict_mcp_when_every_server_is_ablated(
    monkeypatch, tmp_path, mcp_servers
) -> None:
    # Both absent and ablated MCP blocks must exclude ambient connectors (#129).
    captured: dict = {}

    def fake_run(cmd, **kwargs):
        if cmd[0] != "claude":
            return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="")
        captured["cmd"] = cmd
        idx = cmd.index("--mcp-config")
        captured["path"] = Path(cmd[idx + 1])
        captured["config"] = json.loads(captured["path"].read_text())
        return _ok_stream(cmd)

    patch_cli_calls(monkeypatch, fake_run)
    home = tmp_path / "home"
    home.mkdir()

    ClaudeCodeHarness().run(
        run_context(
            prompt="p",
            model=None,
            timeout=30,
            isolated_home=str(home),
            extra_path=[],
            mcp_servers=mcp_servers,
        )
    )

    assert "--strict-mcp-config" in captured["cmd"]
    # Nor the skills and plugins the CLI syncs from the claude.ai account.
    settings = captured["cmd"][captured["cmd"].index("--settings") + 1]
    assert json.loads(settings) == {
        "syncClaudeAiSkills": False,
        "syncClaudeAiPlugins": False,
    }
    assert captured["config"] == {"mcpServers": {}}
    assert not captured["path"].exists()


def _init_stream(cmd: list[str], servers: list[str]) -> subprocess.CompletedProcess:
    """An ok stream that opens with the CLI's ``init`` event naming ``servers``."""
    init = json.dumps(
        {
            "type": "system",
            "subtype": "init",
            "mcp_servers": [{"name": n, "status": "connected"} for n in servers],
        }
    )
    ok = _ok_stream(cmd)
    ok.stdout = init + "\n" + ok.stdout
    return ok


def test_claude_harness_user_customizations_merge_with_the_spec_winning(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )
    real_home = tmp_path / "real"
    real_home.mkdir()
    user_config = {
        "mcpServers": {
            "echo": {"command": "user-echo"},
            "personal": {"command": "mine"},
        },
        "theme": "dark",
    }
    (real_home / ".claude.json").write_text(json.dumps(user_config))
    monkeypatch.setattr("caliper.harness.claude_code.Path.home", lambda: real_home)
    home = tmp_path / "home"
    home.mkdir()
    captured: dict = {}

    def fake_run(cmd, **kwargs):
        if cmd[0] != "claude":
            return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="")
        captured["cmd"] = cmd
        captured["config"] = json.loads(
            Path(cmd[cmd.index("--mcp-config") + 1]).read_text()
        )
        captured["seeded"] = json.loads((home / ".claude.json").read_text())
        return _init_stream(cmd, ["claude.ai Gmail", "echo", "personal"])

    patch_cli_calls(monkeypatch, fake_run)
    result = ClaudeCodeHarness().run(
        run_context(
            prompt="p",
            isolated_home=str(home),
            mcp_servers={"echo": McpServer(command="python3")},
            user_customizations=True,
        )
    )

    # Merged rather than exclusive; the spec's `echo` comes via --mcp-config
    # and the user's is gone from the isolated copy, never from the real file.
    assert "--strict-mcp-config" not in captured["cmd"]
    assert "--settings" not in captured["cmd"]
    assert captured["config"] == {"mcpServers": {"echo": {"command": "python3"}}}
    assert captured["seeded"]["mcpServers"] == {"personal": {"command": "mine"}}
    assert json.loads((real_home / ".claude.json").read_text()) == user_config
    # Recorded off the init event, the declared server excluded.
    assert result.loaded_user_customizations == ["mcp:claude.ai Gmail", "mcp:personal"]


def test_claude_harness_skips_disabled_servers_in_init_event(
    monkeypatch, tmp_path
) -> None:
    real_home = tmp_path / "real"
    real_home.mkdir()
    monkeypatch.setattr("caliper.harness.claude_code.Path.home", lambda: real_home)
    monkeypatch.setattr(
        ClaudeCodeHarness, "_seed_credentials_from_keychain", lambda *a: None
    )

    def fake_run(cmd, **kwargs):
        init = json.dumps(
            {
                "type": "system",
                "subtype": "init",
                "mcp_servers": [
                    {"name": "active", "status": "connected"},
                    {"name": "failing", "status": "failed"},
                    {"name": "off", "status": "disabled"},
                    {"name": "plain"},
                ],
            }
        )
        ok = _ok_stream(cmd)
        ok.stdout = init + "\n" + ok.stdout
        return ok

    patch_cli_calls(monkeypatch, fake_run)
    result = ClaudeCodeHarness().run(
        run_context(
            prompt="p", isolated_home=str(tmp_path / "home"), user_customizations=True
        )
    )
    assert result.loaded_user_customizations == [
        "mcp:active",
        "mcp:failing",
        "mcp:plain",
    ]


def test_claude_harness_reports_the_cli_built_in_skills_apart_from_declared(
    monkeypatch, tmp_path
) -> None:
    skill_dir = tmp_path / "src"
    skill_dir.mkdir()
    (skill_dir / "SKILL.md").write_text(
        "---\nname: reviewer\ndescription: Reviews code.\n---\n\nReview."
    )
    refs = resolve_skills([str(skill_dir / "SKILL.md")], tmp_path)

    def fake_run(cmd, **kwargs):
        ok = _ok_stream(cmd)
        if cmd[:2] == ["claude", "-p"]:
            init = {
                "type": "system",
                "subtype": "init",
                "skills": ["debug", "reviewer", "claude-api"],
            }
            ok.stdout = json.dumps(init) + "\n" + ok.stdout
        return ok

    patch_cli_calls(monkeypatch, fake_run)

    result = ClaudeCodeHarness().run(
        run_context(skill_refs=refs, isolated_home=str(tmp_path / "home"))
    )

    assert result.builtin_skill_names == ["claude-api", "debug"]


def test_claude_harness_records_unknown_without_an_init_event() -> None:
    proc = ProcessResult(
        stdout='{"type": "result"}', stderr="", returncode=0, timed_out=False
    )
    ctx = run_context(user_customizations=True)
    report = ClaudeCodeHarness()._read(proc, ctx)
    assert report.mcp_servers is None
    assert report.exposed_skills is None


def test_claude_harness_user_customizations_still_ablates_a_server_the_user_also_has(
    tmp_path,
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    (home / ".claude.json").write_text(
        json.dumps({"mcpServers": {"github": {"command": "mine"}}})
    )
    ClaudeCodeHarness()._drop_shadowed_user_servers(
        run_context(
            isolated_home=str(home),
            mcp_servers={},
            spec_mcp_names=frozenset({"github"}),
            user_customizations=True,
        )
    )
    assert json.loads((home / ".claude.json").read_text()) == {"mcpServers": {}}


def test_claude_harness_errors_on_unset_mcp_env_var(monkeypatch, tmp_path) -> None:
    monkeypatch.delenv("MCP_API_TOKEN", raising=False)

    def fake_run(cmd, **kwargs):
        # _prepare may shell out before _command; the agent itself must not spawn.
        if cmd[0] == "claude":
            raise AssertionError("agent must not spawn when an MCP env var is unset")
        return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="")

    patch_cli_calls(monkeypatch, fake_run)
    home = tmp_path / "home"
    home.mkdir()

    with pytest.raises(HarnessConfigurationError, match="MCP_API_TOKEN"):
        ClaudeCodeHarness().run(
            run_context(
                prompt="p",
                model=None,
                timeout=30,
                isolated_home=str(home),
                extra_path=[],
                mcp_servers={
                    "echo": McpServer(
                        command="python3",
                        args=[],
                        env={"API_TOKEN": "${MCP_API_TOKEN}"},
                    )
                },
            )
        )


def test_tool_results_streamed_as_user_turns_are_captured():
    # Claude Code's stream-json returns each tool's output inside a `user`
    # event; before this was parsed, every claude-code transcript silently
    # lost its tool results.
    stream = "\n".join(
        json.dumps(e)
        for e in [
            {"type": "user", "message": {"content": [{"type": "text", "text": "go"}]}},
            {
                "type": "assistant",
                "message": {
                    "content": [
                        {
                            "type": "tool_use",
                            "id": "toolu_1",
                            "name": "mcp__deployments__lookup",
                            "input": {"service": "checkout-api"},
                        }
                    ]
                },
            },
            {
                "type": "user",
                "message": {
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_1",
                            "content": [
                                {"type": "text", "text": '{"ticket": "CHG-1"}'}
                            ],
                        }
                    ]
                },
            },
            {
                "type": "user",
                "message": {
                    "content": [
                        {"type": "tool_result", "tool_use_id": "t2", "content": "ok"}
                    ]
                },
            },
            {"type": "result", "result": "Ticket CHG-1."},
        ]
    )
    report = ClaudeCodeHarness()._read(
        ProcessResult(stdout=stream, stderr="", returncode=0, timed_out=False),
        run_context(),
    )
    transcript, final = report.transcript, report.final_output
    assert [(t.role, t.tool_output) for t in transcript] == [
        ("tool_use", None),
        ("tool_result", '{"ticket": "CHG-1"}'),
        ("tool_result", "ok"),
    ]
    assert final == "Ticket CHG-1."


def test_claude_harness_stops_the_run_on_an_unavailable_model(
    monkeypatch, tmp_path
) -> None:
    """A model the API does not know fails every attempt the same way: stop."""

    # Recorded from `claude -p ... --output-format stream-json --verbose
    # --model claude-bogus-9` (issue #139), trimmed to the fields read.
    def fake_run(cmd, **kwargs):
        message = (
            "There's an issue with the selected model (claude-bogus-9). It may "
            "not exist or you may not have access to it. Run --model to pick a "
            "different model."
        )
        stdout = "\n".join(
            [
                json.dumps({"type": "system", "subtype": "init"}),
                json.dumps(
                    {
                        "type": "assistant",
                        "message": {
                            "model": "<synthetic>",
                            "content": [{"type": "text", "text": message}],
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "result",
                        "subtype": "success",
                        "is_error": True,
                        "api_error_status": 404,
                        "terminal_reason": "api_error",
                        "result": message,
                    }
                ),
            ]
        )
        return subprocess.CompletedProcess(
            cmd, 1, stdout=stdout, stderr="[claude-code:unrecognized_model]"
        )

    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError) as exc:
        ClaudeCodeHarness(model="claude-bogus-9").run(
            run_context(
                prompt="hello",
                model=None,
                timeout=30,
                isolated_home=str(tmp_path / "home"),
                extra_path=[],
            )
        )

    message = str(exc.value)
    assert "claude-bogus-9" in message
    assert "--model" in message


def _claude_on_attempt_path(monkeypatch, tmp_path) -> Path:
    """A `claude` only the attempt's PATH prefixes reach, so the test owns it."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    claude = bin_dir / ("claude.CMD" if os.name == "nt" else "claude")
    claude.write_text("#!/bin/sh\n")
    claude.chmod(0o755)
    monkeypatch.setenv("PATH", "/nonexistent")
    monkeypatch.setattr(
        ClaudeCodeHarness, "_path_prefixes", lambda self: [str(bin_dir)]
    )
    return claude


def test_an_unavailable_model_names_the_claude_that_ran(monkeypatch, tmp_path) -> None:
    claude = _claude_on_attempt_path(monkeypatch, tmp_path)

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="2.1.281 (Claude Code)\n", stderr=""
            )
        result = {
            "type": "result",
            "is_error": True,
            "api_error_status": 404,
            "result": "There's an issue with the selected model (claude-bogus-9).",
        }
        return subprocess.CompletedProcess(cmd, 1, stdout=json.dumps(result), stderr="")

    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError) as exc:
        ClaudeCodeHarness(model="claude-bogus-9").run(
            run_context(prompt="hello", isolated_home=str(tmp_path / "home"))
        )

    assert f"Caliper ran {claude} (2.1.281 (Claude Code))" in str(exc.value)


def test_a_claude_that_crashes_at_startup_is_named(monkeypatch, tmp_path) -> None:
    """Its `--version` crashes too, so the message names the path alone."""
    claude = _claude_on_attempt_path(monkeypatch, tmp_path)

    def fake_run(cmd, **kwargs):
        stderr = "\n".join(
            [
                "file:///opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/cli.js:470",
                "TypeError: Cannot read properties of undefined (reading 'prototype')",
                "Node.js v25.1.0",
            ]
        )
        return subprocess.CompletedProcess(cmd, 1, stdout="", stderr=stderr)

    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError) as exc:
        ClaudeCodeHarness().run(
            run_context(prompt="hello", isolated_home=str(tmp_path / "home"))
        )

    message = str(exc.value)
    assert "Claude CLI crashed during startup" in message
    assert f"Caliper ran {claude}, which returned" in message


def test_a_claude_that_rejects_an_option_is_named(monkeypatch, tmp_path) -> None:
    claude = _claude_on_attempt_path(monkeypatch, tmp_path)

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="1.0.0 (Claude Code)\n", stderr=""
            )
        return subprocess.CompletedProcess(
            cmd, 1, stdout="", stderr="error: unknown option '--strict-mcp-config'\n"
        )

    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError) as exc:
        ClaudeCodeHarness().run(
            run_context(prompt="hello", isolated_home=str(tmp_path / "home"))
        )

    message = str(exc.value)
    assert "does not accept an option Caliper passed" in message
    assert f"Caliper ran {claude} (1.0.0 (Claude Code))" in message
    assert "unknown option '--strict-mcp-config'" in message


def test_claude_harness_leaves_an_agent_writing_about_a_404_alone(
    monkeypatch, tmp_path
) -> None:
    """Only the CLI's own error envelope stops the run, not the agent's words."""

    def fake_run(cmd, **kwargs):
        stdout = "\n".join(
            [
                json.dumps(
                    {
                        "type": "assistant",
                        "message": {
                            "content": [
                                {"type": "text", "text": "The API returned 404."}
                            ]
                        },
                    }
                ),
                json.dumps({"type": "result", "result": "The API returned 404."}),
            ]
        )
        return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

    patch_cli_calls(monkeypatch, fake_run)

    result = ClaudeCodeHarness().run(
        run_context(
            prompt="hello",
            model=None,
            timeout=30,
            isolated_home=str(tmp_path / "home"),
            extra_path=[],
        )
    )

    assert result.final_output == "The API returned 404."


@pytest.mark.parametrize(
    ("platform", "keychain", "seeded", "expected"),
    [
        # macOS: a Keychain entry wins over a possibly stale file (#180).
        ("darwin", "keychain", "stale-file", "keychain"),
        ("darwin", None, "file", "file"),
        ("darwin", "keychain", None, "keychain"),
        ("darwin", None, None, None),
        # Elsewhere the file is the only source.
        ("linux", "keychain", "file", "file"),
    ],
)
def test_claude_harness_credentials_source(
    monkeypatch, tmp_path, platform, keychain, seeded, expected
) -> None:
    real = tmp_path / "real"
    (real / ".claude").mkdir(parents=True)
    if seeded is not None:
        (real / ".claude" / ".credentials.json").write_text(seeded)
    monkeypatch.setattr(
        ClaudeCodeHarness, "user_config_home", lambda self: real / ".claude"
    )
    monkeypatch.setattr("caliper.harness.claude_code.sys.platform", platform)
    harness = ClaudeCodeHarness()
    monkeypatch.setattr(harness, "_capture_output", lambda cmd, timeout: keychain)
    ctx = run_context(isolated_home=str(tmp_path / "iso"))

    harness.stage_home(ctx)

    creds = harness._credentials_file(ctx)
    assert (creds.read_text() if creds.exists() else None) == expected


def _login(minutes_left: float, refresh: str = "rt-1") -> str:
    expires = int((time.time() + minutes_left * 60) * 1000)
    return json.dumps(
        {
            "claudeAiOauth": {
                "accessToken": f"at-{refresh}",
                "refreshToken": refresh,
                "expiresAt": expires,
            }
        }
    )


def _staged_login(monkeypatch, tmp_path, keychain: list[str], attempts: int = 1):
    """Stage ``attempts`` homes against a Keychain that serves ``keychain`` in turn."""
    monkeypatch.setattr("caliper.harness.claude_code.sys.platform", "darwin")
    harness = ClaudeCodeHarness()
    served = iter(keychain)
    current = [next(served)]
    monkeypatch.setattr(harness, "_capture_output", lambda cmd, timeout: current[0])
    refreshes = []

    def refresh(prompt, **kwargs):
        refreshes.append(prompt)
        current[0] = next(served, current[0])

    monkeypatch.setattr(harness, "run_prompt", refresh)
    homes = []
    for i in range(attempts):
        ctx = run_context(isolated_home=str(tmp_path / f"iso{i}"))
        harness.stage_home(ctx)
        homes.append(json.loads(harness._credentials_file(ctx).read_text()))
    return homes, refreshes


def test_an_attempt_gets_the_login_without_its_refresh_token(monkeypatch, tmp_path):
    """Its refreshes would go nowhere, and two at once revoke the login (#324)."""
    [home], refreshes = _staged_login(monkeypatch, tmp_path, [_login(60)])

    assert "refreshToken" not in home["claudeAiOauth"]
    assert home["claudeAiOauth"]["accessToken"] == "at-rt-1"
    assert refreshes == []


def test_a_login_about_to_expire_is_refreshed_once_on_the_host(monkeypatch, tmp_path):
    homes, refreshes = _staged_login(
        monkeypatch, tmp_path, [_login(2), _login(480, "rt-2")], attempts=3
    )

    assert len(refreshes) == 1
    assert [h["claudeAiOauth"]["accessToken"] for h in homes] == ["at-rt-2"] * 3
    assert all("refreshToken" not in h["claudeAiOauth"] for h in homes)


def test_a_login_the_host_cannot_refresh_is_tried_once(monkeypatch, tmp_path):
    """A lapsed login is the attempt's to report, not a host call per attempt."""
    homes, refreshes = _staged_login(monkeypatch, tmp_path, [_login(-60)], attempts=3)

    assert len(refreshes) == 1
    assert all("refreshToken" not in h["claudeAiOauth"] for h in homes)


def test_a_file_login_is_copied_again_after_the_host_refresh(monkeypatch, tmp_path):
    monkeypatch.setattr("caliper.harness.claude_code.sys.platform", "linux")
    config = tmp_path / "real" / ".claude"
    config.mkdir(parents=True)
    (config / ".credentials.json").write_text(_login(-60))
    monkeypatch.setattr(ClaudeCodeHarness, "user_config_home", lambda self: config)
    harness = ClaudeCodeHarness()
    monkeypatch.setattr(
        harness,
        "run_prompt",
        lambda prompt, **kw: (config / ".credentials.json").write_text(
            _login(480, "rt-2")
        ),
    )
    ctx = run_context(isolated_home=str(tmp_path / "iso"))

    harness.stage_home(ctx)

    home = json.loads(harness._credentials_file(ctx).read_text())["claudeAiOauth"]
    assert home["accessToken"] == "at-rt-2"
    assert "refreshToken" not in home
    # The operator's own file keeps its refresh token.
    assert "refreshToken" in (config / ".credentials.json").read_text()


@pytest.mark.parametrize(
    ("config_dir", "service"),
    [
        (None, "Claude Code-credentials"),
        # The CLI suffixes the entry with the config dir's sha256, first 8 hex.
        ("/Users/op/.claude-work", "Claude Code-credentials-a749a638"),
    ],
)
def test_claude_harness_reads_the_keychain_entry_of_the_selected_config_dir(
    monkeypatch, tmp_path, config_dir, service
) -> None:
    if config_dir is not None:
        monkeypatch.setenv("CLAUDE_CONFIG_DIR", config_dir)
    monkeypatch.setattr("caliper.harness.claude_code.sys.platform", "darwin")
    harness = ClaudeCodeHarness()
    asked = []
    monkeypatch.setattr(
        harness, "_capture_output", lambda cmd, timeout: asked.append(cmd)
    )

    harness.stage_home(run_context(isolated_home=str(tmp_path / "iso")))

    assert asked == [["security", "find-generic-password", "-s", service, "-w"]]


@pytest.mark.parametrize(
    "message",
    [
        "Failed to authenticate: OAuth session expired and could not be refreshed",
        "Failed to authenticate",
        "OAuth session expired",
        "Please run /login",
        "Invalid API key",
    ],
)
@pytest.mark.parametrize("channel", ["result", "stdout", "stderr"])
def test_claude_harness_expired_login_is_configuration_error(
    monkeypatch, tmp_path, message, channel
):

    def fake_run(cmd, **kwargs):
        return subprocess.CompletedProcess(
            cmd,
            1,
            stdout=(
                json.dumps({"type": "result", "is_error": True, "result": message})
                if channel == "result"
                else message
                if channel == "stdout"
                else ""
            ),
            stderr=message if channel == "stderr" else "",
        )

    patch_cli_calls(monkeypatch, fake_run)
    monkeypatch.setattr(
        "caliper.harness.claude_code.shutil.which",
        lambda name, path=None: f"/opt/bin/{name}",
    )
    with pytest.raises(LoginRequired) as exc:
        ClaudeCodeHarness().run(run_context(isolated_home=str(tmp_path / "home")))

    assert message in str(exc.value)
    assert "Run `/opt/bin/claude auth login`" in str(exc.value)
    assert "retry" in str(exc.value)
    assert exc.value.command == ["/opt/bin/claude", "auth", "login"]


def test_claude_harness_bare_401_is_configuration_error(monkeypatch, tmp_path):
    def fake_run(cmd, **kwargs):
        envelope = {
            "type": "result",
            "is_error": True,
            "api_error_status": 401,
            "result": "Request failed",
        }
        return subprocess.CompletedProcess(
            cmd, 1, stdout=json.dumps(envelope), stderr=""
        )

    patch_cli_calls(monkeypatch, fake_run)
    monkeypatch.setattr(
        "caliper.harness.claude_code.shutil.which",
        lambda name, path=None: f"/opt/bin/{name}",
    )
    with pytest.raises(LoginRequired) as exc:
        ClaudeCodeHarness().run(run_context(isolated_home=str(tmp_path / "home")))

    assert "API error 401: Request failed" in str(exc.value)
    assert "Run `/opt/bin/claude auth login`" in str(exc.value)
    assert exc.value.command == ["/opt/bin/claude", "auth", "login"]


def test_claude_harness_org_without_access_is_not_a_login(monkeypatch, tmp_path):
    """Logging in again cannot fix an organization that turned Claude Code off."""

    def fake_run(cmd, **kwargs):
        return subprocess.CompletedProcess(
            cmd,
            1,
            stdout="",
            stderr="Your organization does not have access to Claude Code.",
        )

    patch_cli_calls(monkeypatch, fake_run)
    with pytest.raises(HarnessConfigurationError) as exc:
        ClaudeCodeHarness().run(run_context(isolated_home=str(tmp_path / "home")))

    assert type(exc.value) is HarnessConfigurationError
    assert "ask your admin" in str(exc.value)


@pytest.mark.parametrize("exit_code", [0, 1])
def test_claude_harness_agent_discussing_expired_login_is_not_configuration_error(
    monkeypatch, tmp_path, exit_code
):
    message = "Failed to authenticate: OAuth session expired. Please run /login. Invalid API key."

    def fake_run(cmd, **kwargs):
        stdout = "\n".join(
            [
                json.dumps(
                    {
                        "type": "assistant",
                        "message": {"content": [{"type": "text", "text": message}]},
                    }
                ),
                json.dumps({"type": "result", "is_error": False, "result": message}),
            ]
        )
        return subprocess.CompletedProcess(cmd, exit_code, stdout=stdout, stderr="")

    patch_cli_calls(monkeypatch, fake_run)
    result = ClaudeCodeHarness().run(run_context(isolated_home=str(tmp_path / "home")))
    assert result.final_output == message
    assert result.refusal is None


def test_claude_harness_skips_a_stream_line_that_is_json_but_not_an_event(
    monkeypatch, tmp_path
) -> None:
    """A stray scalar in the stream (a tool's bare ``42``) is not an event."""

    def fake_run(cmd, **kwargs):
        stdout = "\n".join(
            [
                "42",
                json.dumps(
                    {
                        "type": "assistant",
                        "message": {"content": [{"type": "text", "text": "done"}]},
                    }
                ),
                '"text"',
                json.dumps(
                    {
                        "type": "result",
                        "result": "done",
                        "usage": {"input_tokens": 3, "output_tokens": 4},
                    }
                ),
            ]
        )
        return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

    patch_cli_calls(monkeypatch, fake_run)

    result = ClaudeCodeHarness(model="claude-test").run(
        run_context(prompt="Go", timeout=30, isolated_home=str(tmp_path / "home"))
    )

    assert result.final_output == "done"
    assert result.usage.total_tokens == 7


def test_prompt_cli_missing_looks_up_claude_on_the_prompt_path(
    monkeypatch, tmp_path: Path
) -> None:
    """The judge preflight asks the same PATH the judge's prompt call will get."""
    import caliper.harness.claude_code as claude_code

    monkeypatch.setattr(claude_code, "preferred_nvm_node_bin", lambda: None)
    monkeypatch.setenv("PATH", str(tmp_path))
    harness = ClaudeCodeHarness()

    assert harness.prompt_cli_missing()

    # A .cmd shim is what Windows resolves through PATHEXT; the bare name,
    # made executable, is what POSIX does.
    for name in ("claude", "claude.cmd"):
        cli = tmp_path / name
        cli.write_text("")
        cli.chmod(0o755)

    assert not harness.prompt_cli_missing()


def test_claude_login_uses_the_claude_an_attempt_reaches(monkeypatch, tmp_path):
    # A Homebrew-only claude is on the attempt's PATH prefixes, not the caller's.
    claude = tmp_path / ("claude.CMD" if os.name == "nt" else "claude")
    claude.write_text("#!/bin/sh\n")
    claude.chmod(0o755)
    monkeypatch.setenv("PATH", "/usr/bin:/bin")
    monkeypatch.setattr(
        ClaudeCodeHarness, "_path_prefixes", lambda self: [str(tmp_path)]
    )

    assert ClaudeCodeHarness().login_command() == [str(claude), "auth", "login"]


def test_claude_cli_version_probes_the_claude_an_attempt_reaches(monkeypatch, tmp_path):
    """Not the caller's PATH: a Homebrew-only claude is on the attempt's prefixes."""
    claude = tmp_path / ("claude.CMD" if os.name == "nt" else "claude")
    claude.write_text("#!/bin/sh\n")
    claude.chmod(0o755)
    monkeypatch.setenv("PATH", "/usr/bin:/bin")
    monkeypatch.setattr(
        ClaudeCodeHarness, "_path_prefixes", lambda self: [str(tmp_path)]
    )
    probes: list[list[str]] = []

    paths: list[str] = []

    def fake_run(cmd, **kwargs):
        probes.append(cmd)
        paths.append(kwargs["env"]["PATH"])
        return subprocess.CompletedProcess(
            cmd, 0, stdout="2.1.281 (Claude Code)\n", stderr=""
        )

    monkeypatch.setattr("caliper.harness.base.subprocess.run", fake_run)

    assert ClaudeCodeHarness().cli_version() == "2.1.281 (Claude Code)"
    assert probes == [[str(claude), "--version"]]
    # Run under that PATH too: `claude` is a Node script, and its `node` may be
    # reachable only through the same prefixes.
    assert paths[0].split(os.pathsep)[0] == str(tmp_path)


def test_claude_judge_cli_version_probes_the_claude_a_prompt_reaches(
    monkeypatch, tmp_path
):
    """A bare prompt gets nvm's Node ahead of PATH, but not the Homebrew prefixes."""
    import caliper.harness.claude_code as claude_code

    claude = tmp_path / ("claude.CMD" if os.name == "nt" else "claude")
    claude.write_text("#!/bin/sh\n")
    claude.chmod(0o755)
    monkeypatch.setenv("PATH", "/usr/bin:/bin")
    monkeypatch.setattr(claude_code, "preferred_nvm_node_bin", lambda: str(tmp_path))
    monkeypatch.setattr(ClaudeCodeHarness, "_path_prefixes", lambda self: [])
    probes: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        probes.append(cmd)
        return subprocess.CompletedProcess(
            cmd, 0, stdout="2.1.281 (Claude Code)\n", stderr=""
        )

    monkeypatch.setattr("caliper.harness.base.subprocess.run", fake_run)

    assert ClaudeCodeHarness().cli_version(prompt=True) == "2.1.281 (Claude Code)"
    assert probes == [[str(claude), "--version"]]


def _claude_timed_proc(
    pairs: list[tuple[float, dict]],
    *,
    timed_out: bool = False,
    end_monotonic: float | None = None,
) -> ProcessResult:
    lines = [(ts, json.dumps(ev)) for ts, ev in pairs]
    stdout = "\n".join(line for _, line in lines)
    return ProcessResult(
        stdout=stdout,
        stderr="",
        returncode=124 if timed_out else 0,
        timed_out=timed_out,
        stdout_lines=lines,
        end_monotonic=end_monotonic,
    )


def _claude_tool_use(
    tid: str,
    name: str = "Bash",
    inp: dict | None = None,
    *,
    parent_tool_use_id: str | None = None,
) -> dict:
    return {
        "type": "assistant",
        "parent_tool_use_id": parent_tool_use_id,
        "message": {
            "content": [
                {
                    "type": "tool_use",
                    "id": tid,
                    "name": name,
                    "input": inp or {"command": "echo ok"},
                }
            ]
        },
    }


def _claude_tool_result(
    tid: str,
    content: str = "ok",
    *,
    parent_tool_use_id: str | None = None,
) -> dict:
    return {
        "type": "user",
        "parent_tool_use_id": parent_tool_use_id,
        "message": {
            "content": [{"type": "tool_result", "tool_use_id": tid, "content": content}]
        },
    }


def test_claude_tool_time_sequential_calls() -> None:
    proc = _claude_timed_proc(
        [
            (10.0, _claude_tool_use("t1", "Bash")),
            (12.5, _claude_tool_result("t1", "a")),
            (14.0, _claude_tool_use("t2", "Read", {"path": "x.py"})),
            (15.5, _claude_tool_result("t2", "b")),
            (16.0, {"type": "result", "result": "done"}),
        ]
    )
    report = ClaudeCodeHarness()._read(proc, run_context())

    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_turns] == [
        pytest.approx(2.5),
        pytest.approx(1.5),
    ]
    assert report.tool_seconds == pytest.approx(4.0)


def test_claude_tool_time_parallel_overlapping_calls() -> None:
    proc = _claude_timed_proc(
        [
            (10.0, _claude_tool_use("t1", "Bash")),
            (11.0, _claude_tool_use("t2", "Read")),
            (14.0, _claude_tool_result("t1", "a")),
            (15.5, _claude_tool_result("t2", "b")),
            (16.0, {"type": "result", "result": "done"}),
        ]
    )
    report = ClaudeCodeHarness()._read(proc, run_context())

    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_turns] == [
        pytest.approx(4.0),
        pytest.approx(4.5),
    ]
    # Wall union of [10.0, 14.0] and [11.0, 15.5] is 5.5, strictly less than 8.5 sum.
    assert report.tool_seconds == pytest.approx(5.5)


def test_claude_tool_time_excludes_subagent_calls() -> None:
    proc = _claude_timed_proc(
        [
            (10.0, _claude_tool_use("t_agent", "Agent", {"prompt": "work"})),
            (
                12.0,
                _claude_tool_use("t_sub", "Bash", parent_tool_use_id="t_agent"),
            ),
            (
                15.0,
                _claude_tool_result("t_sub", "sub ok", parent_tool_use_id="t_agent"),
            ),
            (20.0, _claude_tool_result("t_agent", "agent done")),
            (21.0, {"type": "result", "result": "done"}),
        ]
    )
    report = ClaudeCodeHarness()._read(proc, run_context())

    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_turns] == [
        pytest.approx(10.0),
        pytest.approx(3.0),
    ]
    # Subagent tool interval is nested inside Agent and must not be double-counted.
    assert report.tool_seconds == pytest.approx(10.0)


def test_claude_tool_time_zero_tool_clean_run_vs_untimed_mock() -> None:
    live_zero = _claude_timed_proc(
        [
            (1.0, {"type": "system", "subtype": "init"}),
            (
                1.5,
                {
                    "type": "assistant",
                    "message": {"content": [{"type": "text", "text": "hello"}]},
                },
            ),
            (2.0, {"type": "result", "result": "hello"}),
        ]
    )
    assert ClaudeCodeHarness()._read(live_zero, run_context()).tool_seconds == 0.0

    live_unparsed = ProcessResult(
        stdout="not-json",
        stderr="",
        returncode=1,
        timed_out=False,
        stdout_lines=[(1.0, "not-json")],
    )
    assert ClaudeCodeHarness()._read(live_unparsed, run_context()).tool_seconds is None

    untimed_with_tools = ProcessResult(
        stdout="\n".join(
            json.dumps(ev)
            for ev in [
                _claude_tool_use("t1", "Bash"),
                _claude_tool_result("t1", "ok"),
                {"type": "result", "result": "done"},
            ]
        ),
        stderr="",
        returncode=0,
        timed_out=False,
    )
    report = ClaudeCodeHarness()._read(untimed_with_tools, run_context())
    assert report.tool_seconds is None
    assert [t.duration_seconds for t in report.transcript if t.role == "tool_use"] == [
        None
    ]


def test_claude_tool_time_closes_hung_tool_on_timeout() -> None:
    proc = _claude_timed_proc(
        [
            (10.0, _claude_tool_use("t1", "Bash")),
            (12.0, _claude_tool_result("t1", "done")),
            (14.0, _claude_tool_use("t2", "Bash")),
            (
                15.0,
                _claude_tool_use("t_sub", "Read", parent_tool_use_id="t2"),
            ),
        ],
        timed_out=True,
        end_monotonic=22.0,
    )
    report = ClaudeCodeHarness()._read(proc, run_context())

    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_turns] == [
        pytest.approx(2.0),
        pytest.approx(8.0),
        pytest.approx(7.0),
    ]
    # Top-level intervals [10.0, 12.0] and [14.0, 22.0] => 10.0s (subagent excluded).
    assert report.tool_seconds == pytest.approx(10.0)


def test_claude_tool_time_falls_back_to_persisted_session_jsonl(tmp_path: Path) -> None:
    session_id = "sess-42"
    proj = tmp_path / ".claude" / "projects" / "-work"
    proj.mkdir(parents=True)
    session_rows = [
        # Planted history turn must not be counted.
        {
            "type": "assistant",
            "timestamp": "2026-12-05T14:59:00.000Z",
            "message": {
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_planted_1",
                        "name": "Bash",
                        "input": {},
                    }
                ]
            },
        },
        {
            "type": "user",
            "timestamp": "2026-12-05T14:59:50.000Z",
            "message": {
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_planted_1",
                        "content": "planted",
                    }
                ]
            },
        },
        {
            "type": "assistant",
            "timestamp": "2026-12-05T15:00:00.000Z",
            "message": {
                "content": [
                    {"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}
                ]
            },
        },
        {
            "type": "assistant",
            "timestamp": "2026-12-05T15:00:01.000Z",
            "message": {
                "content": [
                    {"type": "tool_use", "id": "t2", "name": "Read", "input": {}}
                ]
            },
        },
        {
            "type": "assistant",
            "isSidechain": True,
            "timestamp": "2026-12-05T15:00:01.500Z",
            "message": {
                "content": [
                    {"type": "tool_use", "id": "t_sub", "name": "Grep", "input": {}}
                ]
            },
        },
        {
            "type": "user",
            "timestamp": "2026-12-05T15:00:03.000Z",
            "message": {
                "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "a"}
                ]
            },
        },
        {
            "type": "user",
            "timestamp": "2026-12-05T15:00:04.500Z",
            "message": {
                "content": [
                    {"type": "tool_result", "tool_use_id": "t2", "content": "b"}
                ]
            },
        },
        {
            "type": "user",
            "isSidechain": True,
            "timestamp": "2026-12-05T15:00:06.000Z",
            "message": {
                "content": [
                    {"type": "tool_result", "tool_use_id": "t_sub", "content": "c"}
                ]
            },
        },
    ]
    (proj / f"{session_id}.jsonl").write_text(
        "\n".join(json.dumps(r) for r in session_rows) + "\n", encoding="utf-8"
    )

    stdout = "\n".join(
        json.dumps(ev)
        for ev in [
            {"type": "system", "subtype": "init", "session_id": session_id},
            _claude_tool_use("t1", "Bash"),
            _claude_tool_use("t2", "Read"),
            _claude_tool_use("t_sub", "Grep", parent_tool_use_id="t1"),
            _claude_tool_result("t1", "a"),
            _claude_tool_result("t2", "b"),
            _claude_tool_result("t_sub", "c", parent_tool_use_id="t1"),
            {"type": "result", "session_id": session_id, "result": "done"},
        ]
    )
    proc = ProcessResult(stdout=stdout, stderr="", returncode=0, timed_out=False)
    report = ClaudeCodeHarness()._read(proc, run_context(isolated_home=str(tmp_path)))

    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_turns] == [
        pytest.approx(3.0),
        pytest.approx(3.5),
        pytest.approx(4.5),
    ]
    # Union of top-level [0.0, 3.0] and [1.0, 4.5] is 4.5s (sidechain + planted ignored).
    assert report.tool_seconds == pytest.approx(4.5)


def test_claude_tool_time_session_jsonl_zero_tool_run(tmp_path: Path) -> None:
    session_id = "sess-zero"
    proj = tmp_path / ".claude" / "projects" / "-work"
    proj.mkdir(parents=True)
    rows = [
        {
            "type": "assistant",
            "timestamp": "2026-12-05T15:00:00.000Z",
            "message": {"content": [{"type": "text", "text": "No tools needed."}]},
        }
    ]
    (proj / f"{session_id}.jsonl").write_text(
        "\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8"
    )
    stdout = "\n".join(
        json.dumps(ev)
        for ev in [
            {"type": "system", "subtype": "init", "session_id": session_id},
            {
                "type": "assistant",
                "message": {"content": [{"type": "text", "text": "No tools needed."}]},
            },
            {"type": "result", "session_id": session_id, "result": "No tools needed."},
        ]
    )
    proc = ProcessResult(stdout=stdout, stderr="", returncode=0, timed_out=False)
    report = ClaudeCodeHarness()._read(proc, run_context(isolated_home=str(tmp_path)))

    assert report.tool_seconds == 0.0


def test_claude_tool_time_error_only_result_stays_none() -> None:
    err_proc = _claude_timed_proc(
        [
            (
                1.0,
                {
                    "type": "result",
                    "is_error": True,
                    "api_error_status": 500,
                    "result": "server error",
                },
            )
        ]
    )
    assert ClaudeCodeHarness()._read(err_proc, run_context()).tool_seconds is None

    ok_proc = _claude_timed_proc([(1.0, {"type": "result", "result": "ok"})])
    assert ClaudeCodeHarness()._read(ok_proc, run_context()).tool_seconds == 0.0


@pytest.mark.parametrize(
    ("raw", "expected_norm"),
    [
        ("2026-12-05T15:00:00.5Z", "2026-12-05T15:00:00.500000+00:00"),
        ("2026-12-05T15:00:00.12z", "2026-12-05T15:00:00.120000+00:00"),
        ("2026-12-05T15:00:00.1234Z", "2026-12-05T15:00:00.123400+00:00"),
        ("2026-12-05T15:00:00.12345+02:00", "2026-12-05T15:00:00.123450+02:00"),
        ("2026-12-05T15:00:00.1234567Z", "2026-12-05T15:00:00.123456+00:00"),
        ("2026-12-05T15:00:00.123456789Z", "2026-12-05T15:00:00.123456+00:00"),
    ],
)
def test_claude_iso_epoch_normalizes_fractional_digits_for_py310(
    raw: str, expected_norm: str
) -> None:
    from caliper.harness.claude_code import _iso_epoch, _normalize_iso

    assert _normalize_iso(raw) == expected_norm
    epoch = _iso_epoch(raw)
    assert epoch is not None
    assert math.isfinite(epoch)


def test_claude_session_jsonl_escapes_glob_session_id_and_handles_nanos(
    tmp_path: Path,
) -> None:
    proj = tmp_path / ".claude" / "projects" / "-work"
    proj.mkdir(parents=True)
    # Unrelated session that a wildcard session_id must NOT match.
    (proj / "real-sess.jsonl").write_text(
        json.dumps(
            {
                "type": "assistant",
                "timestamp": "2026-12-05T15:00:00.0Z",
                "message": {
                    "content": [
                        {"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}
                    ]
                },
            }
        )
        + "\n"
        + json.dumps(
            {
                "type": "user",
                "timestamp": "2026-12-05T15:00:02.500000000Z",
                "message": {
                    "content": [
                        {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}
                    ]
                },
            }
        )
        + "\n",
        encoding="utf-8",
    )
    wildcard_stdout = "\n".join(
        json.dumps(ev)
        for ev in [
            {"type": "system", "subtype": "init", "session_id": "*"},
            _claude_tool_use("t1", "Bash"),
            _claude_tool_result("t1", "ok"),
        ]
    )
    wildcard_proc = ProcessResult(
        stdout=wildcard_stdout, stderr="", returncode=0, timed_out=False
    )
    wildcard_report = ClaudeCodeHarness()._read(
        wildcard_proc, run_context(isolated_home=str(tmp_path))
    )
    assert wildcard_report.tool_seconds is None

    # Matching session with 1-digit and 9-digit fractional seconds parses cleanly.
    exact_stdout = "\n".join(
        json.dumps(ev)
        for ev in [
            {"type": "system", "subtype": "init", "session_id": "real-sess"},
            _claude_tool_use("t1", "Bash"),
            _claude_tool_result("t1", "ok"),
        ]
    )
    exact_proc = ProcessResult(
        stdout=exact_stdout, stderr="", returncode=0, timed_out=False
    )
    exact_report = ClaudeCodeHarness()._read(
        exact_proc, run_context(isolated_home=str(tmp_path))
    )
    assert exact_report.tool_seconds == pytest.approx(2.5)


def test_claude_tool_time_preserves_first_start_ts_and_guards_non_finite() -> None:
    proc = ProcessResult(
        stdout="",
        stderr="",
        returncode=0,
        timed_out=False,
        stdout_lines=[
            (10.0, json.dumps(_claude_tool_use("t1", "Bash"))),
            # Duplicate start frame with later timestamp must not overwrite 10.0.
            (12.0, json.dumps(_claude_tool_use("t1", "Bash"))),
            (14.5, json.dumps(_claude_tool_result("t1", "ok"))),
            # Malformed non-finite/bool live timestamps must be ignored safely.
            (float("nan"), json.dumps(_claude_tool_use("t_bad", "Read"))),
            (True, json.dumps(_claude_tool_result("t_bad", "ok"))),
        ],
    )
    report = ClaudeCodeHarness()._read(proc, run_context())

    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert tool_turns[0].duration_seconds == pytest.approx(4.5)
    assert tool_turns[2].duration_seconds is None
    assert report.tool_seconds == pytest.approx(4.5)
