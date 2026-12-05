from __future__ import annotations

import json
import os
import stat
import subprocess
from pathlib import Path

import pytest
from conftest import patch_cli_calls, run_context

from caliper.harness.base import HarnessConfigurationError, LoginRequired, ProcessResult
from caliper.harness.opencode import OPENCODE_CONFIG, OpenCodeHarness
from caliper.harness.refusal import RefusalKind
from caliper.schema.spec import McpServer, PlantedShellCall, PlantedTurn

# Events as opencode 1.19.5 wrote them for a read of note.txt and an answer,
# trimmed to the fields caliper reads.
_STREAM = [
    {"type": "step_start", "part": {"type": "step-start"}},
    {
        "type": "tool_use",
        "part": {
            "type": "tool",
            "tool": "read",
            "callID": "call_1",
            "state": {
                "status": "completed",
                "input": {"filePath": "/work/note.txt"},
                "output": "1: hello caliper",
            },
        },
    },
    {
        "type": "step_finish",
        "part": {
            "type": "step-finish",
            "reason": "tool-calls",
            "tokens": {
                "total": 25196,
                "input": 23299,
                "output": 105,
                "reasoning": 0,
                "cache": {"write": 0, "read": 1792},
            },
        },
    },
    {"type": "step_start", "part": {"type": "step-start"}},
    {"type": "text", "part": {"type": "text", "text": "hello caliper"}},
    {
        "type": "step_finish",
        "part": {
            "type": "step-finish",
            "reason": "stop",
            "tokens": {
                "total": 25311,
                "input": 218,
                "output": 5,
                "reasoning": 3,
                "cache": {"write": 7, "read": 25088},
            },
        },
    },
]


def _stdout(events: list[dict]) -> str:
    return "\n".join(json.dumps(event) for event in events)


def _spawned(monkeypatch, tmp_path, stdout="", **ctx):
    """Run one attempt against a fake opencode; every call it made, in order."""
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd[1:] == ["--version"]:
            return subprocess.CompletedProcess(cmd, 0, stdout="1.19.5\n", stderr="")
        return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "opencode")
    # A declared server is written, never started.
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )
    patch_cli_calls(monkeypatch, fake_run)
    (tmp_path / "work").mkdir(exist_ok=True)
    fields = {
        "isolated_home": str(tmp_path / "home"),
        "workdir": str(tmp_path / "work"),
        **ctx,
    }
    result = OpenCodeHarness(model=fields.pop("engine", None)).run(
        run_context(**fields)
    )
    return calls, result


def test_opencode_takes_the_prompt_on_stdin_and_runs_unattended(
    monkeypatch, tmp_path
) -> None:
    calls, _ = _spawned(monkeypatch, tmp_path, prompt="Fix the bug", model="a/b")

    cmd, kwargs = calls[-1]
    assert cmd[:2] == ["opencode", "run"]
    assert cmd[cmd.index("--format") + 1] == "json"
    assert cmd[cmd.index("--model") + 1] == "a/b"
    assert "--auto" in cmd
    # A fixed title: no small-model call to name the session.
    assert cmd[cmd.index("--title") + 1] == "caliper"
    # An argv prompt containing a space reaches the agent in quotes.
    assert "Fix the bug" not in cmd
    assert kwargs["input"] == "Fix the bug"
    env = kwargs["env"]
    assert env["HOME"] == str(tmp_path / "home")
    assert env["OPENCODE_DISABLE_AUTOUPDATE"] == "1"
    assert "XDG_CONFIG_HOME" not in env


def test_opencode_names_no_model_when_none_is_asked_for(monkeypatch, tmp_path) -> None:
    calls, _ = _spawned(monkeypatch, tmp_path)

    assert "--model" not in calls[-1][0]


def test_opencode_reads_turns_answer_and_summed_usage(monkeypatch, tmp_path) -> None:
    _, result = _spawned(monkeypatch, tmp_path, stdout=_stdout(_STREAM))

    assert [turn.role for turn in result.transcript] == [
        "tool_use",
        "tool_result",
        "assistant",
    ]
    assert result.transcript[0].tool_name == "read"
    assert result.transcript[0].tool_input == {"filePath": "/work/note.txt"}
    assert result.transcript[1].tool_output == "1: hello caliper"
    assert result.final_output == "hello caliper"
    usage = result.usage
    assert usage.input_tokens == 23299 + 218
    # Reasoning is counted apart from output, and folded back in.
    assert usage.output_tokens == 105 + 5 + 3
    assert usage.cache_read_tokens == 1792 + 25088
    assert usage.cache_creation_tokens == 7


def test_an_mcp_tool_reads_under_its_servers_qualified_name(
    monkeypatch, tmp_path
) -> None:
    """opencode spells it ``<server>_<tool>``; the longest declared server wins."""
    calls = [
        {"type": "tool_use", "part": {"tool": tool, "state": {"output": "ok"}}}
        for tool in ("mail_archive_read", "mail_send", "todowrite")
    ]
    servers = {
        "mail": McpServer(command="python3"),
        "mail.archive": McpServer(command="python3"),
    }

    _, result = _spawned(
        monkeypatch, tmp_path, stdout=_stdout(calls), mcp_servers=servers
    )

    assert [t.tool_name for t in result.transcript if t.role == "tool_use"] == [
        "mcp__mail.archive__read",
        "mcp__mail__send",
        "todowrite",
    ]


