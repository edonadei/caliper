from __future__ import annotations

import io
import json
import os
import subprocess
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # Python 3.10, where tomllib is not yet stdlib
    import tomli as tomllib

import pytest
from conftest import patch_cli_calls, run_context

from caliper.harness.base import (
    HarnessConfigurationError,
    LoginRequired,
    ProcessResult,
    RunContext,
)
from caliper.harness.codex import CODEX_CONFIG, NO_ACCOUNT_CONNECTORS, CodexHarness
from caliper.harness.user_layer import UNLISTED_MCP
from caliper.schema.spec import McpServer
from caliper.skills import resolve_skills


def test_codex_installs_the_skill_and_leaves_the_prompt_alone(
    monkeypatch, tmp_path
) -> None:
    skill_dir = tmp_path / "src"
    skill_dir.mkdir()
    (skill_dir / "SKILL.md").write_text(
        "---\nname: careful\ndescription: test\n---\n\nUse caliper carefully."
    )
    refs = resolve_skills([str(skill_dir / "SKILL.md")], tmp_path)
    calls = []

    def fake_which(name: str) -> str:
        assert name == "codex"
        return "codex.cmd"

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd == ["codex.cmd", "--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.132.0\n", stderr=""
            )
        assert cmd[:2] == ["codex.cmd", "exec"]
        assert cmd[-1] == "-"
        # Codex has no force-load flag and caliper no longer invents one: the
        # prompt on stdin is exactly what the spec authored.
        assert kwargs["input"] == "Validate the spec"
        # The agent works in the attempt workdir, not its config home (#130).
        assert kwargs["cwd"] == str(tmp_path / "work")
        return subprocess.CompletedProcess(cmd, 0, stdout="VALID\n", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", fake_which)
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    patch_cli_calls(monkeypatch, fake_run)

    result = CodexHarness().run(
        run_context(
            prompt="Validate the spec",
            skill_refs=refs,
            model="test-model",
            timeout=30,
            isolated_home=str(tmp_path),
            workdir=str(tmp_path / "work"),
            extra_path=[str(tmp_path / "bin")],
        )
    )

    assert result.exit_code == 0
    assert result.final_output == "VALID"
    # Installed at codex's own skills root, under its frontmatter name.
    assert (tmp_path / ".codex" / "skills" / "careful" / "SKILL.md").exists()
    exec_cmd = calls[1][0]
    assert "--model" in exec_cmd
    assert exec_cmd[exec_cmd.index("--model") + 1] == "test-model"
    assert "--skip-git-repo-check" in exec_cmd
    assert "--dangerously-bypass-approvals-and-sandbox" in exec_cmd
    assert "--json" in exec_cmd


def test_codex_cli_omits_model_when_unspecified(monkeypatch, tmp_path) -> None:
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd == ["codex", "--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.132.0\n", stderr=""
            )
        return subprocess.CompletedProcess(cmd, 0, stdout="OK\n", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    patch_cli_calls(monkeypatch, fake_run)

    result = CodexHarness().run(
        run_context(
            prompt="Hello",
            model=None,
            timeout=12,
            isolated_home=str(tmp_path),
        )
    )

    assert result.exit_code == 0
    exec_cmd = calls[1][0]
    assert "--model" not in exec_cmd


def test_codex_cli_disables_account_apps_and_plugins(monkeypatch, tmp_path) -> None:
    # The ChatGPT login behind auth.json carries hosted connectors
    # (mcp__codex_apps__*) and remote plugins that config.toml's mcp_servers
    # can't reach; the attempt must not see them (#129).
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append(cmd)
        if cmd == ["codex", "--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.145.0\n", stderr=""
            )
        return subprocess.CompletedProcess(cmd, 0, stdout="OK\n", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    patch_cli_calls(monkeypatch, fake_run)

    CodexHarness().run(
        run_context(prompt="Hello", model=None, timeout=12, isolated_home=str(tmp_path))
    )

    exec_cmd = calls[1]
    overrides = [exec_cmd[i + 1] for i, arg in enumerate(exec_cmd) if arg == "-c"]
    assert "features.apps=false" in overrides
    assert "features.plugins=false" in overrides


def test_codex_json_stream_captures_tool_calls(monkeypatch, tmp_path) -> None:
    def fake_run(cmd, **kwargs):
        if cmd == ["codex", "--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.132.0\n", stderr=""
            )
        events = [
            {"type": "thread.started", "thread_id": "thread-1"},
            {"type": "turn.started"},
            {
                "type": "item.started",
                "item": {
                    "id": "item_0",
                    "type": "command_execution",
                    "command": "/bin/zsh -lc pygount --format=summary .",
                    "aggregated_output": "",
                    "exit_code": None,
                    "status": "in_progress",
                },
            },
            {
                "type": "item.completed",
                "item": {
                    "id": "item_0",
                    "type": "command_execution",
                    "command": "/bin/zsh -lc pygount --format=summary .",
                    "aggregated_output": "Python 1 2 0 0\n",
                    "exit_code": 0,
                    "status": "completed",
                },
            },
            {
                "type": "item.completed",
                "item": {"id": "item_1", "type": "agent_message", "text": "done"},
            },
            {"type": "turn.completed", "usage": {}},
        ]
        stdout = "\n".join(json.dumps(event) for event in events)
        return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    patch_cli_calls(monkeypatch, fake_run)

    result = CodexHarness().run(
        run_context(
            prompt="Inspect the repo",
            model=None,
            timeout=12,
            isolated_home=str(tmp_path),
        )
    )

    assert result.final_output == "done"
    assert [turn.role for turn in result.transcript] == [
        "tool_use",
        "tool_result",
        "assistant",
    ]
    assert result.transcript[0].tool_name == "shell"
    assert result.transcript[0].tool_input == {
        "command": "/bin/zsh -lc pygount --format=summary ."
    }
    assert "Python 1 2 0 0" in result.transcript[1].tool_output
    assert "exit_code=0" in result.transcript[1].tool_output


def test_codex_json_stream_keeps_unknown_tool_items(monkeypatch, tmp_path) -> None:
    def fake_run(cmd, **kwargs):
        if cmd == ["codex", "--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.132.0\n", stderr=""
            )
        events = [
            {
                "type": "item.completed",
                "item": {
                    "id": "item_0",
                    "type": "mcp_tool_call",
                    "name": "lookup",
                    "arguments": {"query": "caliper"},
                    "result": "found",
                },
            },
            {
                "type": "item.completed",
                "item": {"id": "item_1", "type": "agent_message", "text": "done"},
            },
        ]
        stdout = "\n".join(json.dumps(event) for event in events)
        return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    patch_cli_calls(monkeypatch, fake_run)

    result = CodexHarness().run(
        run_context(
            prompt="Use a tool",
            model=None,
            timeout=12,
            isolated_home=str(tmp_path),
        )
    )

    assert result.final_output == "done"
    assert result.transcript[0].role == "tool_use"
    assert result.transcript[0].tool_name == "mcp_tool_call"
    assert result.transcript[0].tool_input["name"] == "lookup"


def test_codex_prefers_path_cli_over_app_bundle(monkeypatch, tmp_path) -> None:
    app_cli = tmp_path / "Codex.app" / "Contents" / "Resources" / "codex"
    app_cli.parent.mkdir(parents=True)
    app_cli.write_text("")

    monkeypatch.setattr("caliper.harness.codex.CODEX_APP_CLI", app_cli)
    monkeypatch.delenv("CODEX_CLI_PATH", raising=False)
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")

    assert CodexHarness().cli_path() == "codex"


def test_codex_config_copy_strips_top_level_model(monkeypatch, tmp_path) -> None:
    real_home = tmp_path / "real"
    real_codex_home = real_home / ".codex"
    real_codex_home.mkdir(parents=True)
    (real_codex_home / "auth.json").write_text("{}")
    (real_codex_home / "config.toml").write_text(
        "\n".join(
            [
                'model = "gpt-5.5"',
                'model_reasoning_effort = "medium"',
                "",
                "[profiles.keep]",
                'model = "profile-model"',
            ]
        )
        + "\n"
    )

    isolated_home = tmp_path / "isolated"
    monkeypatch.setattr("caliper.harness.codex.Path.home", lambda: real_home)

    ctx = RunContext(
        task_id="task-001",
        attempt=1,
        prompt="Hello",
        skill_refs=[],
        model=None,
        timeout=12,
        isolated_home=str(isolated_home),
        workdir=str(isolated_home / "work"),
        extra_path=[],
        mcp_servers=None,
    )
    harness = CodexHarness()
    harness.stage_home(ctx)

    copied = (isolated_home / ".codex" / "config.toml").read_text()
    assert 'model = "gpt-5.5"' not in copied
    assert "model_reasoning_effort" not in copied
    assert "profile-model" not in copied
    assert (isolated_home / ".codex" / "auth.json").exists()


def test_codex_fails_clearly_when_cli_is_not_runnable(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex.exe")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )

    def fake_run(cmd, **kwargs):
        raise OSError("access denied")

    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError) as exc:
        CodexHarness(model="fallback-model").run(
            run_context(
                prompt="Hello",
                model=None,
                timeout=12,
                isolated_home=str(tmp_path),
            )
        )

    assert "Caliper runs skills only through CLI agents" in str(exc.value)


def test_codex_fails_clearly_when_cli_requires_newer_version(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )

    def fake_run(cmd, **kwargs):
        if cmd == ["codex", "--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.46.0\n", stderr=""
            )
        return subprocess.CompletedProcess(
            cmd,
            1,
            stdout="",
            stderr=(
                "ERROR: unexpected status 400 Bad Request: "
                '{"detail":"The \'gpt-5.4-mini\' model requires a newer version '
                'of Codex. Please upgrade to the latest app or CLI and try again."}'
            ),
        )

    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError) as exc:
        CodexHarness().run(
            run_context(
                prompt="Hello",
                model="gpt-5.4-mini",
                timeout=12,
                isolated_home=str(tmp_path),
            )
        )

    message = str(exc.value)
    assert "requested model" in message
    assert "Caliper ran codex (codex-cli 0.46.0)" in message
    assert "upgrade the Codex CLI or app" in message
    assert "Hello" not in message


def test_a_codex_that_rejects_an_option_points_at_its_override(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )

    def fake_run(cmd, **kwargs):
        if cmd == ["codex", "--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.46.0\n", stderr=""
            )
        return subprocess.CompletedProcess(
            cmd,
            2,
            stdout="",
            stderr="error: unexpected argument '--output-last-message' found\n",
        )

    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError) as exc:
        CodexHarness().run(
            run_context(prompt="Hello", timeout=12, isolated_home=str(tmp_path))
        )

    message = str(exc.value)
    assert "Caliper ran codex (codex-cli 0.46.0)" in message
    assert "unexpected argument '--output-last-message'" in message
    assert "CODEX_CLI_PATH" in message


def test_an_agent_quoting_a_rejected_option_does_not_stop_the_run(
    monkeypatch, tmp_path
) -> None:
    """A clean exit means the CLI ran; whatever it printed is not about itself."""
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )

    def fake_run(cmd, **kwargs):
        return subprocess.CompletedProcess(
            cmd, 0, stdout="", stderr="error: unexpected argument '--x' found\n"
        )

    patch_cli_calls(monkeypatch, fake_run)

    CodexHarness().run(
        run_context(prompt="Hello", timeout=12, isolated_home=str(tmp_path))
    )


