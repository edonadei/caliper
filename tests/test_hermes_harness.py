from __future__ import annotations

import json
import os
import subprocess
import sys
from datetime import datetime, timezone

import pytest
import yaml
from conftest import patch_cli_calls, run_context

from caliper.activation import ActivationDetector
from caliper.harness.base import (
    HarnessConfigurationError,
    LoginRequired,
    ProcessResult,
)
from caliper.harness.hermes import HERMES_CONFIG, HermesHarness
from caliper.schema.results import (
    AggregateScore,
    AttemptRecord,
    McpUsage,
    Outcome,
    RunMeta,
    RunResults,
    TaskResult,
    TranscriptTurn,
)
from caliper.schema.spec import McpServer
from caliper.skills import resolve_skills


@pytest.fixture(autouse=True)
def _posix_layout(monkeypatch):
    """These tests read the POSIX home layout, whatever the host.

    The Windows layout, an attempt home under the hermes root that is released
    after the run, is covered in test_hermes_windows.py.
    """
    monkeypatch.setattr(sys, "platform", "linux")


def _version(cmd):
    return subprocess.CompletedProcess(
        cmd, 0, stdout="Hermes Agent v0.18.0\n", stderr=""
    )


def _fake_home(tmp_path):
    """A fake ~/.hermes with auth/config *and* persona/memory to strip."""
    real = tmp_path / "realhome" / ".hermes"
    real.mkdir(parents=True)
    (real / "auth.json").write_text("{}")
    (real / "config.yaml").write_text("model:\n  provider: anthropic\n")
    (real / ".env").write_text("SECRET=1\n")
    (real / "SOUL.md").write_text("You are a quirky persona.")
    (real / "MEMORY.md").write_text("The user's cat is named Mochi.")
    return tmp_path / "realhome"


def _install(monkeypatch, home, on_run):
    monkeypatch.setenv("HOME", str(home))
    # Path.home() on a Windows host reads USERPROFILE, not HOME.
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.delenv("HERMES_CLI_PATH", raising=False)
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "hermes")
    patch_cli_calls(monkeypatch, on_run)


def test_hermes_seeds_only_neutral_config_and_ignores_rules(
    monkeypatch, tmp_path
) -> None:
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    _install(monkeypatch, home, fake_run)

    HermesHarness().run(
        run_context(
            prompt="Hello",
            model=None,
            timeout=30,
            isolated_home=str(iso),
        )
    )

    seeded = iso / ".hermes"
    # auth/config/.env are copied verbatim so the agent can authenticate...
    assert (seeded / "auth.json").exists()
    assert (seeded / "config.yaml").exists()
    assert (seeded / ".env").exists()
    # ...but persona and memory are never seeded — Hermes is stripped to neutral.
    assert not (seeded / "SOUL.md").exists()
    assert not (seeded / "MEMORY.md").exists()

    run_cmd, run_kwargs = calls[1]
    assert run_cmd[0] == "/bin/sh"
    script = run_cmd[2]
    assert "--ignore-rules" in script
    assert "--yolo" in script
    env = run_kwargs["env"]
    assert env["HERMES_HOME"] == str(seeded)
    assert env["HOME"] == str(iso)
    assert env["CALIPER_PROMPT"] == "Hello"
    # A fresh home must not trigger hermes' source-update dependency sync.
    assert env["HERMES_DISABLE_LAZY_INSTALLS"] == "1"


def test_hermes_installs_the_skill_without_preloading_it(monkeypatch, tmp_path) -> None:
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()
    src = tmp_path / "src"
    src.mkdir()
    (src / "SKILL.md").write_text(
        "---\nname: my-skill\ndescription: test\n---\n\nDo the thing.\n"
    )
    (src / "REFERENCE.md").write_text("Extra detail.")
    refs = resolve_skills([str(src / "SKILL.md")], tmp_path)
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    _install(monkeypatch, home, fake_run)

    HermesHarness().run(
        run_context(
            prompt="Do it",
            skill_refs=refs,
            model=None,
            timeout=30,
            isolated_home=str(iso),
        )
    )

    installed = iso / ".hermes" / "skills" / "my-skill"
    assert (installed / "SKILL.md").exists()
    # Progressive-disclosure siblings travel with the skill.
    assert (installed / "REFERENCE.md").exists()

    run_cmd, run_kwargs = calls[1]
    script = run_cmd[2]
    # hermes' own help calls --skills "preload"; caliper never preloads, so the
    # model meets the skill as a name + description and chooses for itself.
    assert "--skills" not in script
    assert "CALIPER_SKILL" not in run_kwargs["env"]


def _fake_home_with_user_mcp(tmp_path):
    """A fake ~/.hermes whose config already carries the user's own MCP state."""
    home = _fake_home(tmp_path)
    config = {
        "model": {"provider": "anthropic"},
        "mcp_servers": {"personal": {"command": "my-private-server"}},
    }
    (home / ".hermes" / "config.yaml").write_text(yaml.safe_dump(config))
    return home