def test_disabled_user_mcp_server_does_not_normalize_tool_prefixes(
    monkeypatch, tmp_path
) -> None:
    config_root = tmp_path / "user-config"
    real = config_root / "opencode"
    real.mkdir(parents=True)
    (real / "opencode.json").write_text(
        json.dumps(
            {
                "mcp": {
                    "web": {
                        "type": "local",
                        "command": ["web-mcp"],
                        "enabled": False,
                    },
                    "mail": {
                        "type": "local",
                        "command": ["mail-mcp"],
                        "enabled": True,
                    },
                }
            }
        )
    )
    monkeypatch.setenv("XDG_CONFIG_HOME", str(config_root))
    calls = [
        {"type": "tool_use", "part": {"tool": tool, "state": {"output": "ok"}}}
        for tool in ("web_fetch", "mail_send")
    ]

    _, result = _spawned(
        monkeypatch, tmp_path, stdout=_stdout(calls), user_customizations=True
    )

    assert [t.tool_name for t in result.transcript if t.role == "tool_use"] == [
        "web_fetch",
        "mcp__mail__send",
    ]
    assert result.loaded_user_customizations == [
        "mcp:mail",
        "settings:opencode.json",
    ]


def test_declared_servers_are_written_in_opencodes_shape(monkeypatch, tmp_path) -> None:
    servers = {
        "echo": McpServer(command="python3", args=["echo.py"], env={"K": "v"}),
        "web": McpServer(type="http", url="https://x/mcp", headers={"A": "b"}),
    }

    _spawned(monkeypatch, tmp_path, mcp_servers=servers)

    home = tmp_path / "home" / ".config" / "opencode"
    assert OPENCODE_CONFIG.read(home)["mcp"] == {
        "echo": {
            "type": "local",
            "command": ["python3", "echo.py"],
            "environment": {"K": "v"},
        },
        "web": {"type": "remote", "url": "https://x/mcp", "headers": {"A": "b"}},
    }
    if os.name == "posix":
        assert stat.S_IMODE((home / "opencode.json").stat().st_mode) == 0o600


def test_an_isolated_attempt_keeps_only_the_users_providers_and_model(
    monkeypatch, tmp_path
) -> None:
    real = Path.home() / ".config" / "opencode"
    real.mkdir(parents=True)
    # opencode accepts comments and trailing commas in its config.
    (real / "opencode.json").write_text(
        """{
          // the user's own
          "model": "openai/gpt-6.1-terra",
          "provider": {"local": {"options": {"baseURL": "http://localhost:1234/v1"}}},
          "plugin": ["opencode-notifier"],
          "mcp": {"mine": {"type": "local", "command": ["mine"]}}, // a comma, then a note
        }"""
    )

    _spawned(monkeypatch, tmp_path)

    config = OPENCODE_CONFIG.read(tmp_path / "home" / ".config" / "opencode")
    assert config == {
        "model": "openai/gpt-6.1-terra",
        "provider": {"local": {"options": {"baseURL": "http://localhost:1234/v1"}}},
    }


def test_the_login_is_seeded_from_the_xdg_data_home(monkeypatch, tmp_path) -> None:
    data = tmp_path / "data"
    (data / "opencode").mkdir(parents=True)
    (data / "opencode" / "auth.json").write_text('{"openai": {"type": "oauth"}}')
    monkeypatch.setenv("XDG_DATA_HOME", str(data))

    _spawned(monkeypatch, tmp_path)

    seeded = tmp_path / "home" / ".local" / "share" / "opencode" / "auth.json"
    assert seeded.read_text() == '{"openai": {"type": "oauth"}}'


@pytest.mark.parametrize("customizations", [False, True])
def test_a_jsonc_only_config_preserves_the_users_connection(
    monkeypatch, tmp_path, customizations
) -> None:
    real = Path.home() / ".config" / "opencode"
    real.mkdir(parents=True)
    (real / "opencode.jsonc").write_text(
        '{"model": "local/test", "provider": {"local": {"options": '
        '{"baseURL": "http://localhost:1234/v1"}}}, "instructions": ["rules.md"],}'
    )

    _, result = _spawned(monkeypatch, tmp_path, user_customizations=customizations)

    config = OPENCODE_CONFIG.read(tmp_path / "home" / ".config" / "opencode")
    expected = {
        "model": "local/test",
        "provider": {"local": {"options": {"baseURL": "http://localhost:1234/v1"}}},
    }
    if customizations:
        expected["instructions"] = ["rules.md"]
    assert config == expected
    assert result.loaded_user_customizations == (
        ["settings:opencode.jsonc"] if customizations else None
    )


@pytest.mark.parametrize("customizations", [False, True])
def test_global_config_files_merge_in_opencodes_order(
    monkeypatch, tmp_path, customizations
) -> None:
    real = Path.home() / ".config" / "opencode"
    real.mkdir(parents=True)
    (real / "config.json").write_text(
        json.dumps(
            {
                "model": "local/old",
                "enabled_providers": ["old"],
                "provider": {
                    "local": {"name": "Local", "options": {"baseURL": "http://old"}}
                },
                "mcp": {"mine": {"type": "local", "command": ["mine"]}},
            }
        )
    )
    (real / "opencode.json").write_text(
        json.dumps(
            {
                "model": "local/json",
                "provider": {"local": {"options": {"apiKey": "test-key"}}},
                "instructions": ["old.md"],
            }
        )
    )
    (real / "opencode.jsonc").write_text(
        json.dumps(
            {
                "model": "local/jsonc",
                "enabled_providers": ["local"],
                "provider": {"local": {"options": {"baseURL": "http://new"}}},
                "instructions": ["new.md"],
            }
        )
    )

    _, result = _spawned(monkeypatch, tmp_path, user_customizations=customizations)

    config = OPENCODE_CONFIG.read(tmp_path / "home" / ".config" / "opencode")
    expected = {
        "model": "local/jsonc",
        "enabled_providers": ["local"],
        "provider": {
            "local": {
                "name": "Local",
                "options": {"baseURL": "http://new", "apiKey": "test-key"},
            }
        },
    }
    if customizations:
        expected["instructions"] = ["new.md"]
        expected["mcp"] = {"mine": {"type": "local", "command": ["mine"]}}
    assert config == expected
    assert result.loaded_user_customizations == (
        [
            "mcp:mine",
            "settings:config.json",
            "settings:opencode.json",
            "settings:opencode.jsonc",
        ]
        if customizations
        else None
    )


