"""Forbidden-file rules for cheat detection and install filtering (docs/CONTEXT.md → Sandbox)."""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from functools import cached_property
from pathlib import Path
from typing import TYPE_CHECKING, Protocol

if TYPE_CHECKING:  # Avoid runtime cycle: harness.base -> skills -> sandbox.
    from caliper.harness.base import ConversationTurn
    from caliper.schema.spec import EvalSpec

from caliper.runstore import CALIPER_DIR, RESULTS_DIR

_MAX_DEPTH = 5
_PATH_KEYS = frozenset(
    {"path", "paths", "file", "file_path", "filename", "command", "cmd"}
)
# Matches any saved results dir across discovered roots (docs/adr/0022).
SAVED_RESULTS = (
    rf"(?<![\w.-]){re.escape(CALIPER_DIR)}[/\\]{re.escape(RESULTS_DIR)}[/\\]"
)


class Sandbox(Protocol):
    def violations(self, transcript: list[ConversationTurn]) -> list[str]: ...


@dataclass(frozen=True)
class SpecSandbox:
    declared: list[str] = field(default_factory=list)
    auto: list[str] = field(default_factory=list)

    @classmethod
    def from_spec(cls, spec: EvalSpec, spec_path: Path) -> SpecSandbox:
        return cls(list(spec.sandbox.forbidden_files), [str(spec_path.resolve())])

    def violations(self, transcript: list[ConversationTurn]) -> list[str]:
        patterns = self._compiled
        return [
            value
            for turn in transcript
            if turn.tool_input
            for value in _paths_in(turn.tool_input)
            if any(pat.search(value) for pat in patterns)
        ]

    def permits_install(self, rel_posix: str) -> bool:
        return not any(
            pat.search(rel_posix) or pat.search("./" + rel_posix)
            for pat in self._declared_compiled
        )

    @cached_property
    def _declared_compiled(self) -> list[re.Pattern[str]]:
        return [re.compile(pattern) for pattern in self.declared]

    @cached_property
    def _compiled(self) -> list[re.Pattern[str]]:
        return [
            *self._declared_compiled,
            *(re.compile(re.escape(path)) for path in self.auto),
            re.compile(SAVED_RESULTS),
        ]


def _paths_in(
    obj: object, depth: int = 0, *, under_path_key: bool = False
) -> list[str]:
    if depth > _MAX_DEPTH:
        return []
    if isinstance(obj, str):
        return [obj] if (under_path_key or "/" in obj or "." in obj) else []
    pairs = (
        [(val, str(key).lower() in _PATH_KEYS) for key, val in obj.items()]
        if isinstance(obj, dict)
        else [(item, under_path_key) for item in obj]
        if isinstance(obj, list)
        else []
    )
    return [
        path
        for val, flagged in pairs
        for path in _paths_in(val, depth + 1, under_path_key=flagged)
    ]