def _run_hermes_mcp(
    monkeypatch,
    tmp_path,
    mcp_servers,
    *,
    home=None,
    user_customizations=False,
    captured=None,
):
    """Run the harness with declared mcp_servers and return the seeded config.

    ``captured``, when given, receives the attempt's ``result``.
    """
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )
    home = home or _fake_home_with_user_mcp(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    _install(monkeypatch, home, fake_run)
    result = HermesHarness().run(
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
    seeded = iso / ".hermes" / "config.yaml"
    return yaml.safe_load(seeded.read_text()), seeded


def test_hermes_translates_stdio_mcp_and_overwrites_user_servers(
    monkeypatch, tmp_path
) -> None:
    config, _ = _run_hermes_mcp(
        monkeypatch,
        tmp_path,
        {
            "echo": McpServer(
                command="python3", args=["/tmp/echo.py"], env={"DEBUG": "1"}
            )
        },
    )
    # The declared server replaces the user's ambient server wholesale.
    assert config["mcp_servers"] == {
        "echo": {"command": "python3", "args": ["/tmp/echo.py"], "env": {"DEBUG": "1"}}
    }
    assert "personal" not in config["mcp_servers"]


def test_hermes_translates_remote_header_auth_and_interpolates(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setenv("MCP_TOKEN", "s3cr3t")
    config, _ = _run_hermes_mcp(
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
    # Remote becomes {url, headers} (no caliper `type`); the secret is resolved at
    # the boundary so a literal token — never ${MCP_TOKEN} — lands in the config.
    assert config["mcp_servers"] == {
        "gdrive": {
            "url": "https://mcp.example.com/gdrive",
            "headers": {"Authorization": "Bearer s3cr3t"},
        }
    }


def test_hermes_removes_mcp_servers_when_spec_declares_none(
    monkeypatch, tmp_path
) -> None:
    config, _ = _run_hermes_mcp(monkeypatch, tmp_path, None)
    # A no-MCP eval must not inherit the user's personal servers.
    assert "mcp_servers" not in config


def test_hermes_user_customizations_merges_user_servers_with_the_spec_winning(
    monkeypatch, tmp_path
) -> None:
    captured: dict = {}
    config, _ = _run_hermes_mcp(
        monkeypatch,
        tmp_path,
        {
            "echo": McpServer(command="python3"),
            "personal": McpServer(command="spec-server"),
        },
        user_customizations=True,
        captured=captured,
    )
    # The spec's `personal` replaces the user's; nothing else of theirs is lost.
    assert config["mcp_servers"] == {
        "personal": {"command": "spec-server"},
        "echo": {"command": "python3"},
    }
    # The user's only server was shadowed, so none of theirs was loaded.
    assert captured["result"].loaded_user_customizations == ["settings:config.yaml"]


def test_hermes_user_customizations_keeps_and_records_user_servers(
    monkeypatch, tmp_path
) -> None:
    captured: dict = {}
    home = _fake_home(tmp_path)
    (home / ".hermes" / "config.yaml").write_text(
        yaml.safe_dump({"mcp_servers": {"personal": {"command": "my-private-server"}}})
    )
    config, _ = _run_hermes_mcp(
        monkeypatch,
        tmp_path,
        None,
        home=home,
        user_customizations=True,
        captured=captured,
    )
    assert config["mcp_servers"] == {"personal": {"command": "my-private-server"}}
    assert captured["result"].loaded_user_customizations == [
        "mcp:personal",
        "settings:config.yaml",
    ]


def test_hermes_user_customizations_still_ablates_a_server_the_user_also_has(
    monkeypatch, tmp_path
) -> None:
    home = _fake_home_with_user_mcp(tmp_path)
    iso = tmp_path / "iso"
    HERMES_CONFIG.write(
        run_context(
            isolated_home=str(iso),
            mcp_servers={},
            spec_mcp_names=frozenset({"personal"}),
            user_customizations=True,
        ),
        iso / ".hermes",
        backend="hermes",
        real=home / ".hermes" / "config.yaml",
    )
    config = yaml.safe_load((iso / ".hermes" / "config.yaml").read_text())
    assert "mcp_servers" not in config


def test_hermes_errors_on_unset_mcp_env_var(monkeypatch, tmp_path) -> None:
    monkeypatch.delenv("MCP_TOKEN", raising=False)
    with pytest.raises(HarnessConfigurationError, match="MCP_TOKEN"):
        _run_hermes_mcp(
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


def test_hermes_secret_config_is_locked_down(monkeypatch, tmp_path) -> None:
    monkeypatch.setenv("MCP_TOKEN", "s3cr3t")
    _, seeded = _run_hermes_mcp(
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
    # The config now holds a resolved secret, so it must not be world-readable.
    if os.name == "posix":
        assert (seeded.stat().st_mode & 0o077) == 0


def test_hermes_diagnoses_model_selection_error(monkeypatch, tmp_path) -> None:
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(
            cmd,
            1,
            stdout="",
            stderr="hermes -z: agent failed: No access token found for "
            "Nous Portal login.",
        )

    _install(monkeypatch, home, fake_run)
    with pytest.raises(LoginRequired, match="hermes model") as exc:
        HermesHarness().run(
            run_context(
                prompt="Hello",
                model=None,
                timeout=12,
                isolated_home=str(iso),
            )
        )
    assert exc.value.command == ["hermes", "model"]


def test_hermes_passes_the_requested_model_to_the_attempt(
    monkeypatch, tmp_path
) -> None:
    # Without --model every attempt ran on the config.yaml default (#131).
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    _install(monkeypatch, home, fake_run)
    HermesHarness().run(
        run_context(
            prompt="Hello",
            model="openrouter/some-model",
            timeout=30,
            isolated_home=str(iso),
        )
    )

    run_cmd, run_kwargs = calls[1]
    # Through the environment, like the prompt, so no model string is ever
    # spliced into the shell script.
    assert '--model "$CALIPER_MODEL"' in run_cmd[2]
    assert run_kwargs["env"]["CALIPER_MODEL"] == "openrouter/some-model"


def test_hermes_omits_model_when_unspecified(monkeypatch, tmp_path) -> None:
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    _install(monkeypatch, home, fake_run)
    HermesHarness().run(
        run_context(prompt="Hello", model=None, timeout=30, isolated_home=str(iso))
    )

    run_cmd, run_kwargs = calls[1]
    assert "--model" not in run_cmd[2]
    assert "CALIPER_MODEL" not in run_kwargs["env"]
    assert "--skills" not in run_cmd[2]
    assert "CALIPER_SKILL" not in run_kwargs["env"]


def test_hermes_exports_the_session_whatever_its_source(monkeypatch, tmp_path) -> None:
    # hermes v0.21 tags a -z session `oneshot`, not `cli`; a --source filter
    # exported nothing, leaving every attempt with an empty transcript. The
    # isolated HERMES_HOME holds only this attempt's session, so none is needed.
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append(cmd)
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    _install(monkeypatch, home, fake_run)
    HermesHarness().run(
        run_context(prompt="Hello", model=None, timeout=30, isolated_home=str(iso))
    )

    script = calls[1][2]
    assert "sessions export -" in script
    assert "--source" not in script


def test_hermes_fails_on_an_unknown_model(monkeypatch, tmp_path) -> None:
    # Observed on hermes v0.18.0: an unknown model exits 0, prints the provider's
    # 404 to stderr, and exports a session holding only the user turn.
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()
    export = {
        "source": "cli",
        "model": "openrouter/bogus-model-xyz",
        "messages": [{"role": "user", "content": "Hello"}],
    }

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(
            cmd,
            0,
            stdout=json.dumps(export) + "\n",
            stderr="HTTP 404: Model 'openrouter/bogus-model-xyz' not found. The "
            "requested model does not exist in our configuration or OpenRouter "
            "catalog.\n",
        )

    _install(monkeypatch, home, fake_run)
    with pytest.raises(HarnessConfigurationError, match="bogus-model-xyz") as exc:
        HermesHarness().run(
            run_context(
                prompt="Hello",
                model="openrouter/bogus-model-xyz",
                timeout=12,
                isolated_home=str(iso),
            )
        )

    assert "Caliper ran hermes (Hermes Agent v0.18.0)" in str(exc.value)


def test_hermes_fails_on_an_unknown_model_with_a_nonzero_exit(
    monkeypatch, tmp_path
) -> None:
    # Observed on hermes v0.21.4: the same rejection now exits 2, and the export
    # carries a synthetic assistant turn, so a final output is no guard here.
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()
    export = {
        "source": "oneshot",
        "model": "openrouter/bogus-model-xyz",
        "messages": [
            {"role": "user", "content": "Hello"},
            {
                "role": "assistant",
                "content": "Your request was not processed. Send it again if "
                "you still want me to carry it out.",
            },
        ],
    }

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(
            cmd,
            2,
            stdout=json.dumps(export) + "\n",
            stderr="Model 'openrouter/bogus-model-xyz' isn't available on Nous "
            "Portal. Pick a different model with /model (or `hermes model` in a "
            "terminal).\n\nProvider said: HTTP 404: Model "
            "'openrouter/bogus-model-xyz' not found.\n",
        )

    _install(monkeypatch, home, fake_run)
    with pytest.raises(
        HarnessConfigurationError, match="could not run the requested model"
    ):
        HermesHarness().run(
            run_context(
                prompt="Hello",
                model="openrouter/bogus-model-xyz",
                timeout=12,
                isolated_home=str(iso),
            )
        )


def test_hermes_parses_export_trajectory(monkeypatch, tmp_path) -> None:
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()

    export = {
        "id": "20260703_000000_abc",
        "source": "cli",
        "model": "stepfun/step-3.7-flash:free",
        "messages": [
            {"role": "user", "content": "Run echo.", "tool_calls": None},
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "terminal",
                            "arguments": '{"command": "echo HELLO123"}',
                        },
                    }
                ],
            },
            {
                "role": "tool",
                "tool_name": "terminal",
                "tool_call_id": "call_1",
                "content": '{"output": "HELLO123", "exit_code": 0}',
            },
            {"role": "assistant", "content": "Done: HELLO123", "tool_calls": None},
        ],
    }

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(
            cmd, 0, stdout=json.dumps(export), stderr="Done: HELLO123"
        )

    _install(monkeypatch, home, fake_run)

    result = HermesHarness().run(
        run_context(
            prompt="Run echo",
            model=None,
            timeout=30,
            isolated_home=str(iso),
        )
    )

    assert result.final_output == "Done: HELLO123"
    assert [t.role for t in result.transcript] == [
        "user",
        "tool_use",
        "tool_result",
        "assistant",
    ]
    tool_use = result.transcript[1]
    assert tool_use.tool_name == "terminal"
    # tool_input is parsed from the JSON-string arguments so the cheat-detector
    # can inspect any paths/commands.
    assert tool_use.tool_input == {"command": "echo HELLO123"}
    assert "HELLO123" in result.transcript[2].tool_output
    # A successful run reports no error even though the final text is on stderr.
    assert result.error is None
    assert result.exit_code == 0
    # The concrete model is recovered from the export's top-level `model` field,
    # so a default-model run still records what actually ran.
    assert result.resolved_model == "stepfun/step-3.7-flash:free"


# What hermes had persisted when the timeout hit: a skill_view, then a hang.
_PARTIAL_SESSION = {
    "messages": [
        {"role": "user", "content": "Load slowpoke"},
        {
            "role": "assistant",
            "content": "Loaded slowpoke; waiting.",
            "tool_calls": [
                {
                    "function": {
                        "name": "skill_view",
                        "arguments": '{"name": "slowpoke"}',
                    }
                }
            ],
        },
    ]
}


@pytest.mark.parametrize(
    "export", ["recovered", "failed", "unreadable", "malformed", "cancelled"]
)
def test_hermes_timeout_recovers_the_persisted_session(
    monkeypatch, tmp_path, export
) -> None:
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()
    _install(monkeypatch, home, lambda cmd, **_kw: _version(cmd))
    exports = []

    def fake_execute(self, cmd, *, env, cwd, timeout, stdin):
        if cmd[0] == "/bin/sh":
            # The timeout kills the shell before its own export runs.
            return ProcessResult("", "", 124, timed_out=True)
        exports.append((cmd, env, timeout))
        if export == "failed":
            return ProcessResult("", "no session", 1, timed_out=False)
        if export == "cancelled":
            return ProcessResult("", "interrupted", -9, False, cancelled=True)
        if export == "malformed":
            # A record whose messages cannot be walked keeps the bare timeout.
            return ProcessResult('{"messages": 42}', "", 0, timed_out=False)
        stdout = '{"messages": 42}' if export == "unreadable" else _PARTIAL_SESSION
        return ProcessResult(json.dumps(stdout), "", 0, timed_out=False)

    monkeypatch.setattr(HermesHarness, "_execute", fake_execute)

    result = HermesHarness().run(
        run_context(prompt="Load slowpoke", timeout=30, isolated_home=str(iso))
    )

    # The export reads the attempt's isolated home, never the user's.
    [(cmd, env, timeout)] = exports
    assert cmd == ["hermes", "sessions", "export", "-"]
    assert env["HERMES_HOME"] == str(iso / ".hermes")
    assert timeout < 30
    # Whatever the export did, the attempt is still a timeout.
    assert result.timed_out
    assert result.cancelled is (export == "cancelled")
    detector = ActivationDetector(["slowpoke"], HermesHarness.activation_tool_names)
    if export == "recovered":
        assert [t.role for t in result.transcript] == ["user", "assistant", "tool_use"]
        assert result.final_output == "Loaded slowpoke; waiting."
        assert detector.detect(result.transcript) == ["slowpoke"]
    else:
        assert result.transcript == []
        assert result.final_output == ""


def test_hermes_judge_timeout_never_exports(monkeypatch, tmp_path) -> None:
    # A bare prompt runs against the developer's real ~/.hermes, whose sessions
    # are not caliper's to export.
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "hermes")
    calls = []

    def fake_execute(self, cmd, **kwargs):
        calls.append(cmd)
        return ProcessResult("", "", 124, timed_out=True)

    monkeypatch.setattr(HermesHarness, "_execute", fake_execute)

    result = HermesHarness().run_prompt("anything", cwd=str(tmp_path), timeout=1)

    assert result.error is not None
    assert [cmd[1] for cmd in calls] == ["-z"]


@pytest.mark.parametrize(
    ("model", "effort", "expected_flags"),
    [
        pytest.param(None, None, [], id="default"),
        pytest.param(
            "anthropic/claude-sonnet-4.6",
            None,
            ["--model", "anthropic/claude-sonnet-4.6"],
            id="model",
        ),
        pytest.param(None, "low", ["--reasoning", "low"], id="effort"),
        pytest.param(
            "anthropic/claude-sonnet-4.6",
            "low",
            ["--model", "anthropic/claude-sonnet-4.6", "--reasoning", "low"],
            id="model-and-effort",
        ),
    ],
)
def test_hermes_prompt_command_places_flags_after_z_prompt(
    monkeypatch, model, effort, expected_flags
) -> None:
    # -z takes PROMPT as its option value; inserting flags between -z and
    # prompt makes hermes' argparse exit 2 (#376).
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "hermes")
    monkeypatch.delenv("HERMES_CLI_PATH", raising=False)

    call = HermesHarness(effort=effort)._prompt_command("Grade this", model)

    assert call.argv == [
        "hermes",
        "-z",
        "Grade this",
        *expected_flags,
        "--ignore-rules",
    ]
    assert call.argv[call.argv.index("-z") + 1] == "Grade this"