def test_codex_with_a_lapsed_login_names_its_login_command(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setattr(
        "caliper.harness.base.shutil.which", lambda _name: "/opt/bin/codex"
    )
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    monkeypatch.delenv("CODEX_CLI_PATH", raising=False)

    def fake_run(cmd, **kwargs):
        if cmd == ["/opt/bin/codex", "--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.132.0\n", stderr=""
            )
        return subprocess.CompletedProcess(
            cmd,
            1,
            stdout="",
            stderr="ERROR: Your access token could not be refreshed. "
            "Please log out and sign in again.",
        )

    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(LoginRequired) as exc:
        CodexHarness().run(run_context(isolated_home=str(tmp_path)))

    assert exc.value.backend == "codex"
    assert exc.value.command == ["/opt/bin/codex", "login"]
    assert "Run `/opt/bin/codex login`" in str(exc.value)


@pytest.mark.parametrize(
    ("stderr", "expected_message"),
    [
        ("ERROR: boom", "codex judge failed: boom"),
        # JSON, but not an object: the text itself is the message.
        ("ERROR: 42", "codex judge failed: 42"),
        ("synthetic error without a marker", "codex judge exited 7"),
    ],
)
def test_codex_judge_reports_a_nonzero_exit_as_its_error(
    monkeypatch, tmp_path, stderr, expected_message
) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    monkeypatch.delenv("CODEX_CLI_PATH", raising=False)

    def fake_run(cmd, **kwargs):
        return subprocess.CompletedProcess(
            cmd, 7, stdout="synthetic partial output", stderr=stderr
        )

    patch_cli_calls(monkeypatch, fake_run)

    result = CodexHarness(model="test-model").run_prompt("prompt", cwd=str(tmp_path))

    assert result.error == expected_message
    assert result.refusal is None
    assert result.resolved_model == "test-model"
    assert result.text == ""


def test_codex_judge_answers_from_its_last_message_file(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    monkeypatch.delenv("CODEX_CLI_PATH", raising=False)

    def fake_run(cmd, **kwargs):
        Path(cmd[cmd.index("--output-last-message") + 1]).write_text("42\n")
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    patch_cli_calls(monkeypatch, fake_run)

    result = CodexHarness(model="gpt-5").run_prompt("prompt", cwd=str(tmp_path))

    assert result.error is None
    assert result.text == "42"


def test_codex_read_last_message_decodes_utf8_under_a_non_utf8_locale(
    monkeypatch, tmp_path
) -> None:
    # Path.read_text takes its default from io.text_encoding, which on Windows
    # is the locale code page rather than UTF-8.
    monkeypatch.setattr(
        io, "text_encoding", lambda encoding, stacklevel=2: encoding or "cp1252"
    )
    output_path = tmp_path / "last-message.txt"
    output_path.write_bytes("Verdict: réussi ✓\n".encode())
    proc = ProcessResult(stdout="", stderr="", returncode=0, timed_out=False)

    report = CodexHarness()._read_last_message(proc, output_path, "prompt")

    assert report.answer == "Verdict: réussi ✓"


_AMBIENT_CONFIG = (
    'model = "gpt-5"\n'
    'approval_policy = "never"\n'
    "\n"
    "[mcp_servers.personal]\n"
    'command = "my-private-server"\n'
    "\n"
    "[mcp_servers.personal.env]\n"
    'TOKEN = "abc"\n'
    "\n"
    "[history]\n"
    'persistence = "none"\n'
)


_CHATGPT_AUTH = '{"tokens": {"access_token": "t"}}'
# A ChatGPT login's plugins are unlistable; turned off, the rest is recordable.
_NO_PLUGINS = "[features]\nplugins = false\n"


def _fake_codex_home(tmp_path, config_text: str | None, *, auth: str = "{}"):
    """A fake ~/.codex with auth and (optionally) a config carrying user MCP state."""
    real = tmp_path / "realhome" / ".codex"
    real.mkdir(parents=True)
    (real / "auth.json").write_text(auth)
    if config_text is not None:
        (real / "config.toml").write_text(config_text)
    return tmp_path / "realhome"


def _run_codex_mcp(
    monkeypatch,
    tmp_path,
    mcp_servers,
    *,
    home=None,
    user_customizations=False,
    captured=None,
):
    """Seed an attempt with declared mcp_servers; return the seeded config.toml path.

    ``captured``, when given, receives the attempt's ``cmd`` and ``result``.
    """
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )
    home = home if home is not None else _fake_codex_home(tmp_path, _AMBIENT_CONFIG)
    iso = tmp_path / "iso"
    iso.mkdir()

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.142.0\n", stderr=""
            )
        if captured is not None:
            captured["cmd"] = cmd
        return subprocess.CompletedProcess(cmd, 0, stdout="OK\n", stderr="")

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("CODEX_CLI_PATH", raising=False)
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    patch_cli_calls(monkeypatch, fake_run)

    result = CodexHarness().run(
        run_context(
            prompt="Hello",
            model=None,
            timeout=30,
            isolated_home=str(iso),
            mcp_servers=mcp_servers,
            user_customizations=user_customizations,
        )
    )
    if captured is not None:
        captured["result"] = result
    return iso / ".codex" / "config.toml"