@pytest.mark.parametrize("normal_type", ["api", "oauth"])
def test_an_isolated_attempt_refuses_wellknown_remote_settings(
    monkeypatch, tmp_path, normal_type
) -> None:
    data = tmp_path / "user-data"
    real = data / "opencode"
    real.mkdir(parents=True)
    monkeypatch.setenv("XDG_DATA_HOME", str(data))
    (real / "auth.json").write_text(
        json.dumps(
            {
                "provider": {"type": normal_type, "key": "normal-secret"},
                "https://private.example": {
                    "type": "wellknown",
                    "key": "PRIVATE_KEY",
                    "token": "private-token",
                },
            }
        )
    )

    with pytest.raises(HarnessConfigurationError) as raised:
        _spawned(monkeypatch, tmp_path)

    message = str(raised.value)
    assert "remote settings" in message
    assert "--user-customizations" in message
    assert "API/OAuth" in message
    for private in (
        "https://private.example",
        "PRIVATE_KEY",
        "private-token",
        "normal-secret",
    ):
        assert private not in message


@pytest.mark.parametrize("state", ["active", "ablated", "direct"])
def test_wellknown_settings_refuse_declared_mcp_even_with_user_customizations(
    monkeypatch, tmp_path, state
) -> None:
    data = tmp_path / "user-data"
    real = data / "opencode"
    real.mkdir(parents=True)
    monkeypatch.setenv("XDG_DATA_HOME", str(data))
    (real / "auth.json").write_text(
        '{"https://private.example": {"type": "wellknown", "key": "KEY", "token": "secret"}}'
    )
    servers = {} if state == "ablated" else {"echo": McpServer(command="echo")}
    names = frozenset() if state == "direct" else frozenset({"echo"})

    with pytest.raises(
        HarnessConfigurationError, match="declared or ablated"
    ) as raised:
        _spawned(
            monkeypatch,
            tmp_path,
            user_customizations=True,
            mcp_servers=servers,
            spec_mcp_names=names,
        )

    assert "API/OAuth" in str(raised.value)
    assert "private.example" not in str(raised.value)
    assert "secret" not in str(raised.value)


def test_remote_settings_are_allowed_but_unlisted_with_user_customizations(
    monkeypatch, tmp_path
) -> None:
    data = tmp_path / "user-data"
    real = data / "opencode"
    real.mkdir(parents=True)
    monkeypatch.setenv("XDG_DATA_HOME", str(data))
    auth = '{"https://private.example": {"type": "wellknown", "key": "KEY", "token": "token"}}'
    (real / "auth.json").write_text(auth)

    _, result = _spawned(monkeypatch, tmp_path, user_customizations=True)

    assert result.loaded_user_customizations == ["mcp:(not listed)"]
    seeded = tmp_path / "home" / ".local" / "share" / "opencode" / "auth.json"
    assert seeded.read_text() == auth


@pytest.mark.parametrize("normal_type", ["api", "oauth"])
def test_normal_provider_logins_remain_available_when_isolated(
    monkeypatch, tmp_path, normal_type
) -> None:
    data = tmp_path / "user-data"
    real = data / "opencode"
    real.mkdir(parents=True)
    monkeypatch.setenv("XDG_DATA_HOME", str(data))
    auth = json.dumps({"provider": {"type": normal_type, "key": "normal-secret"}})
    (real / "auth.json").write_text(auth)

    _, result = _spawned(monkeypatch, tmp_path)

    assert result.loaded_user_customizations is None
    seeded = tmp_path / "home" / ".local" / "share" / "opencode" / "auth.json"
    assert seeded.read_text() == auth


def test_copied_user_directories_are_recorded_without_a_json_config(
    monkeypatch, tmp_path
) -> None:
    config_root = tmp_path / "user-config"
    real = config_root / "opencode"
    (real / "plugins").mkdir(parents=True)
    (real / "agents").mkdir()
    (real / "tools").mkdir()
    (real / "modes").mkdir()
    (real / "plugins" / "probe.js").write_text("export default async () => ({})")
    (real / "agents" / "review.md").write_text("Review the code.")
    # Hidden Finder metadata and empty directories are ignored by OpenCode's scanners.
    (real / "tools" / ".DS_Store").write_bytes(b"\x00\x00")
    (real / "modes" / "empty-subdir").mkdir()
    monkeypatch.setenv("XDG_CONFIG_HOME", str(config_root))

    _, result = _spawned(monkeypatch, tmp_path, user_customizations=True)

    assert result.loaded_user_customizations == ["plugin:plugins/", "settings:agents/"]
    copied = tmp_path / "home" / ".config" / "opencode"
    assert (
        copied / "plugins" / "probe.js"
    ).read_text() == "export default async () => ({})"
    assert (copied / "agents" / "review.md").read_text() == "Review the code."


def test_singular_skill_directory_and_bom_wellknown_auth_are_handled(
    monkeypatch, tmp_path
) -> None:
    config_root = tmp_path / "user-config"
    singular = config_root / "opencode" / "skill" / "solo"
    singular.mkdir(parents=True)
    (singular / "SKILL.md").write_text(
        "---\nname: solo\ndescription: singular root\n---\nUse solo."
    )
    data = tmp_path / "user-data"
    (data / "opencode").mkdir(parents=True)
    (data / "opencode" / "auth.json").write_bytes(
        b'\xef\xbb\xbf{"https://private.example": {"type": "wellknown", "key": "K", "token": "T"}}'
    )
    monkeypatch.setenv("XDG_CONFIG_HOME", str(config_root))
    monkeypatch.setenv("XDG_DATA_HOME", str(data))

    with pytest.raises(HarnessConfigurationError, match="remote settings"):
        _spawned(monkeypatch, tmp_path)

    _, result = _spawned(monkeypatch, tmp_path, user_customizations=True)
    assert result.loaded_user_customizations == ["mcp:(not listed)", "skill:solo"]


