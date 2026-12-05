"""CLI refusals: the agent's CLI declining to run (docs/CONTEXT.md → CLI refusal)."""

from __future__ import annotations

import json
import re
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from enum import Enum

# Retryable transient signals (docs/adr/0019).
_THROTTLE_SIGNALS = re.compile(
    r"rate.?limit|\b429\b|overloaded|too many requests|service unavailable|\b503\b|\b529\b",
    re.IGNORECASE,
)
# Non-retryable account budget signals (includes ChatGPT ``usage_limit``).
_CAP_SIGNALS = re.compile(
    r"spending cap|quota (?:exceeded|reached)|usage[ _]limit", re.IGNORECASE
)
AUTH_MARKERS = (
    "401",
    "unauthorized",
    "not logged in",
    "please login",
    "please run /login",
    "authentication",
    "invalid api key",
    "subscription",
)


class RefusalKind(Enum):
    SPENDING_CAP = "spending_cap"
    THROTTLE = "throttle"
    CONFIG = "config"


@dataclass(frozen=True)
class CliRefusal:
    kind: RefusalKind
    message: str
    login: bool = False


@dataclass(frozen=True)
class ConfigSignal:
    markers: tuple[str, ...]
    diagnosis: str
    login: bool = False


def _strings(val: object) -> list[str]:
    if isinstance(val, str):
        return [val]
    if isinstance(val, dict):
        return [s for item in val.values() for s in _strings(item)]
    if isinstance(val, list):
        return [s for item in val for s in _strings(item)]
    return []


def _cap_line(text: str) -> str:
    lines = text.strip().splitlines()
    line = next((ln for ln in lines if _CAP_SIGNALS.search(ln)), lines[0])
    try:
        event = json.loads(line)
    except ValueError:
        return line
    return next((s for s in _strings(event) if _CAP_SIGNALS.search(s)), line)


def classify(
    cli_text: str,
    config_signals: Sequence[ConfigSignal],
    diagnose: Callable[[str], str | None] | None = None,
) -> CliRefusal | None:
    """Classify CLI-authored refusal text in priority order (docs/adr/0030)."""
    if not (text := cli_text.strip()):
        return None
    if _CAP_SIGNALS.search(text):
        return CliRefusal(RefusalKind.SPENDING_CAP, _cap_line(text))
    if _THROTTLE_SIGNALS.search(text):
        return CliRefusal(RefusalKind.THROTTLE, text[:1000])
    if diagnose and (diagnosis := diagnose(text)):
        return CliRefusal(RefusalKind.CONFIG, diagnosis)
    lowered = text.lower()
    for sig in config_signals:
        if any(m in lowered for m in sig.markers):
            diag = sig.diagnosis.replace("{text}", text[:1000])
            return CliRefusal(RefusalKind.CONFIG, diag, sig.login)
    return None