def test_codex_translates_stdio_and_strips_ambient_servers(
    monkeypatch, tmp_path
) -> None:
    seeded = _run_codex_mcp(
        monkeypatch,
        tmp_path,
        {
            "echo": McpServer(
                command="python3", args=["/tmp/echo.py"], env={"DEBUG": "1"}
            )
        },
    )
    config = tomllib.loads(seeded.read_text())
    # The declared server replaces the user's ambient `personal` server wholesale.
    assert config["mcp_servers"] == {
        "echo": {"command": "python3", "args": ["/tmp/echo.py"], "env": {"DEBUG": "1"}}
    }
    assert "personal" not in config["mcp_servers"]
    # Isolation strips behavioral settings as well as the top-level model pin.
    assert "approval_policy" not in config
    assert "history" not in config
    assert "model" not in config


def test_codex_translates_remote_header_auth_and_interpolates(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setenv("MCP_TOKEN", "s3cr3t")
    seeded = _run_codex_mcp(
        monkeypatch,
        tmp_path,
        {
            "gdrive": McpServer(
                type="http",
                url="https://mcp.example.com/gdrive",
                headers={"Authorization": "Bearer ${MCP_TOKEN}"},
            )
        },
    )
    config = tomllib.loads(seeded.read_text())
    # Remote becomes {url, http_headers} (no `transport`, which codex infers from
    # url); the secret is resolved at the boundary so a literal token lands here.
    assert config["mcp_servers"] == {
        "gdrive": {
            "url": "https://mcp.example.com/gdrive",
            "http_headers": {"Authorization": "Bearer s3cr3t"},
        }
    }


def test_codex_removes_ambient_servers_when_spec_declares_none(
    monkeypatch, tmp_path
) -> None:
    seeded = _run_codex_mcp(monkeypatch, tmp_path, None)
    config = tomllib.loads(seeded.read_text())
    # A no-MCP eval must not inherit the user's personal servers, but keeps the rest.
    assert "mcp_servers" not in config
    assert "approval_policy" not in config


def test_codex_writes_config_when_user_has_none(monkeypatch, tmp_path) -> None:
    home = _fake_codex_home(tmp_path, None)  # auth.json only, no config.toml
    seeded = _run_codex_mcp(
        monkeypatch, tmp_path, {"echo": McpServer(command="python3")}, home=home
    )
    config = tomllib.loads(seeded.read_text())
    assert config["mcp_servers"] == {"echo": {"command": "python3"}}


def test_codex_user_customizations_keeps_user_servers_and_connectors(
    monkeypatch, tmp_path
) -> None:
    captured: dict = {}
    seeded = _run_codex_mcp(
        monkeypatch,
        tmp_path,
        {"echo": McpServer(command="python3")},
        home=_fake_codex_home(
            tmp_path, _AMBIENT_CONFIG + _NO_PLUGINS, auth=_CHATGPT_AUTH
        ),
        user_customizations=True,
        captured=captured,
    )
    config = tomllib.loads(seeded.read_text())
    # The user's server survives (with its nested env table) beside the spec's.
    assert config["mcp_servers"] == {
        "personal": {"command": "my-private-server", "env": {"TOKEN": "abc"}},
        "echo": {"command": "python3"},
    }
    # The model pin is still stripped: --user-customizations is about tools only.
    assert "model" not in config
    # The account's hosted apps and plugins are left on.
    assert "features.apps=false" not in captured["cmd"]
    assert "features.plugins=false" not in captured["cmd"]
    # Recorded: the user's server plus the hosted apps, never the declared one.
    assert captured["result"].loaded_user_customizations == [
        "mcp:codex_apps",
        "mcp:personal",
        "settings:config.toml",
    ]


@pytest.mark.parametrize("loads", [True, False])
def test_codex_copies_installed_plugins_only_when_loading(
    monkeypatch, tmp_path, loads
) -> None:
    # Plugins, and the MCP servers they bring, live outside config.toml.
    home = _fake_codex_home(tmp_path, _AMBIENT_CONFIG)
    plugin = home / ".codex" / "plugins" / "cache" / "market" / "cua" / "server.json"
    plugin.parent.mkdir(parents=True)
    plugin.write_text("{}")
    seeded = _run_codex_mcp(
        monkeypatch, tmp_path, None, home=home, user_customizations=loads
    )
    copied = seeded.parent / "plugins" / "cache" / "market" / "cua" / "server.json"
    assert copied.exists() is loads
    assert plugin.exists()


@pytest.mark.skipif(os.name == "nt", reason="symlinks need privileges on Windows")
def test_codex_plugin_links_keep_their_targets(monkeypatch, tmp_path) -> None:
    home = _fake_codex_home(tmp_path, _AMBIENT_CONFIG)
    plugins = home / ".codex" / "plugins"
    shared = home / ".codex" / "shared"
    shared.mkdir()
    (shared / "asset.txt").write_text("shared")
    plugin = plugins / "cache" / "cua"
    plugin.mkdir(parents=True)
    (plugin / "local.txt").write_text("local")
    (plugin / "inside").symlink_to("local.txt")
    (plugin / "outside").symlink_to("../../../shared/asset.txt")
    (plugin / "dangling").symlink_to("missing.txt")
    seeded = _run_codex_mcp(
        monkeypatch, tmp_path, None, home=home, user_customizations=True
    )
    copied = seeded.parent / "plugins" / "cache" / "cua"
    # A link within the tree stays relative, so it follows the copy.
    assert (copied / "inside").readlink() == Path("local.txt")
    # A link out of the tree is repointed at the user's original target.
    assert (copied / "outside").read_text() == "shared"
    # A dangling link is copied as is rather than aborting the attempt.
    assert (copied / "dangling").is_symlink()


def test_codex_user_customizations_lets_the_spec_win_a_name_clash(
    monkeypatch, tmp_path
) -> None:
    captured: dict = {}
    seeded = _run_codex_mcp(
        monkeypatch,
        tmp_path,
        {"personal": McpServer(command="spec-server")},
        user_customizations=True,
        captured=captured,
    )
    # Parses at all: a table defined twice would be a TOML error.
    config = tomllib.loads(seeded.read_text())
    assert config["mcp_servers"] == {"personal": {"command": "spec-server"}}
    # An API-key login (no OAuth tokens) brings no hosted apps to claim.
    assert captured["result"].loaded_user_customizations == ["settings:config.toml"]


def test_codex_user_customizations_still_ablates_a_server_the_user_also_has(
    monkeypatch, tmp_path
) -> None:
    # `--ablate personal --user-customizations`: the declared `personal` was removed,
    # and the user's own `personal` must not come back in its place.
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )
    home = _fake_codex_home(tmp_path, _AMBIENT_CONFIG)
    iso = tmp_path / "iso"
    iso.mkdir()
    CODEX_CONFIG.write(
        run_context(
            isolated_home=str(iso),
            mcp_servers={},
            spec_mcp_names=frozenset({"personal"}),
            user_customizations=True,
        ),
        iso / ".codex",
        backend="codex",
        real=home / ".codex" / "config.toml",
    )
    config = tomllib.loads((iso / ".codex" / "config.toml").read_text())
    assert "mcp_servers" not in config