def test_empty_bom_and_v2_opencode_configs_normalize_across_files(
    monkeypatch, tmp_path
) -> None:
    config_root = tmp_path / "user-config"
    real = config_root / "opencode"
    real.mkdir(parents=True)
    # 0-byte config.json, UTF-8 BOM + V2 shorthands in opencode.json, override in jsonc.
    (real / "config.json").write_text("")
    (real / "opencode.json").write_bytes(
        b'\xef\xbb\xbf{"permission": "allow", '
        b'"model": {"providerID": "local", "model": "v2"}, '
        b'"mcp": {"servers": {"echo": {"type": "local", "command": ["user-echo"]}, '
        b'"keep": {"type": "local", "command": ["keep-cmd"]}}}}'
    )
    (real / "opencode.jsonc").write_text('{"permission": {"bash": "deny"}}')
    monkeypatch.setenv("XDG_CONFIG_HOME", str(config_root))

    _, result = _spawned(
        monkeypatch,
        tmp_path,
        user_customizations=True,
        mcp_servers={},
        spec_mcp_names=frozenset({"echo"}),
    )

    staged = OPENCODE_CONFIG.read(tmp_path / "home" / ".config" / "opencode")
    assert staged["model"] == "local/v2"
    assert staged["permission"] == {"*": "allow", "bash": "deny"}
    assert set(staged["mcp"]) == {"keep"}
    assert "mcp:keep" in result.loaded_user_customizations
    assert "mcp:echo" not in result.loaded_user_customizations


@pytest.mark.skipif(os.name == "nt", reason="symlinks need privileges on Windows")
def test_user_directory_links_survive_staging_when_dangling_or_escaping(
    monkeypatch, tmp_path
) -> None:
    config_root = tmp_path / "user-config"
    shared = tmp_path / "shared"
    shared.mkdir()
    (shared / "review.md").write_text("Shared reviewer.")
    agents = config_root / "opencode" / "agents"
    agents.mkdir(parents=True)
    (agents / "review.md").symlink_to("../../../shared/review.md")
    (agents / "dangling.md").symlink_to("missing.md")
    monkeypatch.setenv("XDG_CONFIG_HOME", str(config_root))

    _, result = _spawned(monkeypatch, tmp_path, user_customizations=True)

    copied = tmp_path / "home" / ".config" / "opencode" / "agents"
    assert (copied / "review.md").read_text() == "Shared reviewer."
    assert (copied / "dangling.md").is_symlink()
    assert result.loaded_user_customizations == ["settings:agents/"]


def test_v1_server_named_servers_and_v2_aliases_merge_cleanly(
    monkeypatch, tmp_path
) -> None:
    config_root = tmp_path / "xdg-config"
    real = config_root / "opencode"
    real.mkdir(parents=True)
    (real / "config.json").write_text(
        json.dumps(
            {
                "mcp": {
                    "servers": {"type": "local", "command": ["v1-named-servers"]},
                },
                "skills": ["/dir-one", "https://example.com/skill"],
                "agents": {
                    "reviewer": {
                        "system": "Review carefully.",
                        "model": {"providerID": "openai", "model": "gpt-6.1-terra"},
                    }
                },
                "commands": {
                    "ship": {
                        "template": "Ship it.",
                        "model": {"providerID": "openai", "model": "gpt-6.1-mini"},
                    }
                },
            }
        )
    )
    (real / "opencode.jsonc").write_text(
        json.dumps(
            {
                "mcp": {
                    "timeout": {"catalog": 5000, "execution": 5000},
                    "servers": {"extra": {"type": "local", "command": ["v2-extra"]}},
                },
                "skills": {"paths": ["/dir-two"]},
                "agent": {"reviewer": {"description": "Code reviewer"}},
            }
        )
    )
    monkeypatch.setenv("XDG_CONFIG_HOME", str(config_root))

    _, result = _spawned(monkeypatch, tmp_path, user_customizations=True)

    staged = json.loads(
        (tmp_path / "home" / ".config" / "opencode" / "opencode.json").read_text()
    )
    assert staged["mcp"] == {
        "servers": {"type": "local", "command": ["v1-named-servers"]},
        "extra": {"type": "local", "command": ["v2-extra"]},
    }
    assert staged["experimental"]["mcp_timeout"] == 5000
    assert staged["skills"] == {
        "paths": ["/dir-two"],
        "urls": ["https://example.com/skill"],
    }
    assert "agents" not in staged
    assert staged["agent"]["reviewer"] == {
        "prompt": "Review carefully.",
        "model": "openai/gpt-6.1-terra",
        "description": "Code reviewer",
    }
    assert "commands" not in staged
    assert staged["command"]["ship"]["model"] == "openai/gpt-6.1-mini"
    assert "mcp:servers" in (result.loaded_user_customizations or [])
    assert "mcp:extra" in (result.loaded_user_customizations or [])
    assert "mcp:timeout" not in (result.loaded_user_customizations or [])


def test_a_rejected_key_is_a_login_refusal(monkeypatch, tmp_path) -> None:
    failed = {
        "type": "error",
        "error": {
            "name": "APIError",
            "data": {"message": "invalid x-api-key", "statusCode": 401},
        },
    }

    with pytest.raises(LoginRequired) as raised:
        _spawned(monkeypatch, tmp_path, stdout=_stdout([failed]))

    assert "APIError (401): invalid x-api-key" in str(raised.value)
    assert raised.value.command == ["opencode", "auth", "login"]


