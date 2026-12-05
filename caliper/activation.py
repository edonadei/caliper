"""Observe which skills an agent activated in a transcript (docs/adr/0014)."""

from __future__ import annotations

import re

from caliper.harness.base import ConversationTurn

_SKILL_NAME_KEYS = ("skill", "name", "skill_name")
_MAX_DEPTH = 5


def _path_pattern(suffix: str) -> re.Pattern[str]:
    body = r"[/\\]".join(re.escape(part) for part in suffix.strip("/").split("/"))
    return re.compile(r"(?:^|[/\\\s\"'])" + body + r"(?!\.?[\w/\\-])")


def _skill_patterns(names: list[str]) -> dict[str, re.Pattern[str]]:
    return {name: _path_pattern(f"{name}/SKILL.md") for name in names}


def _strings(obj: object, depth: int = 0) -> list[str]:
    if depth > _MAX_DEPTH:
        return []
    if isinstance(obj, str):
        return [obj]
    if isinstance(obj, (dict, list)):
        items = obj.values() if isinstance(obj, dict) else obj
        return [text for item in items for text in _strings(item, depth + 1)]
    return []


class ActivationDetector:
    def __init__(self, names: list[str], tool_names: frozenset[str]) -> None:
        self._names = list(names)
        self._tool_names = tool_names
        self._patterns = _skill_patterns(names)

    def detect(
        self,
        transcript: list[ConversationTurn],
        *,
        additional_names: list[str] | None = None,
        additional_paths: dict[str, str] | None = None,
    ) -> list[str] | None:
        if additional_names:
            patterns = {**self._patterns, **_skill_patterns(additional_names)}
            return self._scan(transcript, patterns, additional_paths)
        return self._scan(transcript, self._patterns) if self._names else None

    def detect_builtin(
        self,
        transcript: list[ConversationTurn],
        names: list[str] | None,
        *,
        plugin_paths: dict[str, str] | None = None,
    ) -> list[str] | None:
        if names is None:
            return None
        patterns = _skill_patterns(names)
        found = self._scan(transcript, patterns, plugin_paths)
        return [name for name in found if name in patterns]

    def _scan(
        self,
        transcript: list[ConversationTurn],
        patterns: dict[str, re.Pattern[str]],
        extra_paths: dict[str, str] | None = None,
    ) -> list[str]:
        path_patterns = {
            name: _path_pattern(path) for name, path in (extra_paths or {}).items()
        }
        found: set[str] = set()
        for turn in transcript:
            if not turn.tool_input:
                continue
            if turn.tool_name in self._tool_names:
                for key in _SKILL_NAME_KEYS:
                    if isinstance(val := turn.tool_input.get(key), str) and val:
                        if val in patterns:
                            found.add(val)
                        break
            for value in _strings(turn.tool_input):
                # Strip plugin paths first so same-basename skills are not credited.
                for name, pat in path_patterns.items():
                    if pat.search(value):
                        found.add(name)
                        value = pat.sub("", value)
                found.update(
                    name for name, pat in patterns.items() if pat.search(value)
                )
        return sorted(found)


def check_activation(
    observed: list[str] | None, expected: list[str] | None
) -> bool | None:
    return (
        None if expected is None or observed is None else set(observed) == set(expected)
    )