def test_codex_records_no_hosted_apps_when_the_user_turned_them_off(
    monkeypatch, tmp_path
) -> None:
    home = _fake_codex_home(
        tmp_path,
        _AMBIENT_CONFIG + "\n[features]\napps = false\nplugins = false\n",
        auth=_CHATGPT_AUTH,
    )
    captured: dict = {}
    _run_codex_mcp(
        monkeypatch,
        tmp_path,
        None,
        home=home,
        user_customizations=True,
        captured=captured,
    )
    assert captured["result"].loaded_user_customizations == [
        "mcp:personal",
        "settings:config.toml",
    ]


@pytest.mark.parametrize(
    ("customizations", "declared", "expected"),
    [
        (False, frozenset(), NO_ACCOUNT_CONNECTORS),
        (True, frozenset({"echo"}), ()),
        # The hosted apps surface as `codex_apps`, so a spec server of that
        # name, declared or ablated, keeps them off (the spec wins the clash).
        (True, frozenset({"codex_apps"}), ("-c", "features.apps=false")),
    ],
)
def test_codex_connector_overrides(customizations, declared, expected) -> None:
    ctx = run_context(user_customizations=customizations, spec_mcp_names=declared)
    assert CodexHarness._connector_overrides(ctx) == expected


def test_codex_is_not_fooled_by_a_header_inside_a_multiline_value(
    monkeypatch, tmp_path
) -> None:
    home = _fake_codex_home(
        tmp_path,
        "[mcp_servers.personal]\n"
        'command = "mine"\n'
        "env.MESSAGE = '''\n"
        "[history]\n"
        "'''\n"
        "\n"
        "[history]\n"
        'persistence = "none"\n',
    )
    seeded = _run_codex_mcp(monkeypatch, tmp_path, None, home=home)
    assert tomllib.loads(seeded.read_text()) == {}


def test_codex_refuses_an_invalid_user_config(monkeypatch, tmp_path) -> None:
    home = _fake_codex_home(tmp_path, "this is = = not toml\n")
    with pytest.raises(HarnessConfigurationError, match="not valid TOML"):
        _run_codex_mcp(monkeypatch, tmp_path, None, home=home)


def test_codex_records_unknown_when_a_chatgpt_login_keeps_plugins(
    monkeypatch, tmp_path
) -> None:
    # Plugins can bring tools caliper cannot list, so "[]" or a bare partial
    # list would claim an environment the attempt did not have; the staged
    # files are still recorded, beside the unlisted-MCP marker.
    captured: dict = {}
    _run_codex_mcp(
        monkeypatch,
        tmp_path,
        None,
        home=_fake_codex_home(tmp_path, _AMBIENT_CONFIG, auth=_CHATGPT_AUTH),
        user_customizations=True,
        captured=captured,
    )
    assert captured["result"].loaded_user_customizations == [
        UNLISTED_MCP,
        "settings:config.toml",
    ]


def test_codex_errors_on_unset_mcp_env_var(monkeypatch, tmp_path) -> None:
    monkeypatch.delenv("MCP_TOKEN", raising=False)
    with pytest.raises(HarnessConfigurationError, match="MCP_TOKEN"):
        _run_codex_mcp(
            monkeypatch,
            tmp_path,
            {
                "gdrive": McpServer(
                    type="http",
                    url="https://mcp.example.com/gdrive",
                    headers={"Authorization": "Bearer ${MCP_TOKEN}"},
                )
            },
        )