def test_hermes_run_captures_token_usage_end_to_end(monkeypatch, tmp_path) -> None:
    """Smoke test: a full hermes run reads the export record's session-total token
    fields into AttemptResult.usage.

    Hermes aggregates usage per session, exposing flat top-level ``input_tokens``
    / ``output_tokens`` / ``cache_read_tokens`` / ``cache_write_tokens`` on the
    export record — the shape captured from a real ``hermes sessions export``.
    """
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()

    export = {
        "id": "20260704_000000_xyz",
        "source": "cli",
        "model": "claude-sonnet-4-6",
        "input_tokens": 800,
        "output_tokens": 60,
        "cache_read_tokens": 25,
        "cache_write_tokens": 10,
        "reasoning_tokens": 5,
        "actual_cost_usd": None,
        "messages": [
            {"role": "user", "content": "Write hello.", "tool_calls": None},
            {"role": "assistant", "content": "Wrote hello.", "tool_calls": None},
        ],
    }

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(
            cmd, 0, stdout=json.dumps(export), stderr="Wrote hello."
        )

    _install(monkeypatch, home, fake_run)

    result = HermesHarness().run(
        run_context(
            prompt="Write hello to a file",
            model=None,
            timeout=30,
            isolated_home=str(iso),
        )
    )

    assert result.final_output == "Wrote hello."
    assert result.usage is not None
    assert result.usage.input_tokens == 800  # non-cached
    assert result.usage.output_tokens == 60
    assert result.usage.cache_read_tokens == 25
    assert result.usage.cache_creation_tokens == 10  # from cache_write_tokens
    # reasoning_tokens has no TokenUsage field; total is the four disjoint fields.
    assert result.usage.total_tokens == 895


