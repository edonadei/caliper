"""One place spells an MCP tool name and reads the server back out of it."""

from __future__ import annotations

import pytest

from caliper.backends import mcp_server_of, mcp_tool_name, mcp_tool_separator


@pytest.mark.parametrize(
    ("backend", "expected"),
    [
        ("claude-code", "mcp__mail__read"),
        ("codex", "mcp__mail__read"),
        ("hermes", "mcp__mail__read"),
        ("pi", "mcp__mail__read"),
        ("antigravity", "mcp_mail_read"),
        ("opencode", "mcp__mail__read"),
    ],
)
def test_a_spelled_name_reads_back_to_its_server(backend, expected) -> None:
    name = mcp_tool_name(backend, "mail", "read")

    assert name == expected
    assert mcp_server_of(name, ["mail", "other"], backend) == "mail"


def test_hermes_double_underscore_separator_disambiguates_underscored_servers() -> None:
    assert mcp_tool_separator("hermes") == "__"
    assert mcp_server_of("mcp__echo__secret_word", ["echo"], "hermes") == "echo"
    assert (
        mcp_server_of("mcp__mail__archive_read", ["mail", "mail_archive"], "hermes")
        == "mail"
    )
    assert (
        mcp_server_of("mcp__mail_archive__read", ["mail", "mail_archive"], "hermes")
        == "mail_archive"
    )
    assert mcp_server_of("mcp__my_srv__list_items", ["my_srv"], "hermes") == "my_srv"
