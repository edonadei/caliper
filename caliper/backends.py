"""Registered CLI agent backends and facts needed outside their harnesses (docs/adr/0020)."""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class Backend:
    name: str
    # ``module:Class`` string loaded lazily behind caliper.harness (TID251).
    harness: str
    mcp_tool_separator: str = "__"
    # Accepted ``@effort`` words; ``None`` delegates validation to the CLI (docs/adr/0045).
    effort_levels: frozenset[str] | None = None


_LOW_TO_MAX = frozenset({"low", "medium", "high", "xhigh", "max"})
_CODEX_LEVELS = frozenset({"none", "minimal", "low", "medium", "high", "xhigh"})
_SPECS: tuple[tuple[str, str, str, frozenset[str] | None], ...] = (
    ("claude-code", "claude_code:ClaudeCodeHarness", "__", _LOW_TO_MAX),
    ("codex", "codex:CodexHarness", "__", None),
    ("hermes", "hermes:HermesHarness", "_", _LOW_TO_MAX | {"none", "minimal", "ultra"}),
    ("pi", "pi:PiHarness", "__", _LOW_TO_MAX | {"off", "minimal"}),
    ("antigravity", "antigravity:AntigravityHarness", "_", _LOW_TO_MAX),
    ("opencode", "opencode:OpenCodeHarness", "__", None),
)

BACKENDS: dict[str, Backend] = {
    name: Backend(name, f"caliper.harness.{harness}", sep, levels)
    for name, harness, sep, levels in _SPECS
}
VALID_BACKENDS: frozenset[str] = frozenset(BACKENDS)
EFFORT_WORDS: frozenset[str] = frozenset().union(
    _CODEX_LEVELS,
    *(backend.effort_levels for backend in BACKENDS.values() if backend.effort_levels),
)
# Runtime default engine axis (docs/adr/0004, docs/adr/0034).
DEFAULT_BACKEND: str = "claude-code"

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
    matches = [
        srv for srv in servers if tool_name.startswith(mcp_tool_name(backend, srv, ""))
    ]
    return max(matches, key=len) if matches else None
