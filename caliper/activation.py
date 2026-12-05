"""Observe which skills an agent activated in a transcript (docs/adr/0014)."""

from __future__ import annotations

import re

from caliper.harness.base import ConversationTurn

_Names = list[str] | None


def _path_pattern(suffix: str) -> re.Pattern[str]:
    body = r"[/\\]".join(re.escape(part) for part in suffix.strip("/").split("/"))
    return re.compile(r"(?:^|[/\\\s\"'])" + body + r"(?!\.?[\w/\\-])")


def _skill_patterns(names: list[str]) -> dict[str, re.Pattern[str]]:
    return {name: _path_pattern(f"{name}/SKILL.md") for name in names}


def _strings(obj: object, depth: int = 0) -> list[str]:
    if depth > 5 or not isinstance(obj, (str, dict, list)):
        return []
    if isinstance(obj, str):
        return [obj]
    items = obj.values() if isinstance(obj, dict) else obj
    return [text for item in items for text in _strings(item, depth + 1)]


class ActivationDetector:
    def __init__(self, names: list[str], tool_names: frozenset[str]) -> None:
        self._tool_names = tool_names
        self._patterns = _skill_patterns(names)

    def detect(
        self,
        transcript: list[ConversationTurn],
        *,
        additional_names: _Names = None,
        additional_paths: dict[str, str] | None = None,
    ) -> _Names:
        patterns = {**self._patterns, **_skill_patterns(additional_names or [])}
        return self._scan(transcript, patterns, additional_paths) if patterns else None

    def detect_builtin(
        self,
        transcript: list[ConversationTurn],
        names: _Names,
        *,
        plugin_paths: dict[str, str] | None = None,
    ) -> _Names:
        if names is None:
            return None
        return self._scan(transcript, _skill_patterns(names), plugin_paths, False)

    def _scan(
        self,
        transcript: list[ConversationTurn],
        patterns: dict[str, re.Pattern[str]],
        paths: dict[str, str] | None = None,
        record_extra: bool = True,
    ) -> list[str]:
        extra = {name: _path_pattern(path) for name, path in (paths or {}).items()}
        found: set[str] = set()
        for turn in transcript:
            if not (data := turn.tool_input):
                continue
            if turn.tool_name in self._tool_names:
                for key in ("skill", "name", "skill_name"):
                    if isinstance(val := data.get(key), str) and val:
                        found.update([val] if val in patterns else ())
                        break
            for value in _strings(data):
                # Strip plugin paths first so same-basename skills are not credited.
                for name, pat in extra.items():
                    value, hits = pat.subn("", value)
                    if hits and record_extra:
                        found.add(name)
                found |= {name for name, pat in patterns.items() if pat.search(value)}
        return sorted(found)


def check_activation(observed: _Names, expected: _Names) -> bool | None:
    if expected is None or observed is None:
        return None
    return set(observed) == set(expected)