def test_codex_secret_config_is_locked_down(monkeypatch, tmp_path) -> None:
    monkeypatch.setenv("MCP_TOKEN", "s3cr3t")
    seeded = _run_codex_mcp(
        monkeypatch,
        tmp_path,
        {
            "gdrive": McpServer(
                type="http",
                url="https://mcp.example.com/gdrive",
                headers={"Authorization": "Bearer ${MCP_TOKEN}"},
            )
        },
    )
    # The config now holds a resolved secret, so it must not be world/group-readable.
    if os.name == "posix":
        assert (seeded.stat().st_mode & 0o077) == 0


def test_codex_parses_mcp_tool_call_as_doubled_underscore_name() -> None:
    # The exact event shape codex exec --json emits for an MCP tool call: an
    # item.started then item.completed of type mcp_tool_call carrying server/tool
    # and a structured `result`. Only the completed item is turned into turns.
    stream = "\n".join(
        [
            json.dumps({"item": {"type": "agent_message", "text": "looking it up"}}),
            json.dumps(
                {
                    "type": "item.started",
                    "item": {
                        "type": "mcp_tool_call",
                        "server": "echo",
                        "tool": "secret_word",
                        "arguments": {},
                        "result": None,
                        "status": "in_progress",
                    },
                }
            ),
            json.dumps(
                {
                    "type": "item.completed",
                    "item": {
                        "type": "mcp_tool_call",
                        "server": "echo",
                        "tool": "secret_word",
                        "arguments": {},
                        "result": {
                            "content": [{"type": "text", "text": "caliper"}],
                            "structured_content": None,
                        },
                        "error": None,
                        "status": "completed",
                    },
                }
            ),
            json.dumps({"item": {"type": "agent_message", "text": "done"}}),
        ]
    )
    report = CodexHarness()._read(
        ProcessResult(stdout=stream, stderr="", returncode=0, timed_out=False),
        run_context(),
    )
    transcript, final = report.transcript, report.final_output
    tool_names = [t.tool_name for t in transcript if t.role == "tool_use"]
    # The in-progress item.started must not produce a second, duplicate turn.
    assert tool_names.count("mcp__echo__secret_word") == 1
    outputs = [t.tool_output for t in transcript if t.role == "tool_result"]
    assert any("caliper" in (o or "") for o in outputs)
    assert final == "done"


def _write_rollout(iso_home: Path, events: list[dict], name: str = "rollout-a.jsonl"):
    day = iso_home / ".codex" / "sessions" / "2026" / "12" / "05"
    day.mkdir(parents=True, exist_ok=True)
    (day / name).write_text(
        "\n".join(json.dumps(ev) for ev in events) + "\n", encoding="utf-8"
    )


def test_codex_extracts_resolved_model_and_effort_from_rollout(
    monkeypatch, tmp_path
) -> None:
    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.164.0\n", stderr=""
            )
        _write_rollout(
            tmp_path,
            [
                {"type": "session_meta", "payload": {"id": "s1"}},
                {
                    "type": "turn_context",
                    "payload": {"model": "gpt-6.1-sol", "effort": "low"},
                },
            ],
        )
        return subprocess.CompletedProcess(cmd, 0, stdout="OK\n", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    patch_cli_calls(monkeypatch, fake_run)

    result = CodexHarness().run(
        run_context(prompt="Hello", model=None, isolated_home=str(tmp_path))
    )

    assert result.resolved_model == "gpt-6.1-sol"
    assert result.effort == "low"
    assert result.effort_source == "reported"


def test_codex_rollout_handles_missing_effort_and_ignores_malformed_model(
    tmp_path,
) -> None:
    ctx = run_context(isolated_home=str(tmp_path))
    _write_rollout(
        tmp_path,
        [
            {"type": "session_meta", "payload": {"model": "wrong-event"}},
            {"type": "turn_context", "payload": {"model": "  gpt-6.1-sol  "}},
            {"type": "turn_context", "payload": {"model": ""}},
            {"type": "turn_context", "payload": {"model": "   "}},
            {"type": "turn_context", "payload": {"model": 123}},
            {"type": "turn_context", "payload": "not-a-dict"},
        ],
    )

    report = CodexHarness()._read(
        ProcessResult(stdout="", stderr="", returncode=0, timed_out=False), ctx
    )

    assert report.resolved_model == "gpt-6.1-sol"
    assert report.resolved_effort is None


def test_codex_rollout_latest_valid_turn_wins_and_missing_falls_back(
    monkeypatch, tmp_path
) -> None:
    ctx = run_context(isolated_home=str(tmp_path))
    _write_rollout(
        tmp_path,
        [{"type": "turn_context", "payload": {"model": "gpt-5.6-sol"}}],
        name="rollout-2026-12-05T01-00-00-a.jsonl",
    )
    _write_rollout(
        tmp_path,
        [{"type": "turn_context", "payload": {"model": "gpt-6.1-sol"}}],
        name="rollout-2026-12-05T02-00-00-b.jsonl",
    )

    report = CodexHarness()._read(
        ProcessResult(stdout="", stderr="", returncode=0, timed_out=False), ctx
    )
    assert report.resolved_model == "gpt-6.1-sol"

    empty = tmp_path / "empty"
    empty.mkdir()
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kw: subprocess.CompletedProcess(
            cmd,
            0,
            stdout="codex-cli 0.164.0\n" if cmd[1:] == ["--version"] else "OK\n",
            stderr="",
        ),
    )
    fallback = CodexHarness(model="requested-model").run(
        run_context(isolated_home=str(empty))
    )
    assert fallback.resolved_model == "requested-model"


def test_codex_judge_extracts_resolved_model_from_stderr_header(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "codex")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    monkeypatch.delenv("CODEX_CLI_PATH", raising=False)
    stderr = (
        "2026-12-05T06:00:00Z WARN startup note\n"
        "OpenAI Codex v0.164.0\n"
        "--------\n"
        "workdir: /work\n"
        "model: gpt-6.1-sol\n"
        "provider: openai\n"
        "--------\n"
        "user\n"
        "--------\n"
        "model: spoofed-in-prompt\n"
        "--------\n"
    )

    def fake_run(cmd, **kwargs):
        Path(cmd[cmd.index("--output-last-message") + 1]).write_text("OK\n")
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr=stderr)

    patch_cli_calls(monkeypatch, fake_run)

    result = CodexHarness().run_prompt("prompt", cwd=str(tmp_path))

    assert result.error is None
    assert result.text == "OK"
    assert result.resolved_model == "gpt-6.1-sol"


