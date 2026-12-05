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

_PATH_KEYS = {"path", "paths", "file", "file_path", "filename", "command", "cmd"}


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
        inputs = (turn.tool_input for turn in transcript if turn.tool_input)
        paths = (path for data in inputs for path in _paths_in(data))
        pats = self._compiled
        return [path for path in paths if any(pat.search(path) for pat in pats)]

    def permits_install(self, rel_posix: str) -> bool:
        alts = (rel_posix, f"./{rel_posix}")
        return not any(pat.search(alt) for pat in self._declared_pats for alt in alts)

    @cached_property
    def _declared_pats(self) -> list[re.Pattern[str]]:
        return [re.compile(pattern) for pattern in self.declared]

    @cached_property
    def _compiled(self) -> list[re.Pattern[str]]:
        # Matches any saved results dir across discovered roots (docs/adr/0022).
        c_dir, r_dir = re.escape(CALIPER_DIR), re.escape(RESULTS_DIR)
        saved = rf"(?<![\w.-]){c_dir}[/\\]{r_dir}[/\\]"
        auto = [re.compile(re.escape(path)) for path in self.auto]
        return [*self._declared_pats, *auto, re.compile(saved)]


def _paths_in(obj: object, depth: int = 0, path_key: bool = False) -> list[str]:
    if depth > 5 or not isinstance(obj, (str, dict, list)):
        return []
    if isinstance(obj, str):
        return [obj] if (path_key or "/" in obj or "." in obj) else []
    if isinstance(obj, dict):
        pairs = [(val, str(key).lower() in _PATH_KEYS) for key, val in obj.items()]
    else:
        pairs = [(item, path_key) for item in obj]
    return [path for val, flag in pairs for path in _paths_in(val, depth + 1, flag)]