def test_hermes_missing_cli_raises_configuration_error(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: None)
    monkeypatch.delenv("HERMES_CLI_PATH", raising=False)

    with pytest.raises(HarnessConfigurationError, match="hermes CLI is not available"):
        HermesHarness().run(
            run_context(
                prompt="Hello",
                model=None,
                timeout=12,
                isolated_home=str(tmp_path),
            )
        )


def test_hermes_credit_failure_raises_configuration_error(
    monkeypatch, tmp_path
) -> None:
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(
            cmd, 1, stdout="", stderr="HTTP 400: You're out of extra usage."
        )

    _install(monkeypatch, home, fake_run)

    with pytest.raises(HarnessConfigurationError, match="provider/credential") as exc:
        HermesHarness().run(
            run_context(
                prompt="Hello",
                model=None,
                timeout=12,
                isolated_home=str(iso),
            )
        )
    # Credits are bought, not logged into.
    assert type(exc.value) is HarnessConfigurationError


def _run_hermes_export(monkeypatch, tmp_path, export: dict, *, mcp_servers=None):
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir(exist_ok=True)

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout=json.dumps(export), stderr="")

    _install(monkeypatch, home, fake_run)
    return HermesHarness().run(
        run_context(
            prompt="Call echo",
            model=None,
            timeout=30,
            isolated_home=str(iso),
            mcp_servers=mcp_servers,
        )
    )