def test_a_throttle_in_an_error_event_is_retried_not_refused() -> None:
    harness = OpenCodeHarness()
    throttled = {
        "type": "error",
        "error": {
            "name": "APIError",
            "data": {"message": "slow down", "statusCode": 429},
        },
    }
    proc = ProcessResult(_stdout([throttled]), "", 1, False)

    refusal = harness._refusal(proc, harness._read(proc, run_context()))

    assert refusal is not None
    assert refusal.kind is RefusalKind.THROTTLE


def test_an_unknown_model_stops_the_run_with_how_to_list_models(
    monkeypatch, tmp_path
) -> None:
    """opencode's stream says only "Unexpected server error"; its log names the model."""
    stream = {
        "type": "error",
        "error": {
            "name": "UnknownError",
            "data": {"message": "Unexpected server error. Check server logs."},
        },
    }
    log = (
        "timestamp=2026-11-15T02:39:12.413Z level=ERROR message=failed "
        'error="ProviderModelNotFoundError: Model not found: opencode/bogus."'
    )

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return subprocess.CompletedProcess(cmd, 0, stdout="1.19.5\n", stderr="")
        return subprocess.CompletedProcess(cmd, 1, stdout=_stdout([stream]), stderr=log)

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "opencode")
    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError) as raised:
        OpenCodeHarness(model="opencode/bogus").run(
            run_context(isolated_home=str(tmp_path / "home"), workdir=str(tmp_path))
        )

    message = str(raised.value)
    assert "Model not found: opencode/bogus." in message
    assert "opencode models" in message
    assert "--model opencode:<provider>/<model>" in message


def test_the_judge_runs_without_auto_approval_in_the_real_env(
    monkeypatch, tmp_path
) -> None:
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        return subprocess.CompletedProcess(cmd, 0, stdout=_stdout(_STREAM), stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "opencode")
    patch_cli_calls(monkeypatch, fake_run)

    result = OpenCodeHarness().run_prompt("Grade this", model="a/b", cwd=str(tmp_path))

    cmd, kwargs = calls[-1]
    assert "--auto" not in cmd
    assert cmd[cmd.index("--model") + 1] == "a/b"
    assert kwargs["input"] == "Grade this"
    assert kwargs["env"]["HOME"] == str(Path.home())
    assert kwargs["env"]["OPENCODE_DISABLE_AUTOUPDATE"] == "1"
    assert result.text == "hello caliper"


def test_an_xdg_home_that_is_not_a_directory_stops_the_run(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "missing"))

    with pytest.raises(HarnessConfigurationError, match="XDG_CONFIG_HOME"):
        OpenCodeHarness()._ensure_ready(run_context(isolated_home=str(tmp_path)))


# --- planted history ---------------------------------------------------------


def test_a_planted_history_is_imported_then_resumed(monkeypatch, tmp_path) -> None:
    history = [PlantedTurn(user="hi"), PlantedTurn(assistant="hello")]

    calls, _ = _spawned(
        monkeypatch, tmp_path, prompt="Finish it.", history=history, model="local/test"
    )

    (imported, how), (resumed, _) = [
        call for call in calls if call[0][1:] != ["--version"]
    ]
    assert imported[1] == "import"
    session = json.loads(Path(imported[2]).read_text())
    assert resumed[resumed.index("--session") + 1] == session["info"]["id"]
    # Imported into the attempt's own database, never the operator's.
    assert how["env"]["HOME"] == str(tmp_path / "home")


def test_a_failed_import_stops_the_run(monkeypatch, tmp_path) -> None:
    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return subprocess.CompletedProcess(cmd, 0, stdout="1.19.5\n", stderr="")
        if cmd[1] == "import":
            return subprocess.CompletedProcess(
                cmd, 1, stdout="", stderr="\x1b[91mError: \x1b[0mMissing key"
            )
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "opencode")
    patch_cli_calls(monkeypatch, fake_run)
    (tmp_path / "work").mkdir()

    with pytest.raises(HarnessConfigurationError) as raised:
        OpenCodeHarness().run(
            run_context(
                isolated_home=str(tmp_path / "home"),
                workdir=str(tmp_path / "work"),
                history=[PlantedTurn(user="hi")],
                model="local/test",
            )
        )

    assert "Error: Missing key" in str(raised.value)


def test_no_history_imports_nothing(monkeypatch, tmp_path) -> None:
    calls, _ = _spawned(monkeypatch, tmp_path)

    assert not any(cmd[1] == "import" for cmd, _ in calls)
    assert "--session" not in calls[-1][0]


def test_a_planted_session_is_one_export_document(monkeypatch, tmp_path) -> None:
    history = [
        PlantedTurn(user="What's in vault.txt?"),
        PlantedTurn(
            assistant="Reading it.",
            shell=[PlantedShellCall(run="cat vault.txt", output="PURPLE-OTTER-42")],
        ),
    ]
    calls, _ = _spawned(monkeypatch, tmp_path, history=history, model="local/test")
    imported = next(cmd for cmd, _ in calls if cmd[1:2] == ["import"])

    session = json.loads(Path(imported[2]).read_text())

    info = session["info"]
    # opencode's provider refused a session that named no version (1.19.5).
    assert info["version"] == "1.19.5"
    assert info["directory"] == str((tmp_path / "work").resolve())
    user, assistant = session["messages"]
    assert user["info"]["role"] == "user"
    assert assistant["info"]["parentID"] == user["info"]["id"]
    # Message ids ascend, so the attempt's own turns sort after the planted ones.
    assert user["info"]["id"] < assistant["info"]["id"]
    assert info["id"].startswith("ses_")
    text, tool = assistant["parts"]
    assert text == {**text, "type": "text", "text": "Reading it."}
    assert tool["tool"] == "bash"
    assert tool["state"]["input"]["command"] == "cat vault.txt"
    assert tool["state"]["output"] == "PURPLE-OTTER-42"
    assert {part["messageID"] for part in assistant["parts"]} == {
        assistant["info"]["id"]
    }


