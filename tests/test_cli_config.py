"""The CLI config file each backend rewrites, tested through one interface."""

from __future__ import annotations

import os
import stat
import sys

import pytest

from caliper.harness.antigravity import AGY_MCP_CONFIG
from caliper.harness.base import HarnessConfigurationError
from caliper.harness.codex import CODEX_CONFIG
from caliper.harness.hermes import HERMES_CONFIG
from caliper.harness.mcp import resolve_servers
from caliper.harness.opencode import OPENCODE_CONFIG
from caliper.harness.pi import PI_CONFIG
from caliper.schema.spec import McpServer
from tests.conftest import run_context

# Each backend's config, with a connection key it keeps and an ambient key it
# drops when isolated.
CONFIGS = [
    pytest.param(
        CODEX_CONFIG, "codex", "model_provider", "approval_policy", id="codex"
    ),
    pytest.param(HERMES_CONFIG, "hermes", "provider", "personality", id="hermes"),
    pytest.param(OPENCODE_CONFIG, "opencode", "model", "instructions", id="opencode"),
]


def _user_config(home, config, connection, ambient):
    path = home / config.path
    path.parent.mkdir(parents=True)
    path.write_text(
        config.codec.dumps(
            {
                connection: "kept",
                ambient: "leaked",
                config.servers_key: {"personal": {"command": "mine"}},
            }
        )
    )


def _write(config, backend, tmp_path, **ctx):
    """Write the attempt's copy from the operator's at ``home``; its config home."""
    attempt = tmp_path / "iso" / "config-home"
    context = run_context(isolated_home=str(tmp_path / "iso"), **ctx)
    real = tmp_path / "home" / config.path
    config.write(context, attempt, backend=backend, real=real)
    return attempt


@pytest.mark.parametrize(("config", "backend", "connection", "ambient"), CONFIGS)
def test_isolated_keeps_only_connection_keys_and_declared_servers(
    tmp_path, config, backend, connection, ambient
) -> None:
    _user_config(tmp_path / "home", config, connection, ambient)

    attempt = _write(
        config, backend, tmp_path, mcp_servers={"echo": McpServer(command="echo")}
    )

    written = config.read(attempt)
    assert written[connection] == "kept"
    assert ambient not in written
    assert config.servers(attempt) == {"echo"}
    if os.name == "posix":
        mode = (attempt / config.path).stat().st_mode
        assert stat.S_IMODE(mode) == 0o600


@pytest.mark.parametrize(("config", "backend", "connection", "ambient"), CONFIGS)
def test_user_customizations_merge_servers_and_the_spec_wins(
    tmp_path, config, backend, connection, ambient
) -> None:
    _user_config(tmp_path / "home", config, connection, ambient)

    attempt = _write(
        config,
        backend,
        tmp_path,
        mcp_servers={"personal": McpServer(command="declared")},
        spec_mcp_names=frozenset({"personal"}),
        user_customizations=True,
    )

    written = config.read(attempt)
    assert written[ambient] == "leaked"
    expected = config.entry(
        resolve_servers({"personal": McpServer(command="declared")})["personal"]
    )
    assert written[config.servers_key]["personal"] == expected


@pytest.mark.parametrize(("config", "backend", "connection", "ambient"), CONFIGS)
def test_nothing_is_written_without_a_config_or_a_server(
    monkeypatch, tmp_path, config, backend, connection, ambient
) -> None:
    # Pinned settings are written regardless: hermes pins some on Windows.
    monkeypatch.setattr(sys, "platform", "linux")

    attempt = _write(config, backend, tmp_path, mcp_servers=None)

    assert not (attempt / config.path).exists()
    assert config.servers(attempt) == set()


@pytest.mark.parametrize(("config", "backend", "connection", "ambient"), CONFIGS)
def test_a_config_the_cli_cannot_parse_is_refused(
    tmp_path, config, backend, connection, ambient
) -> None:
    path = tmp_path / "home" / config.path
    path.parent.mkdir(parents=True)
    path.write_text("[unclosed\n  - : {")

    with pytest.raises(
        HarnessConfigurationError, match=f"not valid {config.codec.name}"
    ):
        _write(config, backend, tmp_path)