def _mcp_usage_for_hermes(transcript, servers: list[str]) -> list[McpUsage]:
    turns = [
        TranscriptTurn(
            role=t.role,
            content=t.content,
            tool_name=t.tool_name,
            tool_input=t.tool_input,
            tool_output=t.tool_output,
        )
        for t in transcript
    ]
    task = TaskResult(
        task_id="task-001",
        task_name="echo",
        attempts=[
            AttemptRecord(
                attempt=1,
                output="caliper",
                duration_seconds=1.0,
                outcome=Outcome.PASS,
                transcript=turns,
            )
        ],
    )
    results = RunResults(
        run=RunMeta(
            spec="mcp-smoke",
            timestamp=datetime.now(timezone.utc),
            k=1,
            backend="hermes",
            mcp_servers=servers,
        ),
        task_results=[task],
        aggregate=AggregateScore.from_task_results([task], k=1),
    )
    return McpUsage.from_run_results(results)


def test_hermes_unwraps_deferred_tool_call_and_attributes_mcp_usage(
    monkeypatch, tmp_path
) -> None:
    export = {
        "source": "oneshot",
        "model": "gpt-6-luna",
        "messages": [
            {"role": "user", "content": "Call secret_word."},
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {
                        "id": "call_desc",
                        "type": "function",
                        "function": {
                            "name": "tool_describe",
                            "arguments": '{"names": ["mcp__echo__secret_word"]}',
                        },
                    }
                ],
            },
            {
                "role": "tool",
                "tool_name": "tool_describe",
                "tool_call_id": "call_desc",
                "content": '{"tools": {"mcp__echo__secret_word": {}}}',
            },
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {
                        "id": "call_mcp",
                        "type": "function",
                        "function": {
                            "name": "tool_call",
                            "arguments": json.dumps(
                                {
                                    "calls": [
                                        {
                                            "name": "mcp__echo__secret_word",
                                            "arguments": {},
                                        }
                                    ]
                                }
                            ),
                        },
                    }
                ],
            },
            {
                "role": "tool",
                "tool_name": "mcp__echo__secret_word",
                "tool_call_id": "call_mcp",
                "content": '{"result": "caliper"}',
            },
            {"role": "assistant", "content": "caliper"},
        ],
    }

    result = _run_hermes_export(
        monkeypatch,
        tmp_path,
        export,
        mcp_servers={"echo": McpServer(command="python3")},
    )

    tool_uses = [t for t in result.transcript if t.role == "tool_use"]
    assert [(t.tool_name, t.tool_input) for t in tool_uses] == [
        ("tool_describe", {"names": ["mcp__echo__secret_word"]}),
        ("mcp__echo__secret_word", {}),
    ]
    assert tool_uses[1].content == "[tool: mcp__echo__secret_word]"
    assert _mcp_usage_for_hermes(result.transcript, ["echo"]) == [
        McpUsage(server="echo", declared=True, used=1, observed=1, calls=1)
    ]


def test_hermes_unwraps_multi_entry_tool_call_with_dict_and_json_string_args(
    monkeypatch, tmp_path
) -> None:
    export = {
        "messages": [
            {"role": "user", "content": "Run two tools."},
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {
                        "function": {
                            "name": "tool_call",
                            "arguments": json.dumps(
                                {
                                    "calls": [
                                        {
                                            "name": "mcp__echo__first",
                                            "arguments": {"x": 1},
                                        },
                                        {
                                            "name": "mcp__echo__second",
                                            "arguments": '{"y": 2}',
                                        },
                                        {
                                            "name": "mcp__echo__third",
                                        },
                                    ]
                                }
                            ),
                        }
                    }
                ],
            },
            {"role": "assistant", "content": "done"},
        ]
    }

    result = _run_hermes_export(monkeypatch, tmp_path, export)

    tool_uses = [t for t in result.transcript if t.role == "tool_use"]
    assert [(t.tool_name, t.tool_input) for t in tool_uses] == [
        ("mcp__echo__first", {"x": 1}),
        ("mcp__echo__second", {"y": 2}),
        ("mcp__echo__third", None),
    ]
    assert _mcp_usage_for_hermes(result.transcript, ["echo"]) == [
        McpUsage(server="echo", declared=True, used=1, observed=1, calls=3)
    ]


@pytest.mark.parametrize(
    "payload",
    [
        {"name": "mcp__echo__secret_word", "arguments": '{"k": "v"}'},
        {
            "calls": json.dumps(
                [{"name": "mcp__echo__secret_word", "arguments": {"k": "v"}}]
            )
        },
        {"calls": {"name": "mcp__echo__secret_word", "arguments": {"k": "v"}}},
    ],
)
def test_hermes_unwraps_alternate_tool_call_envelopes(
    monkeypatch, tmp_path, payload
) -> None:
    export = {
        "messages": [
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {
                        "function": {
                            "name": "tool_call",
                            "arguments": json.dumps(payload),
                        }
                    }
                ],
            }
        ]
    }

    result = _run_hermes_export(monkeypatch, tmp_path, export)

    tool_uses = [t for t in result.transcript if t.role == "tool_use"]
    assert [(t.tool_name, t.tool_input) for t in tool_uses] == [
        ("mcp__echo__secret_word", {"k": "v"})
    ]