def _write_opencode_db(db_path: Path, rows: list[tuple[str, int, dict]]) -> None:
    import sqlite3

    db_path.parent.mkdir(parents=True, exist_ok=True)
    with sqlite3.connect(db_path) as con:
        con.execute(
            "CREATE TABLE IF NOT EXISTS message (id text, session_id text, "
            "time_created integer, time_updated integer, data text)"
        )
        for i, (sid, ts, info) in enumerate(rows):
            con.execute(
                "INSERT INTO message VALUES (?, ?, ?, ?, ?)",
                (f"m{i}", sid, ts, ts, json.dumps(info)),
            )
    con.close()


@pytest.mark.parametrize(
    ("provider", "model", "expected"),
    [
        ("openai", "gpt-5.6-terra-fast", "openai/gpt-5.6-terra-fast"),
        (
            "openrouter",
            "anthropic/claude-sonnet-4-6",
            "openrouter/anthropic/claude-sonnet-4-6",
        ),
        ("openai", "openai/gpt-5.6-terra-fast", "openai/gpt-5.6-terra-fast"),
        (None, "gpt-5.6-terra-fast", "gpt-5.6-terra-fast"),
        ("", "gpt-5.6-terra-fast", "gpt-5.6-terra-fast"),
        ("openai", "", None),
        ("openai", None, None),
        ("openai", 123, None),
    ],
)
def test_opencode_extracts_resolved_model_without_reporting_db_variant(
    tmp_path, provider, model, expected
) -> None:
    iso = tmp_path / "home"
    msg: dict = {"role": "assistant", "variant": "low"}
    if provider is not None:
        msg["providerID"] = provider
    if model is not None:
        msg["modelID"] = model
    _write_opencode_db(
        iso / ".local" / "share" / "opencode" / "opencode.db",
        [("ses_1", 1, {"role": "user"}), ("ses_1", 2, msg)],
    )
    proc = ProcessResult(
        stdout=_stdout(
            [{"type": "text", "sessionID": "ses_1", "part": {"text": "OK"}}]
        ),
        stderr="",
        returncode=0,
        timed_out=False,
    )

    report = OpenCodeHarness()._read(proc, run_context(isolated_home=str(iso)))

    assert report.resolved_model == expected
    assert report.resolved_effort is None


def test_opencode_db_skips_planted_and_non_assistant_rows(tmp_path) -> None:
    iso = tmp_path / "home"
    db = iso / ".local" / "share" / "opencode" / "opencode.db"
    _write_opencode_db(
        db,
        [
            (
                "ses_1",
                1,
                {"role": "assistant", "providerID": "caliper", "modelID": "planted"},
            ),
            (
                "ses_1",
                2,
                {"role": "user", "providerID": "wrong", "modelID": "user-model"},
            ),
        ],
    )
    ctx = run_context(isolated_home=str(iso))
    proc = ProcessResult(stdout="", stderr="", returncode=0, timed_out=False)

    assert OpenCodeHarness()._read(proc, ctx).resolved_model is None

    _write_opencode_db(
        db,
        [
            (
                "ses_1",
                3,
                {"role": "assistant", "providerID": "openai", "modelID": "gpt-6"},
            )
        ],
    )
    assert OpenCodeHarness()._read(proc, ctx).resolved_model == "openai/gpt-6"


def test_opencode_db_filters_by_session_id_for_attempts_and_judge(
    monkeypatch, tmp_path
) -> None:
    data = tmp_path / "xdg-data"
    user_db = data / "opencode" / "opencode.db"
    _write_opencode_db(
        user_db,
        [
            (
                "ses_judge",
                10,
                {
                    "role": "assistant",
                    "providerID": "openai",
                    "modelID": "gpt-5.6-terra-fast",
                },
            ),
            (
                "ses_other_newer",
                99,
                {
                    "role": "assistant",
                    "providerID": "anthropic",
                    "modelID": "other-session-model",
                },
            ),
        ],
    )
    monkeypatch.setenv("XDG_DATA_HOME", str(data))
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "opencode")

    # With sessionID on stdout, the judge reads only its own session from user DB.
    stream_with_sid = _stdout(
        [{"type": "text", "sessionID": "ses_judge", "part": {"text": "OK"}}]
    )
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kw: subprocess.CompletedProcess(
            cmd, 0, stdout=stream_with_sid, stderr=""
        ),
    )
    judge_res = OpenCodeHarness().run_prompt("Grade", cwd=str(tmp_path))
    assert judge_res.resolved_model == "openai/gpt-5.6-terra-fast"

    # Without sessionID on stdout, the judge never reads unrelated sessions.
    stream_no_sid = _stdout([{"type": "text", "part": {"text": "OK"}}])
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kw: subprocess.CompletedProcess(
            cmd, 0, stdout=stream_no_sid, stderr=""
        ),
    )
    no_sid_res = OpenCodeHarness().run_prompt("Grade", cwd=str(tmp_path))
    assert no_sid_res.resolved_model is None

    # On an isolated attempt, a stdout sessionID filters out newer child sessions.
    iso = tmp_path / "attempt-home"
    _write_opencode_db(
        iso / ".local" / "share" / "opencode" / "opencode.db",
        [
            (
                "ses_main",
                10,
                {
                    "role": "assistant",
                    "providerID": "openai",
                    "modelID": "gpt-6.1-terra",
                    "variant": "high",
                },
            ),
            (
                "ses_subagent",
                20,
                {
                    "role": "assistant",
                    "providerID": "openai",
                    "modelID": "small-helper",
                    "variant": "low",
                },
            ),
        ],
    )
    proc = ProcessResult(
        stdout=_stdout(
            [{"type": "text", "sessionID": "ses_main", "part": {"text": "OK"}}]
        ),
        stderr="",
        returncode=0,
        timed_out=False,
    )
    report = OpenCodeHarness()._read(proc, run_context(isolated_home=str(iso)))
    assert report.resolved_model == "openai/gpt-6.1-terra"
    assert report.resolved_effort is None