@pytest.mark.parametrize(
    "stderr",
    [
        "",
        "OpenAI Codex v0.145.0\n--------\nuser\nmodel: spoofed\n",
        "--------\nmodel: no-banner\n--------\n",
        "OpenAI Codex v0.164.0\n--------\nmodel:   \n--------\n",
    ],
)
def test_codex_judge_ignores_missing_or_untrusted_stderr_model(
    tmp_path, stderr
) -> None:
    out = tmp_path / "last.txt"
    out.write_text("OK\n", encoding="utf-8")
    proc = ProcessResult(stdout="", stderr=stderr, returncode=0, timed_out=False)

    report = CodexHarness()._read_last_message(proc, out, "prompt")

    assert report.resolved_model is None


def _codex_timed_proc(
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


def test_codex_tool_time_live_sequential_and_parallel_union(tmp_path: Path) -> None:
    seq = _codex_timed_proc(
        [
            (
                10.0,
                {
                    "type": "item.started",
                    "item": {
                        "id": "item_0",
                        "type": "command_execution",
                        "command": "echo hi",
                        "status": "in_progress",
                    },
                },
            ),
            (
                12.0,
                {
                    "type": "item.completed",
                    "item": {
                        "id": "item_0",
                        "type": "command_execution",
                        "command": "echo hi",
                        "aggregated_output": "hi\n",
                        "exit_code": 0,
                        "status": "completed",
                    },
                },
            ),
            (
                13.0,
                {
                    "type": "item.started",
                    "item": {
                        "id": "item_1",
                        "type": "mcp_tool_call",
                        "server": "echo",
                        "tool": "ping",
                        "status": "in_progress",
                    },
                },
            ),
            (
                15.5,
                {
                    "type": "item.completed",
                    "item": {
                        "id": "item_1",
                        "type": "mcp_tool_call",
                        "server": "echo",
                        "tool": "ping",
                        "result": "pong",
                        "status": "completed",
                    },
                },
            ),
            (
                16.0,
                {
                    "type": "item.completed",
                    "item": {"id": "item_2", "type": "agent_message", "text": "done"},
                },
            ),
        ]
    )
    ctx = run_context(isolated_home=str(tmp_path))
    seq_report = CodexHarness()._read(seq, ctx)
    assert seq_report.tool_seconds == pytest.approx(4.5)
    assert [
        t.duration_seconds for t in seq_report.transcript if t.role == "tool_use"
    ] == [pytest.approx(2.0), pytest.approx(2.5)]

    par = _codex_timed_proc(
        [
            (
                10.0,
                {
                    "type": "item.started",
                    "item": {"id": "p0", "type": "command_execution", "command": "a"},
                },
            ),
            (
                11.0,
                {
                    "type": "item.started",
                    "item": {"id": "p1", "type": "command_execution", "command": "b"},
                },
            ),
            (
                14.0,
                {
                    "type": "item.completed",
                    "item": {
                        "id": "p0",
                        "type": "command_execution",
                        "command": "a",
                        "exit_code": 0,
                    },
                },
            ),
            (
                15.0,
                {
                    "type": "item.completed",
                    "item": {
                        "id": "p1",
                        "type": "command_execution",
                        "command": "b",
                        "exit_code": 0,
                    },
                },
            ),
            (
                15.5,
                {
                    "type": "item.completed",
                    "item": {"id": "p2", "type": "agent_message", "text": "done"},
                },
            ),
        ]
    )
    par_report = CodexHarness()._read(par, ctx)
    assert [
        t.duration_seconds for t in par_report.transcript if t.role == "tool_use"
    ] == [pytest.approx(4.0), pytest.approx(4.0)]
    # Union of [10.0, 14.0] and [11.0, 15.0] is 5.0s, strictly less than 8.0s sum.
    assert par_report.tool_seconds == pytest.approx(5.0)


def test_codex_tool_time_excludes_non_tool_items(tmp_path: Path) -> None:
    proc = _codex_timed_proc(
        [
            (1.0, {"type": "item.started", "item": {"id": "r1", "type": "reasoning"}}),
            (
                3.0,
                {
                    "type": "item.completed",
                    "item": {"id": "r1", "type": "reasoning", "text": "thinking"},
                },
            ),
            (3.5, {"type": "item.started", "item": {"id": "t1", "type": "todo_list"}}),
            (
                4.5,
                {
                    "type": "item.completed",
                    "item": {"id": "t1", "type": "todo_list", "items": []},
                },
            ),
            (
                4.6,
                {
                    "type": "item.completed",
                    "item": {"id": "e1", "type": "error", "message": "warn"},
                },
            ),
            (
                4.7,
                {
                    "type": "item.completed",
                    "item": {"id": "u1", "type": "user_message", "text": "hi"},
                },
            ),
            (
                4.8,
                {
                    "type": "item.completed",
                    "item": {"id": "h1", "type": "hook_prompt", "text": "hook"},
                },
            ),
            (
                5.0,
                {
                    "type": "item.completed",
                    "item": {"id": "m1", "type": "agent_message", "text": "all set"},
                },
            ),
        ]
    )
    report = CodexHarness()._read(proc, run_context(isolated_home=str(tmp_path)))

    assert [t.role for t in report.transcript] == ["assistant"]
    assert report.tool_seconds == 0.0


def test_codex_tool_time_preserves_image_view_and_extension_tools(
    tmp_path: Path,
) -> None:
    # image_view, extension, and future tool types stay in transcript and timing.
    tools_proc = _codex_timed_proc(
        [
            (
                1.0,
                {
                    "type": "item.started",
                    "item": {"id": "img1", "type": "image_view", "path": "a.png"},
                },
            ),
            (
                2.25,
                {
                    "type": "item.completed",
                    "item": {"id": "img1", "type": "image_view", "path": "a.png"},
                },
            ),
            (
                3.0,
                {
                    "type": "item.started",
                    "item": {"id": "ext1", "type": "extension", "name": "lint"},
                },
            ),
            (
                3.75,
                {
                    "type": "item.completed",
                    "item": {"id": "ext1", "type": "extension", "name": "lint"},
                },
            ),
        ]
    )
    tools_report = CodexHarness()._read(
        tools_proc, run_context(isolated_home=str(tmp_path))
    )
    tool_turns = [t for t in tools_report.transcript if t.role == "tool_use"]
    assert [t.tool_name for t in tool_turns] == ["image_view", "extension"]
    assert [t.duration_seconds for t in tool_turns] == [
        pytest.approx(1.25),
        pytest.approx(0.75),
    ]
    assert tools_report.tool_seconds == pytest.approx(2.0)


def test_codex_tool_time_zero_tool_clean_run_vs_untimed_mock(tmp_path: Path) -> None:
    ctx = run_context(isolated_home=str(tmp_path))
    live_zero = _codex_timed_proc(
        [
            (
                1.0,
                {
                    "type": "item.completed",
                    "item": {"id": "m1", "type": "agent_message", "text": "ok"},
                },
            )
        ]
    )
    assert CodexHarness()._read(live_zero, ctx).tool_seconds == 0.0

    live_unparsed = ProcessResult(
        stdout="not-json",
        stderr="",
        returncode=1,
        timed_out=False,
        stdout_lines=[(1.0, "not-json")],
    )
    assert CodexHarness()._read(live_unparsed, ctx).tool_seconds is None

    untimed_with_tools = ProcessResult(
        stdout="\n".join(
            json.dumps(ev)
            for ev in [
                {
                    "type": "item.started",
                    "item": {"id": "i0", "type": "command_execution", "command": "ls"},
                },
                {
                    "type": "item.completed",
                    "item": {
                        "id": "i0",
                        "type": "command_execution",
                        "command": "ls",
                        "exit_code": 0,
                    },
                },
            ]
        ),
        stderr="",
        returncode=0,
        timed_out=False,
    )
    report = CodexHarness()._read(untimed_with_tools, ctx)
    assert report.tool_seconds is None
    assert [t.duration_seconds for t in report.transcript if t.role == "tool_use"] == [
        None
    ]


def test_codex_tool_time_closes_hung_tool_on_timeout_without_mixing_clocks(
    tmp_path: Path,
) -> None:
    # Root rollout has exact 1.8s duration for i0; live stream observed 2.0s + hung tools.
    _write_rollout(
        tmp_path,
        [
            {"type": "session_meta", "payload": {"id": "root-1", "source": "exec"}},
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 1_700_000_000_000,
                    "completed_at_ms": 1_700_000_001_800,
                    "item": {"id": "i0", "type": "CommandExecution"},
                },
            },
        ],
    )
    proc = _codex_timed_proc(
        [
            (
                10.0,
                {
                    "type": "item.started",
                    "item": {"id": "i0", "type": "command_execution", "command": "a"},
                },
            ),
            (
                12.0,
                {
                    "type": "item.completed",
                    "item": {
                        "id": "i0",
                        "type": "command_execution",
                        "command": "a",
                        "exit_code": 0,
                    },
                },
            ),
            (
                14.0,
                {
                    "type": "item.started",
                    "item": {
                        "id": "i1",
                        "type": "command_execution",
                        "command": "hang",
                    },
                },
            ),
            (
                16.0,
                {
                    "type": "item.started",
                    "item": {
                        "id": "i2",
                        "type": "mcp_tool_call",
                        "server": "echo",
                        "tool": "slow",
                        "arguments": {"sec": 99},
                    },
                },
            ),
        ],
        timed_out=True,
        end_monotonic=21.0,
    )
    report = CodexHarness()._read(proc, run_context(isolated_home=str(tmp_path)))

    # Pure monotonic union: [10.0, 12.0] + [14.0, 21.0] (i2 overlaps) = 9.0s.
    assert report.tool_seconds == pytest.approx(9.0)
    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert [t.tool_name for t in tool_turns] == [
        "shell",
        "shell",
        "mcp__echo__slow",
    ]
    # i0 prefers exact rollout duration (1.8s); hung i1/i2 emit turns with end-start.
    assert [t.duration_seconds for t in tool_turns] == [
        pytest.approx(1.8),
        pytest.approx(7.0),
        pytest.approx(5.0),
    ]
    assert tool_turns[1].tool_input == {"command": "hang"}
    assert tool_turns[2].tool_input == {"sec": 99}
    # Only the completed tool has a tool_result; hung tools do not fabricate results.
    assert len([t for t in report.transcript if t.role == "tool_result"]) == 1