@pytest.mark.parametrize(("config", "backend", "connection", "ambient"), CONFIGS)
def test_a_utf8_config_survives_a_non_utf8_locale(
    tmp_path, config, backend, connection, ambient
) -> None:
    # Windows' default text codec is cp1252, which cannot decode most UTF-8.
    real = tmp_path / "real.cfg"
    real.write_bytes(config.codec.dumps({connection: "café → ☕"}).encode("utf-8"))
    attempt = tmp_path / "iso" / "config-home"

    config.write(
        run_context(isolated_home=str(tmp_path / "iso")),
        attempt,
        backend=backend,
        real=real,
    )

    assert config.read(attempt)[connection] == "café → ☕"


def test_antigravity_mcp_config_keeps_only_declared_servers_when_isolated(
    tmp_path,
) -> None:
    path = tmp_path / "home" / AGY_MCP_CONFIG.path
    path.parent.mkdir(parents=True)
    path.write_text('{"mcpServers": {"personal": {"command": "mine"}}}')

    attempt = _write(
        AGY_MCP_CONFIG,
        "antigravity",
        tmp_path,
        mcp_servers={"echo": McpServer(command="echo")},
    )

    assert AGY_MCP_CONFIG.servers(attempt) == {"echo"}


@pytest.mark.parametrize(
    ("config", "entries", "expected"),
    [
        pytest.param(
            CODEX_CONFIG,
            {
                "off": {"command": "echo", "enabled": False},
                "on": {"command": "echo", "enabled": True},
                "default": {"command": "echo"},
            },
            {"on", "default"},
            id="codex",
        ),
        pytest.param(
            OPENCODE_CONFIG,
            {
                "off_enabled": {
                    "type": "local",
                    "command": ["echo"],
                    "enabled": False,
                },
                "off_disabled": {
                    "type": "local",
                    "command": ["echo"],
                    "disabled": True,
                },
                "on_enabled": {"type": "local", "command": ["echo"], "enabled": True},
                "on_disabled_false": {
                    "type": "local",
                    "command": ["echo"],
                    "disabled": False,
                },
                "default": {"type": "local", "command": ["echo"]},
            },
            {"on_enabled", "on_disabled_false", "default"},
            id="opencode",
        ),
        pytest.param(
            AGY_MCP_CONFIG,
            {
                "off": {"command": "echo", "disabled": True},
                "on": {"command": "echo", "disabled": False},
                "default": {"command": "echo"},
            },
            {"on", "default"},
            id="antigravity",
        ),
        pytest.param(
            HERMES_CONFIG,
            {
                "off": {"command": "echo", "enabled": False},
                "on": {"command": "echo", "enabled": True},
                "default": {"command": "echo"},
            },
            {"on", "default"},
            id="hermes",
        ),
    ],
)
def test_servers_excludes_disabled_entries_across_backends(
    tmp_path, config, entries, expected
) -> None:
    attempt = tmp_path / "attempt"
    path = attempt / config.path
    path.parent.mkdir(parents=True)
    path.write_text(config.codec.dumps({config.servers_key: entries}))

    assert config.servers(attempt) == expected


def test_servers_checks_disabled_booleans_strictly_and_tolerates_non_mappings(
    tmp_path,
) -> None:
    attempt = tmp_path / "attempt"
    path = attempt / OPENCODE_CONFIG.path
    path.parent.mkdir(parents=True)
    path.write_text(
        OPENCODE_CONFIG.codec.dumps(
            {
                "mcp": {
                    "real_off": {"command": ["echo"], "enabled": False},
                    "real_disabled": {"command": ["echo"], "disabled": True},
                    "str_false": {"command": ["echo"], "enabled": "false"},
                    "zero_enabled": {"command": ["echo"], "enabled": 0},
                    "none_enabled": {"command": ["echo"], "enabled": None},
                    "str_true": {"command": ["echo"], "disabled": "true"},
                    "one_disabled": {"command": ["echo"], "disabled": 1},
                    "none_disabled": {"command": ["echo"], "disabled": None},
                    "null_entry": None,
                    "scalar_entry": "not-a-mapping",
                }
            }
        )
    )

    assert OPENCODE_CONFIG.servers(attempt) == {
        "str_false",
        "zero_enabled",
        "none_enabled",
        "str_true",
        "one_disabled",
        "none_disabled",
        "null_entry",
        "scalar_entry",
    }