def test_opencode_records_named_effort_not_reported_even_when_db_echoes_variant(
    monkeypatch, tmp_path
) -> None:
    import sqlite3

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return subprocess.CompletedProcess(cmd, 0, stdout="1.19.5\n", stderr="")
        data = tmp_path / "home" / ".local" / "share" / "opencode"
        data.mkdir(parents=True, exist_ok=True)
        with sqlite3.connect(data / "opencode.db") as db:
            db.execute(
                "CREATE TABLE IF NOT EXISTS message (id text, session_id text,"
                " time_created integer, time_updated integer, data text)"
            )
            db.execute(
                "INSERT INTO message VALUES ('m1', 's', 1, 1, ?)",
                (json.dumps({"role": "assistant", "variant": "low"}),),
            )
        db.close()
        return subprocess.CompletedProcess(cmd, 0, stdout=_stdout(_STREAM), stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "opencode")
    patch_cli_calls(monkeypatch, fake_run)
    (tmp_path / "work").mkdir(exist_ok=True)
    ctx = run_context(
        isolated_home=str(tmp_path / "home"),
        workdir=str(tmp_path / "work"),
    )

    with_effort = OpenCodeHarness(effort="low").run(ctx)
    assert (with_effort.effort, with_effort.effort_source) == ("low", "named")

    without_effort = OpenCodeHarness().run(ctx)
    assert (without_effort.effort, without_effort.effort_source) == (None, None)


# --- tool time ---------------------------------------------------------------


def _tool_event(
    tool: str,
    *,
    start_ms: object,
    end_ms: object,
    part_id: str | None = None,
    call_id: str | None = None,
    status: str = "completed",
    output: str | None = "ok",
    error: str | None = None,
    compacted: int | None = None,
    timestamp: int | None = 1_760_000_000_000,
) -> dict:
    time_obj: dict[str, object] = {}
    if start_ms is not None:
        time_obj["start"] = start_ms
    if end_ms is not None:
        time_obj["end"] = end_ms
    if compacted is not None:
        time_obj["compacted"] = compacted
    state: dict[str, object] = {"status": status, "input": {}, "time": time_obj}
    if output is not None:
        state["output"] = output
    if error is not None:
        state["error"] = error
    part: dict[str, object] = {"type": "tool", "tool": tool, "state": state}
    if part_id is not None:
        part["id"] = part_id
    if call_id is not None:
        part["callID"] = call_id
    ev: dict[str, object] = {"type": "tool_use", "part": part}
    if timestamp is not None:
        ev["timestamp"] = timestamp
    return ev


def test_opencode_extracts_sequential_and_parallel_native_tool_time(
    monkeypatch, tmp_path
) -> None:
    base_ms = 1_760_000_000_000
    seq_events = [
        _tool_event("read", part_id="prt_1", start_ms=base_ms, end_ms=base_ms + 1250),
        _tool_event(
            "bash", part_id="prt_2", start_ms=base_ms + 3000, end_ms=base_ms + 3750
        ),
        {"type": "text", "timestamp": base_ms + 4000, "part": {"text": "done"}},
    ]
    _, seq_res = _spawned(monkeypatch, tmp_path, stdout=_stdout(seq_events))
    seq_turns = [t for t in seq_res.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in seq_turns] == [
        pytest.approx(1.25),
        pytest.approx(0.75),
    ]
    assert seq_res.tool_seconds == pytest.approx(2.0)

    # Overlapping tool spans union on wall clock rather than double-counting.
    par_events = [
        _tool_event("bash", part_id="prt_a", start_ms=base_ms, end_ms=base_ms + 2000),
        _tool_event(
            "read", part_id="prt_b", start_ms=base_ms + 1000, end_ms=base_ms + 3500
        ),
        {"type": "text", "timestamp": base_ms + 4000, "part": {"text": "done"}},
    ]
    _, par_res = _spawned(monkeypatch, tmp_path, stdout=_stdout(par_events))
    par_turns = [t for t in par_res.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in par_turns] == [
        pytest.approx(2.0),
        pytest.approx(2.5),
    ]
    assert par_res.tool_seconds == pytest.approx(3.5)


def test_opencode_times_errored_tool_calls_and_zero_duration_tools(
    monkeypatch, tmp_path
) -> None:
    base_ms = 1_760_000_000_000
    events = [
        _tool_event(
            "bash",
            part_id="prt_err",
            start_ms=base_ms,
            end_ms=base_ms + 850,
            status="error",
            output=None,
            error="exit code 1",
        ),
        {"type": "text", "timestamp": base_ms + 1000, "part": {"text": "failed"}},
    ]
    _, res = _spawned(monkeypatch, tmp_path, stdout=_stdout(events))
    tool_use, tool_result = res.transcript[0], res.transcript[1]
    assert tool_use.tool_name == "bash"
    assert tool_use.duration_seconds == pytest.approx(0.85)
    assert tool_result.tool_output == "exit code 1"
    assert res.tool_seconds == pytest.approx(0.85)

    # A 0ms timed tool records 0.0 rather than None.
    zero_events = [
        _tool_event("read", start_ms=base_ms, end_ms=base_ms),
    ]
    _, zero_res = _spawned(monkeypatch, tmp_path, stdout=_stdout(zero_events))
    assert zero_res.transcript[0].duration_seconds == 0.0
    assert zero_res.tool_seconds == 0.0