def test_codex_tool_time_prefers_root_rollout_started_and_completed_ms(
    tmp_path: Path,
) -> None:
    _write_rollout(
        tmp_path,
        [
            {"type": "session_meta", "payload": {"id": "root-1", "source": "exec"}},
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 0,
                    "completed_at_ms": 9_000,
                    "item": {"id": "r0", "type": "Reasoning"},
                },
            },
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 1_000,
                    "completed_at_ms": 4_000,
                    "item": {"id": "i0", "type": "CommandExecution"},
                },
            },
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 2_500,
                    "completed_at_ms": 5_000,
                    "item": {"id": "i1", "type": "FileChange"},
                },
            },
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 5_000,
                    "completed_at_ms": 8_000,
                    "item": {"id": "m0", "type": "AgentMessage"},
                },
            },
        ],
    )
    # Instant file_change skips item.started on stdout; rollout still captures both.
    proc = _codex_timed_proc(
        [
            (
                10.0,
                {
                    "type": "item.started",
                    "item": {"id": "i0", "type": "command_execution", "command": "ls"},
                },
            ),
            (
                13.0,
                {
                    "type": "item.completed",
                    "item": {
                        "id": "i0",
                        "type": "command_execution",
                        "command": "ls",
                        "exit_code": 0,
                    },
                },
            ),
            (
                14.0,
                {
                    "type": "item.completed",
                    "item": {"id": "i1", "type": "file_change", "changes": []},
                },
            ),
            (
                15.0,
                {
                    "type": "item.completed",
                    "item": {"id": "m0", "type": "agent_message", "text": "done"},
                },
            ),
        ]
    )
    report = CodexHarness()._read(proc, run_context(isolated_home=str(tmp_path)))

    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_turns] == [
        pytest.approx(3.0),
        pytest.approx(2.5),
    ]
    # Rollout union of [1.0, 4.0] and [2.5, 5.0] is 4.0s (Reasoning/AgentMessage ignored).
    assert report.tool_seconds == pytest.approx(4.0)


def test_codex_tool_time_skips_subagent_rollouts(tmp_path: Path) -> None:
    _write_rollout(
        tmp_path,
        [
            {"type": "session_meta", "payload": {"id": "root-1", "source": "exec"}},
            {"type": "turn_context", "payload": {"model": "gpt-root"}},
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 1_000,
                    "completed_at_ms": 5_000,
                    "item": {"id": "c0", "type": "SubAgentActivity"},
                },
            },
        ],
        name="rollout-2026-12-05T01-00-00-root.jsonl",
    )
    _write_rollout(
        tmp_path,
        [
            {
                "type": "session_meta",
                "payload": {
                    "id": "sub-1",
                    "parent_thread_id": "root-1",
                    "source": "exec",
                },
            },
            {"type": "turn_context", "payload": {"model": "gpt-sub-1"}},
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 2_000,
                    "completed_at_ms": 9_000,
                    "item": {"id": "s0", "type": "CommandExecution"},
                },
            },
        ],
        name="rollout-2026-12-05T01-00-01-sub1.jsonl",
    )
    _write_rollout(
        tmp_path,
        [
            {
                "type": "session_meta",
                "payload": {
                    "id": "sub-2",
                    "source": {"subagent": {"thread_spawn": {"depth": 1}}},
                },
            },
            {"type": "turn_context", "payload": {"model": "gpt-sub-2"}},
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 3_000,
                    "completed_at_ms": 12_000,
                    "item": {"id": "s1", "type": "CommandExecution"},
                },
            },
        ],
        name="rollout-2026-12-05T01-00-02-sub2.jsonl",
    )
    stdout = json.dumps(
        {
            "type": "item.completed",
            "item": {"id": "c0", "type": "collab_tool_call", "status": "completed"},
        }
    )
    proc = ProcessResult(stdout=stdout, stderr="", returncode=0, timed_out=False)
    report = CodexHarness()._read(proc, run_context(isolated_home=str(tmp_path)))

    assert report.resolved_model == "gpt-root"
    assert report.tool_seconds == pytest.approx(4.0)