def test_hermes_attributes_direct_mcp_tool_call(monkeypatch, tmp_path) -> None:
    export = {
        "messages": [
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {
                        "function": {
                            "name": "mcp__echo__secret_word",
                            "arguments": "{}",
                        }
                    }
                ],
            },
            {
                "role": "tool",
                "tool_name": "mcp__echo__secret_word",
                "content": '{"result": "caliper"}',
            },
            {"role": "assistant", "content": "caliper"},
        ]
    }

    result = _run_hermes_export(monkeypatch, tmp_path, export)

    tool_uses = [t for t in result.transcript if t.role == "tool_use"]
    assert [(t.tool_name, t.tool_input) for t in tool_uses] == [
        ("mcp__echo__secret_word", {})
    ]
    assert _mcp_usage_for_hermes(result.transcript, ["echo"]) == [
        McpUsage(server="echo", declared=True, used=1, observed=1, calls=1)
    ]


def test_hermes_normalizes_hyphenated_mcp_server_names(monkeypatch, tmp_path) -> None:
    export = {
        "messages": [
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {
                        "function": {
                            "name": "tool_call",
                            "arguments": json.dumps(
                                {
                                    "calls": [
                                        {
                                            "name": "mcp__my_echo__secret_word",
                                            "arguments": {},
                                        }
                                    ]
                                }
                            ),
                        }
                    }
                ],
            },
            {
                "role": "tool",
                "tool_name": "mcp__my_echo__secret_word",
                "content": '{"result": "caliper"}',
            },
        ]
    }

    result = _run_hermes_export(
        monkeypatch,
        tmp_path / "hyphen",
        export,
        mcp_servers={"my-echo": McpServer(command="python3")},
    )
    assert [(t.role, t.tool_name) for t in result.transcript] == [
        ("tool_use", "mcp__my-echo__secret_word"),
        ("tool_result", "mcp__my-echo__secret_word"),
    ]
    assert _mcp_usage_for_hermes(result.transcript, ["my-echo"]) == [
        McpUsage(server="my-echo", declared=True, used=1, observed=1, calls=1)
    ]

    # When both `my-echo` and `my_echo` are configured, the exact match wins.
    both = _run_hermes_export(
        monkeypatch,
        tmp_path / "both",
        export,
        mcp_servers={
            "my-echo": McpServer(command="python3"),
            "my_echo": McpServer(command="python3"),
        },
    )
    assert [(t.role, t.tool_name) for t in both.transcript] == [
        ("tool_use", "mcp__my_echo__secret_word"),
        ("tool_result", "mcp__my_echo__secret_word"),
    ]


def test_hermes_unwraps_deferred_non_mcp_tool_for_activation(
    monkeypatch, tmp_path
) -> None:
    export = {
        "messages": [
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {
                        "function": {
                            "name": "tool_call",
                            "arguments": json.dumps(
                                {
                                    "calls": [
                                        {
                                            "name": "skill_view",
                                            "arguments": {"name": "my-skill"},
                                        }
                                    ]
                                }
                            ),
                        }
                    }
                ],
            }
        ]
    }

    result = _run_hermes_export(monkeypatch, tmp_path, export)
    detector = ActivationDetector(["my-skill"], HermesHarness.activation_tool_names)
    assert detector.detect(result.transcript) == ["my-skill"]


@pytest.mark.parametrize(
    "raw_arguments",
    [
        None,
        "",
        "not json",
        "{}",
        json.dumps({"calls": []}),
        json.dumps({"calls": "not-json"}),
        json.dumps({"calls": 42}),
        json.dumps({"calls": [123]}),
        json.dumps({"calls": [{"arguments": {}}]}),
        json.dumps({"calls": [{"name": "   "}]}),
        json.dumps({"calls": [{"name": "mcp__echo__ok"}, {"name": ""}]}),
    ],
)
def test_hermes_keeps_malformed_tool_call_as_tool_call(
    monkeypatch, tmp_path, raw_arguments
) -> None:
    export = {
        "messages": [
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {"function": {"name": "tool_call", "arguments": raw_arguments}}
                ],
            }
        ]
    }

    result = _run_hermes_export(monkeypatch, tmp_path, export)

    tool_uses = [t for t in result.transcript if t.role == "tool_use"]
    assert len(tool_uses) == 1
    assert tool_uses[0].tool_name == "tool_call"


# --- tool time ---------------------------------------------------------------


_TIMINGS = {"source": "message_timestamps", "available": True}


def test_hermes_modern_sequential_rounds_populate_turn_and_total_tool_time(
    monkeypatch, tmp_path
) -> None:
    export = {
        "source": "oneshot",
        "timings": _TIMINGS,
        "messages": [
            {"role": "user", "content": "Run two steps.", "timestamp": 1000.0},
            {
                "role": "assistant",
                "content": "",
                "timestamp": 1002.0,
                "tool_calls": [
                    {
                        "id": "call_1",
                        "function": {
                            "name": "terminal",
                            "arguments": '{"command": "ls"}',
                        },
                    }
                ],
            },
            {
                "role": "tool",
                "tool_name": "terminal",
                "tool_call_id": "call_1",
                "content": "a.txt",
                "timestamp": 1003.25,
            },
            {
                "role": "assistant",
                "content": "",
                "timestamp": 1006.0,
                "tool_calls": [
                    {
                        "id": "call_2",
                        "function": {
                            "name": "read_file",
                            "arguments": '{"path": "a.txt"}',
                        },
                    }
                ],
            },
            {
                "role": "tool",
                "tool_name": "read_file",
                "tool_call_id": "call_2",
                "content": "hello",
                "timestamp": 1006.5,
            },
            {"role": "assistant", "content": "Done.", "timestamp": 1008.0},
        ],
    }

    result = _run_hermes_export(monkeypatch, tmp_path, export)

    tool_uses = [t for t in result.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_uses] == [
        pytest.approx(1.25),
        pytest.approx(0.5),
    ]
    assert result.tool_seconds == pytest.approx(1.75)


