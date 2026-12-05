"""Caliper's per-user configuration directory, independent of a project."""

from __future__ import annotations

import os
import sys
from pathlib import Path


def config_home() -> Path:
    if sys.platform == "win32" and (appdata := os.environ.get("APPDATA")):
        return Path(appdata) / "caliper"
    base = os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config"
    return Path(base) / "caliper"
