"""Registered CLI agent backends and facts needed outside their harnesses (docs/adr/0020)."""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class Backend:
    name: str
    harness: str
    mcp_tool_separator: str = "__"
    effort_levels: frozenset[str] | None = None


# ``harness`` loads lazily behind caliper.harness (TID251, docs/adr/0045).
_BASE = frozenset({"low", "medium", "high", "xhigh", "max"})
BACKENDS: dict[str, Backend] = {
    name: Backend(name, f"caliper.harness.{harness}", sep, levels)
    for name, harness, sep, levels in (
        ("claude-code", "claude_code:ClaudeCodeHarness", "__", _BASE),
        ("codex", "codex:CodexHarness", "__", None),
        ("hermes", "hermes:HermesHarness", "__", _BASE | {"none", "minimal", "ultra"}),
        ("pi", "pi:PiHarness", "__", _BASE | {"off", "minimal"}),
        ("antigravity", "antigravity:AntigravityHarness", "_", _BASE),
        ("opencode", "opencode:OpenCodeHarness", "__", _BASE | {"none", "minimal"}),
    )
}
VALID_BACKENDS: frozenset[str] = frozenset(BACKENDS)
EFFORT_WORDS: frozenset[str] = _BASE | {"none", "minimal", "ultra", "off"}
DEFAULT_BACKEND: str = "claude-code"  # Runtime default (docs/adr/0004, docs/adr/0034).
_ALIASES = {"claude": "claude-code", "claude_code": "claude-code", "agy": "antigravity"}


def normalize_backend(value: str) -> str:
    return _ALIASES.get(value, value)


def mcp_tool_separator(backend: str) -> str:
    entry = BACKENDS.get(normalize_backend(backend))
    return entry.mcp_tool_separator if entry else "__"


def mcp_tool_name(backend: str, server: str, tool: str) -> str:
    sep = mcp_tool_separator(backend)
    return f"mcp{sep}{server}{sep}{tool}"


def mcp_server_of(tool_name: str, servers: list[str], backend: str) -> str | None:
    sep = mcp_tool_separator(backend)
    matches = [srv for srv in servers if tool_name.startswith(f"mcp{sep}{srv}{sep}")]
    return max(matches, key=len, default=None)