def test_hermes_parallel_round_merges_span_without_per_turn_durations(
    monkeypatch, tmp_path
) -> None:
    export = {
        "source": "oneshot",
        "timings": _TIMINGS,
        "messages": [
            {"role": "user", "content": "Check both.", "timestamp": 2000.0},
            {
                "role": "assistant",
                "content": "",
                "timestamp": 2001.0,
                "tool_calls": [
                    {
                        "id": "call_a",
                        "function": {
                            "name": "terminal",
                            "arguments": '{"command": "a"}',
                        },
                    },
                    {
                        "id": "call_b",
                        "function": {
                            "name": "terminal",
                            "arguments": '{"command": "b"}',
                        },
                    },
                ],
            },
            {
                "role": "tool",
                "tool_name": "terminal",
                "tool_call_id": "call_a",
                "content": "A",
                "timestamp": 2002.2,
            },
            {
                "role": "tool",
                "tool_name": "terminal",
                "tool_call_id": "call_b",
                "content": "B",
                "timestamp": 2004.5,
            },
            {"role": "assistant", "content": "Both done.", "timestamp": 2006.0},
        ],
    }

    result = _run_hermes_export(monkeypatch, tmp_path, export)

    tool_uses = [t for t in result.transcript if t.role == "tool_use"]
    assert len(tool_uses) == 2
    assert [t.duration_seconds for t in tool_uses] == [None, None]
    assert result.tool_seconds == pytest.approx(3.5)


def test_hermes_times_single_and_multi_entry_deferred_tool_call_wrappers(
    monkeypatch, tmp_path
) -> None:
    export = {
        "source": "oneshot",
        "timings": _TIMINGS,
        "messages": [
            {"role": "user", "content": "Call MCP tools.", "timestamp": 3000.0},
            {
                "role": "assistant",
                "content": "",
                "timestamp": 3001.0,
                "tool_calls": [
                    {
                        "function": {
                            "name": "tool_call",
                            "arguments": json.dumps(
                                {
                                    "calls": [
                                        {
                                            "name": "mcp__echo__one",
                                            "arguments": {},
                                        }
                                    ]
                                }
                            ),
                        }
                    }
                ],
            },
            {
                "role": "tool",
                "tool_name": "mcp__echo__one",
                "content": "1",
                "timestamp": 3002.2,
            },
            {
                "role": "assistant",
                "content": "",
                "timestamp": 3005.0,
                "tool_calls": [
                    {
                        "function": {
                            "name": "tool_call",
                            "arguments": json.dumps(
                                {
                                    "calls": [
                                        {"name": "mcp__echo__two", "arguments": {}},
                                        {"name": "mcp__echo__three", "arguments": {}},
                                    ]
                                }
                            ),
                        }
                    }
                ],
            },
            {
                "role": "tool",
                "tool_name": "mcp__echo__two",
                "content": "2",
                "timestamp": 3006.0,
            },
            {
                "role": "tool",
                "tool_name": "mcp__echo__three",
                "content": "3",
                "timestamp": 3007.5,
            },
            # Also exercises closing an open round at end-of-messages.
        ],
    }

    result = _run_hermes_export(monkeypatch, tmp_path, export)

    tool_uses = [t for t in result.transcript if t.role == "tool_use"]
    assert [t.tool_name for t in tool_uses] == [
        "mcp__echo__one",
        "mcp__echo__two",
        "mcp__echo__three",
    ]
    assert [t.duration_seconds for t in tool_uses] == [
        pytest.approx(1.2),
        None,
        None,
    ]
    assert result.tool_seconds == pytest.approx(1.2 + 2.5)


def test_hermes_modern_zero_tool_run_and_edge_cases(monkeypatch, tmp_path) -> None:
    zero_export = {
        "source": "oneshot",
        "timings": _TIMINGS,
        "messages": [
            {"role": "user", "content": "Hi", "timestamp": 4000.0},
            {"role": "assistant", "content": "Hello!", "timestamp": 4001.0},
        ],
    }
    assert (
        _run_hermes_export(monkeypatch, tmp_path / "zero", zero_export).tool_seconds
        == 0.0
    )

    # Zero-duration timed tool call records 0.0 rather than None.
    instant_export = {
        "source": "oneshot",
        "timings": _TIMINGS,
        "messages": [
            {
                "role": "assistant",
                "content": "",
                "timestamp": 4010.0,
                "tool_calls": [{"function": {"name": "terminal", "arguments": "{}"}}],
            },
            {
                "role": "tool",
                "tool_name": "terminal",
                "content": "ok",
                "timestamp": 4010.0,
            },
        ],
    }
    instant_res = _run_hermes_export(monkeypatch, tmp_path / "instant", instant_export)
    assert instant_res.tool_seconds == 0.0
    assert instant_res.transcript[0].duration_seconds == 0.0

    # Tool calls without valid timestamps stay None (never falsely 0.0).
    missing_ts_export = {
        "source": "oneshot",
        "timings": _TIMINGS,
        "messages": [
            {
                "role": "assistant",
                "content": "",
                "timestamp": True,
                "tool_calls": [{"function": {"name": "terminal", "arguments": "{}"}}],
            },
            {
                "role": "tool",
                "tool_name": "terminal",
                "content": "ok",
                "timestamp": 4020.0,
            },
        ],
    }
    missing_res = _run_hermes_export(monkeypatch, tmp_path / "badts", missing_ts_export)
    assert missing_res.tool_seconds is None
    assert missing_res.transcript[0].duration_seconds is None

    # Inverted timestamps (clock went backwards) are ignored rather than negative.
    inverted_export = {
        "source": "oneshot",
        "timings": _TIMINGS,
        "messages": [
            {
                "role": "assistant",
                "content": "",
                "timestamp": 4050.0,
                "tool_calls": [{"function": {"name": "terminal", "arguments": "{}"}}],
            },
            {
                "role": "tool",
                "tool_name": "terminal",
                "content": "ok",
                "timestamp": 4049.0,
            },
        ],
    }
    inverted_res = _run_hermes_export(
        monkeypatch, tmp_path / "inverted", inverted_export
    )
    assert inverted_res.tool_seconds is None
    assert inverted_res.transcript[0].duration_seconds is None