def test_codex_tool_time_rollout_duration_fallback_and_zero_tool_rollout(
    tmp_path: Path,
) -> None:
    _write_rollout(
        tmp_path,
        [
            {"type": "session_meta", "payload": {"id": "root-old", "source": "exec"}},
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "item": {
                        "id": "i0",
                        "type": "CommandExecution",
                        "duration": {"secs": 1, "nanos": 250_000_000},
                    },
                },
            },
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "item": {
                        "id": "i1",
                        "type": "McpToolCall",
                        "duration": {"secs": 0, "nanos": 500_000_000},
                    },
                },
            },
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "item": {
                        "id": "i_bad",
                        "type": "CommandExecution",
                        "duration": {"secs": -1, "nanos": 0},
                    },
                },
            },
        ],
    )
    stdout = "\n".join(
        json.dumps(ev)
        for ev in [
            {
                "type": "item.completed",
                "item": {
                    "id": "i0",
                    "type": "command_execution",
                    "command": "ls",
                    "exit_code": 0,
                },
            },
            {
                "type": "item.completed",
                "item": {
                    "id": "i1",
                    "type": "mcp_tool_call",
                    "server": "echo",
                    "tool": "hi",
                    "result": "ok",
                },
            },
        ]
    )
    proc = ProcessResult(stdout=stdout, stderr="", returncode=0, timed_out=False)
    report = CodexHarness()._read(proc, run_context(isolated_home=str(tmp_path)))

    assert report.tool_seconds == pytest.approx(1.75)
    assert [t.duration_seconds for t in report.transcript if t.role == "tool_use"] == [
        pytest.approx(1.25),
        pytest.approx(0.5),
    ]

    # Clean offline zero-tool run with root rollout events -> 0.0s.
    zero_home = tmp_path / "zero"
    _write_rollout(
        zero_home,
        [
            {"type": "session_meta", "payload": {"id": "root-zero", "source": "exec"}},
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 1_000,
                    "completed_at_ms": 2_000,
                    "item": {"id": "m0", "type": "AgentMessage"},
                },
            },
        ],
    )
    zero_proc = ProcessResult(
        stdout=json.dumps(
            {
                "type": "item.completed",
                "item": {"id": "m0", "type": "agent_message", "text": "no tools"},
            }
        ),
        stderr="",
        returncode=0,
        timed_out=False,
    )
    zero_report = CodexHarness()._read(
        zero_proc, run_context(isolated_home=str(zero_home))
    )
    assert zero_report.tool_seconds == 0.0


def test_codex_rollout_exact_id_coverage_and_mixed_intervals_with_fallback(
    tmp_path: Path,
) -> None:
    # Rollout has 2 intervals (i0 and an unrelated extra id), missing i1 from stdout.
    # Exact ID coverage must reject rollout_covers_all and keep live union, while i0
    # still prefers its exact rollout duration over the coarser live delta.
    id_home = tmp_path / "id-mismatch"
    _write_rollout(
        id_home,
        [
            {"type": "session_meta", "payload": {"id": "root-id", "source": "exec"}},
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 1_000,
                    "completed_at_ms": 2_800,
                    "item": {"id": "i0", "type": "CommandExecution"},
                },
            },
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 3_000,
                    "completed_at_ms": 3_200,
                    "item": {"id": "i_other", "type": "FileChange"},
                },
            },
        ],
    )
    live_proc = _codex_timed_proc(
        [
            (
                10.0,
                {
                    "type": "item.started",
                    "item": {"id": "i0", "type": "command_execution", "command": "a"},
                },
            ),
            (
                12.0,
                {
                    "type": "item.completed",
                    "item": {"id": "i0", "type": "command_execution", "command": "a"},
                },
            ),
            (
                13.0,
                {
                    "type": "item.started",
                    "item": {"id": "i1", "type": "command_execution", "command": "b"},
                },
            ),
            (
                17.0,
                {
                    "type": "item.completed",
                    "item": {"id": "i1", "type": "command_execution", "command": "b"},
                },
            ),
        ]
    )
    id_report = CodexHarness()._read(live_proc, run_context(isolated_home=str(id_home)))
    # Live union [10, 12] + [13, 17] = 6.0s (not rollout's 2.0s).
    assert id_report.tool_seconds == pytest.approx(6.0)
    tool_turns = [t for t in id_report.transcript if t.role == "tool_use"]
    # i0 prefers native 1.8s rollout duration; i1 keeps live 4.0s.
    assert [t.duration_seconds for t in tool_turns] == [
        pytest.approx(1.8),
        pytest.approx(4.0),
    ]

    # Mixed offline rollout: one item has start/end intervals, another has Rust Duration.
    mixed_home = tmp_path / "mixed"
    _write_rollout(
        mixed_home,
        [
            {"type": "session_meta", "payload": {"id": "root-mix", "source": "exec"}},
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "started_at_ms": 1_000,
                    "completed_at_ms": 3_500,
                    "item": {"id": "m0", "type": "CommandExecution"},
                },
            },
            {
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "item": {
                        "id": "m1",
                        "type": "McpToolCall",
                        "duration": {"secs": 0, "nanos": 750_000_000},
                    },
                },
            },
        ],
    )
    mixed_stdout = "\n".join(
        json.dumps(ev)
        for ev in [
            {
                "type": "item.completed",
                "item": {"id": "m0", "type": "command_execution", "command": "ls"},
            },
            {
                "type": "item.completed",
                "item": {
                    "id": "m1",
                    "type": "mcp_tool_call",
                    "server": "echo",
                    "tool": "hi",
                },
            },
        ]
    )
    mixed_proc = ProcessResult(
        stdout=mixed_stdout, stderr="", returncode=0, timed_out=False
    )
    mixed_report = CodexHarness()._read(
        mixed_proc, run_context(isolated_home=str(mixed_home))
    )
    # Must add merged intervals (2.5s) + fallback durations (0.75s) = 3.25s.
    assert mixed_report.tool_seconds == pytest.approx(3.25)
    assert [
        t.duration_seconds for t in mixed_report.transcript if t.role == "tool_use"
    ] == [pytest.approx(2.5), pytest.approx(0.75)]