@pytest.mark.parametrize(
    ("config", "backend", "disabled_entry"),
    [
        pytest.param(
            CODEX_CONFIG,
            "codex",
            {"command": "mine", "enabled": False},
            id="codex",
        ),
        pytest.param(
            OPENCODE_CONFIG,
            "opencode",
            {"type": "local", "command": ["mine"], "enabled": False},
            id="opencode",
        ),
        pytest.param(
            AGY_MCP_CONFIG,
            "antigravity",
            {"command": "mine", "disabled": True},
            id="antigravity",
        ),
        pytest.param(
            HERMES_CONFIG,
            "hermes",
            {"command": "mine", "enabled": False},
            id="hermes",
        ),
    ],
)
def test_declared_spec_server_overrides_disabled_user_server(
    tmp_path, config, backend, disabled_entry
) -> None:
    path = tmp_path / "home" / config.path
    path.parent.mkdir(parents=True)
    path.write_text(
        config.codec.dumps(
            {
                config.servers_key: {
                    "personal": disabled_entry,
                    "still_off": disabled_entry,
                }
            }
        )
    )

    attempt = _write(
        config,
        backend,
        tmp_path,
        mcp_servers={"personal": McpServer(command="declared")},
        spec_mcp_names=frozenset({"personal"}),
        user_customizations=True,
    )

    assert config.servers(attempt) == {"personal"}


def test_pi_config_keeps_only_connection_keys_when_isolated_and_ignores_mcp(
    tmp_path,
) -> None:
    path = tmp_path / "home" / PI_CONFIG.path
    path.parent.mkdir(parents=True)
    path.write_text(
        PI_CONFIG.codec.dumps(
            {
                "defaultProvider": "anthropic",
                "defaultModel": "claude-sonnet-4-6",
                "httpProxy": "http://proxy.internal:8080",
                "defaultThinkingLevel": "high",
                "skills": ["/tmp/personal-skill"],
                "extensions": ["/tmp/ext.ts"],
                "packages": ["npm:my-pkg"],
            }
        ),
        encoding="utf-8",
    )

    attempt = _write(
        PI_CONFIG,
        "pi",
        tmp_path,
        mcp_servers={"echo": McpServer(command="echo")},
    )

    assert PI_CONFIG.read(attempt) == {
        "defaultProvider": "anthropic",
        "defaultModel": "claude-sonnet-4-6",
        "httpProxy": "http://proxy.internal:8080",
    }
    assert PI_CONFIG.servers(attempt) == set()
    if os.name == "posix":
        mode = (attempt / PI_CONFIG.path).stat().st_mode
        assert stat.S_IMODE(mode) == 0o600


def test_pi_config_handles_missing_empty_bom_and_corrupt_files(tmp_path) -> None:
    # Missing file writes nothing.
    attempt = _write(PI_CONFIG, "pi", tmp_path)
    assert not (attempt / PI_CONFIG.path).exists()

    # Empty file writes an empty object without error.
    real = tmp_path / "home" / PI_CONFIG.path
    real.parent.mkdir(parents=True)
    real.write_text("", encoding="utf-8")
    attempt = _write(PI_CONFIG, "pi", tmp_path)
    assert PI_CONFIG.read(attempt) == {}

    # UTF-8 BOM parses cleanly.
    real.write_text(
        '\ufeff{"defaultProvider": "openai", "defaultThinkingLevel": "high"}',
        encoding="utf-8",
    )
    attempt = _write(PI_CONFIG, "pi", tmp_path)
    assert PI_CONFIG.read(attempt) == {"defaultProvider": "openai"}

    # Corrupt JSON raises HarnessConfigurationError.
    real.write_text("{not valid json", encoding="utf-8")
    with pytest.raises(HarnessConfigurationError, match="not valid JSON"):
        _write(PI_CONFIG, "pi", tmp_path)