@pytest.mark.parametrize(
    "timings_field",
    [
        pytest.param(None, id="missing-timings"),
        pytest.param(
            {"source": "message_timestamps", "available": False}, id="unavailable"
        ),
        pytest.param({"available": 1}, id="non-bool-true"),
    ],
)
def test_hermes_legacy_export_leaves_tool_seconds_none_despite_timestamps(
    monkeypatch, tmp_path, timings_field
) -> None:
    # Legacy Hermes batch-flushed messages milliseconds apart at turn end, so
    # timestamps must be ignored unless timings.available is literally True.
    export: dict[str, object] = {
        "source": "oneshot",
        "messages": [
            {"role": "user", "content": "Run ls.", "timestamp": 5000.0},
            {
                "role": "assistant",
                "content": "",
                "timestamp": 5001.0,
                "tool_calls": [
                    {
                        "id": "call_1",
                        "function": {
                            "name": "terminal",
                            "arguments": '{"command": "ls"}',
                        },
                    }
                ],
            },
            {
                "role": "tool",
                "tool_name": "terminal",
                "tool_call_id": "call_1",
                "content": "a.txt",
                "timestamp": 5001.005,
            },
            {"role": "assistant", "content": "a.txt", "timestamp": 5001.01},
        ],
    }
    if timings_field is not None:
        export["timings"] = timings_field

    result = _run_hermes_export(monkeypatch, tmp_path, export)

    assert result.tool_seconds is None
    assert all(t.duration_seconds is None for t in result.transcript)


def test_hermes_timeout_recovery_keeps_completed_tool_rounds_when_timings_available(
    monkeypatch, tmp_path
) -> None:
    home = _fake_home(tmp_path)
    iso = tmp_path / "iso"
    iso.mkdir()
    _install(monkeypatch, home, lambda cmd, **_kw: _version(cmd))
    recovered = {
        "timings": _TIMINGS,
        "messages": [
            {"role": "user", "content": "Run then hang.", "timestamp": 6000.0},
            {
                "role": "assistant",
                "content": "",
                "timestamp": 6001.0,
                "tool_calls": [
                    {"function": {"name": "terminal", "arguments": '{"command": "ok"}'}}
                ],
            },
            {
                "role": "tool",
                "tool_name": "terminal",
                "content": "ok",
                "timestamp": 6002.4,
            },
            # Second tool call hung before any role=="tool" result persisted.
            {
                "role": "assistant",
                "content": "",
                "timestamp": 6003.0,
                "tool_calls": [
                    {
                        "function": {
                            "name": "terminal",
                            "arguments": '{"command": "sleep 999"}',
                        }
                    }
                ],
            },
        ],
    }

    def fake_execute(self, cmd, *, env, cwd, timeout, stdin):
        if cmd[0] == "/bin/sh":
            return ProcessResult("", "", 124, timed_out=True)
        return ProcessResult(json.dumps(recovered), "", 0, timed_out=False)

    monkeypatch.setattr(HermesHarness, "_execute", fake_execute)

    result = HermesHarness().run(
        run_context(prompt="Run then hang.", timeout=30, isolated_home=str(iso))
    )

    assert result.timed_out is True
    tool_uses = [t for t in result.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_uses] == [pytest.approx(1.4), None]
    assert result.tool_seconds == pytest.approx(1.4)


def test_hermes_user_only_export_stays_none_even_with_timings_available(
    monkeypatch, tmp_path
) -> None:
    user_only = {
        "source": "oneshot",
        "timings": _TIMINGS,
        "messages": [{"role": "user", "content": "Hello?", "timestamp": 7000.0}],
    }
    res = _run_hermes_export(monkeypatch, tmp_path, user_only)
    assert [t.role for t in res.transcript] == ["user"]
    assert res.tool_seconds is None


def test_hermes_interleaved_system_message_does_not_close_tool_round(
    monkeypatch, tmp_path
) -> None:
    export = {
        "source": "oneshot",
        "timings": _TIMINGS,
        "messages": [
            {"role": "user", "content": "Run tool.", "timestamp": 8000.0},
            {
                "role": "assistant",
                "content": "",
                "timestamp": 8001.0,
                "tool_calls": [
                    {"function": {"name": "terminal", "arguments": '{"command": "ls"}'}}
                ],
            },
            # System/metadata row between assistant tool_calls and tool result must
            # not prematurely close the open tool round.
            {"role": "system", "content": "context notice", "timestamp": 8001.5},
            {
                "role": "tool",
                "tool_name": "terminal",
                "content": "a.txt",
                "timestamp": 8003.25,
            },
            {
                "role": "assistant",
                "content": "",
                "timestamp": 8005.0,
                "tool_calls": [
                    {"function": {"name": "terminal", "arguments": '{"command": "a"}'}},
                    {"function": {"name": "terminal", "arguments": '{"command": "b"}'}},
                ],
            },
            {
                "role": "tool",
                "tool_name": "terminal",
                "content": "A",
                "timestamp": 8006.0,
            },
            {"role": "system", "content": "mid-batch notice", "timestamp": 8006.5},
            {
                "role": "tool",
                "tool_name": "terminal",
                "content": "B",
                "timestamp": 8008.0,
            },
            {"role": "assistant", "content": "Done.", "timestamp": 8009.0},
        ],
    }

    res = _run_hermes_export(monkeypatch, tmp_path, export)
    tool_uses = [t for t in res.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_uses] == [
        pytest.approx(2.25),
        None,
        None,
    ]
    assert res.tool_seconds == pytest.approx(2.25 + 3.0)
