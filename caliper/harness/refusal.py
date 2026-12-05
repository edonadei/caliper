"""CLI refusals: the agent's CLI declining to run (docs/CONTEXT.md → CLI refusal)."""

from __future__ import annotations

import json
import re
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from enum import Enum

_IC = re.IGNORECASE
_THROTTLE_SIGNALS = re.compile(
    r"rate.?limit|\b429\b|overloaded|too many requests|service unavailable|\b503\b|\b529\b",
    _IC,
)
_CAP_SIGNALS = re.compile(
    r"spending cap|quota (?:exceeded|reached)|usage[ _]limit", _IC
)
AUTH_MARKERS = (
    r"401|unauthorized|not logged in|please (?:login|run /login)"
    r"|authentication|invalid api key|subscription"
)


class RefusalKind(Enum):
    SPENDING_CAP, THROTTLE, CONFIG = "spending_cap", "throttle", "config"


@dataclass(frozen=True)
class CliRefusal:
    kind: RefusalKind
    message: str
    login: bool = False


@dataclass(frozen=True)
class ConfigSignal:
    markers: str | tuple[str, ...]
    diagnosis: str
    login: bool = False


def _strings(val: object) -> list[str]:
    if isinstance(val, str):
        return [val]
    seq = (
        val.values()
        if isinstance(val, dict)
        else (val if isinstance(val, list) else ())
    )
    return [s for item in seq for s in _strings(item)]


def classify(
    cli_text: str,
    config_signals: Sequence[ConfigSignal],
    diagnose: Callable[[str], str | None] | None = None,
) -> CliRefusal | None:
    """Classify CLI-authored refusal text in priority order (docs/adr/0030)."""
    if not (text := cli_text.strip()):
        return None
    if _CAP_SIGNALS.search(text):
        lines = text.splitlines()
        line = next((ln for ln in lines if _CAP_SIGNALS.search(ln)), lines[0])
        try:
            vals = _strings(json.loads(line))
            line = next((s for s in vals if _CAP_SIGNALS.search(s)), line)
        except ValueError:
            pass
        return CliRefusal(RefusalKind.SPENDING_CAP, line)
    if _THROTTLE_SIGNALS.search(text):
        return CliRefusal(RefusalKind.THROTTLE, text[:1000])
    if diagnose and (diagnosis := diagnose(text)):
        return CliRefusal(RefusalKind.CONFIG, diagnosis)
    low = text.lower()
    for sig in config_signals:
        m = sig.markers
        if (
            re.search(m, low, re.DOTALL)
            if isinstance(m, str)
            else any(p in low for p in m)
        ):
            diag = sig.diagnosis.replace("{text}", text[:1000])
            return CliRefusal(RefusalKind.CONFIG, diag, sig.login)
    return None