def test_opencode_dedupes_compaction_pruned_tool_parts(monkeypatch, tmp_path) -> None:
    base_ms = 1_760_000_000_000
    events = [
        _tool_event(
            "bash",
            part_id="prt_1",
            call_id="call_1",
            start_ms=base_ms,
            end_ms=base_ms + 1500,
        ),
        # SessionCompaction.prune re-emits the same part with state.time.compacted.
        _tool_event(
            "bash",
            part_id="prt_1",
            call_id="call_1",
            start_ms=base_ms + 5000,
            end_ms=base_ms + 7000,
            compacted=base_ms + 9000,
        ),
        # Also verify callID fallback when part.id is absent.
        _tool_event(
            "read",
            call_id="call_2",
            start_ms=base_ms + 10000,
            end_ms=base_ms + 10500,
        ),
        _tool_event(
            "read",
            call_id="call_2",
            start_ms=base_ms + 12000,
            end_ms=base_ms + 13000,
            compacted=base_ms + 14000,
        ),
        {"type": "text", "timestamp": base_ms + 15000, "part": {"text": "done"}},
    ]

    _, res = _spawned(monkeypatch, tmp_path, stdout=_stdout(events))

    # Compacted re-emissions must be skipped before emitting duplicate turns.
    tool_uses = [t for t in res.transcript if t.role == "tool_use"]
    tool_results = [t for t in res.transcript if t.role == "tool_result"]
    assert [t.tool_name for t in tool_uses] == ["bash", "read"]
    assert [t.duration_seconds for t in tool_uses] == [
        pytest.approx(1.5),
        pytest.approx(0.5),
    ]
    assert len(tool_results) == 2
    assert res.tool_seconds == pytest.approx(2.0)

    # Duplicate part.id without compacted or without timing is still deduplicated;
    # separate non-compacted events without part.id keep both turns.
    extra_events = [
        _tool_event("read", part_id="prt_untimed", start_ms=None, end_ms=None),
        _tool_event(
            "read",
            part_id="prt_untimed",
            start_ms=None,
            end_ms=None,
            compacted=base_ms + 20000,
        ),
        _tool_event("bash", call_id="shared", start_ms=base_ms, end_ms=base_ms + 500),
        _tool_event(
            "bash",
            call_id="shared",
            start_ms=base_ms + 1000,
            end_ms=base_ms + 1500,
        ),
    ]
    _, extra_res = _spawned(monkeypatch, tmp_path, stdout=_stdout(extra_events))
    extra_uses = [t for t in extra_res.transcript if t.role == "tool_use"]
    assert [t.tool_name for t in extra_uses] == ["read", "bash", "bash"]
    assert extra_res.tool_seconds == pytest.approx(1.0)


def test_opencode_distinguishes_zero_tool_runs_from_untimed_streams(
    monkeypatch, tmp_path
) -> None:
    # Real zero-tool stream with event timestamps reports 0.0.
    timed_zero = [
        {"type": "step_start", "timestamp": 1_760_000_000_000, "part": {}},
        {
            "type": "text",
            "timestamp": 1_760_000_000_500,
            "part": {"type": "text", "text": "No tools needed."},
        },
    ]
    _, zero_res = _spawned(monkeypatch, tmp_path, stdout=_stdout(timed_zero))
    assert zero_res.tool_seconds == 0.0

    # Live subprocess (stdout_lines populated) without event timestamps also reports 0.0.
    live_line = json.dumps({"type": "text", "part": {"type": "text", "text": "Hi"}})
    live_proc = ProcessResult(
        stdout=live_line,
        stderr="",
        returncode=0,
        timed_out=False,
        stdout_lines=[(1.0, live_line)],
    )
    assert OpenCodeHarness()._read(live_proc).tool_seconds == 0.0

    # Untimed synthetic stream omitting state.time stays None.
    _, untimed_tool = _spawned(monkeypatch, tmp_path, stdout=_stdout(_STREAM))
    assert untimed_tool.tool_seconds is None
    assert untimed_tool.transcript[0].duration_seconds is None

    # Untimed text-only synthetic stream (no timestamp, no stdout_lines) stays None.
    bare_text = [{"type": "text", "part": {"type": "text", "text": "OK"}}]
    _, bare_res = _spawned(monkeypatch, tmp_path, stdout=_stdout(bare_text))
    assert bare_res.tool_seconds is None

    # Error-only stream with timestamp but no transcript stays None.
    err_only = [
        {
            "type": "error",
            "timestamp": 1_760_000_000_000,
            "error": {
                "name": "APIError",
                "data": {"message": "boom", "statusCode": 500},
            },
        }
    ]
    err_proc = ProcessResult(_stdout(err_only), "", 1, False)
    assert OpenCodeHarness()._read(err_proc).tool_seconds is None

    # Malformed timestamps (bool / inverted / missing) stay None rather than 0.0.
    bad_tools = [
        _tool_event("read", start_ms=True, end_ms=2000),
        _tool_event("read", start_ms=3000, end_ms=2000),
        _tool_event("read", start_ms=1000, end_ms=None),
    ]
    _, bad_res = _spawned(monkeypatch, tmp_path, stdout=_stdout(bad_tools))
    assert bad_res.tool_seconds is None
    assert all(
        t.duration_seconds is None for t in bad_res.transcript if t.role == "tool_use"
    )

    # Salvaged raw stdout on a live subprocess must stay None, not 0.0.
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "opencode")
    monkeypatch.setattr(
        OpenCodeHarness,
        "_execute",
        lambda self, *a, **kw: ProcessResult(
            stdout="plain unparsed text",
            stderr="",
            returncode=0,
            timed_out=False,
            stdout_lines=[(1.0, "plain unparsed text")],
        ),
    )
    salvaged_res = OpenCodeHarness().run(
        run_context(
            isolated_home=str(tmp_path / "salvage-home"),
            workdir=str(tmp_path),
        )
    )
    assert salvaged_res.salvaged is True
    assert salvaged_res.tool_seconds is None
