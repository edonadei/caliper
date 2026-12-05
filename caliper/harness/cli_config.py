"""Rewrite a backend's CLI config into the attempt's config home (docs/adr/0012, 0028)."""

from __future__ import annotations

import json
import re
import sys
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from functools import partial
from pathlib import Path
from typing import TYPE_CHECKING

import tomli_w
import yaml

if sys.version_info >= (3, 11):
    import tomllib
else:
    import tomli as tomllib

from caliper.harness.base import HarnessConfigurationError, write_private
from caliper.harness.mcp import ResolvedMcpServer, merge_user_servers, resolve_servers

if TYPE_CHECKING:
    from caliper.harness.base import RunContext


@dataclass(frozen=True)
class Codec:
    name: str
    loads: Callable[[str], object]
    dumps: Callable[[dict], str]
    error: type[Exception]


def _loads_jsonc(text: str) -> object:
    if not (text := text.removeprefix("\ufeff")):
        return {}
    for pat in (r"//[^\n]*|/\*.*?\*/", r",(?=\s*[}\]])"):
        rx = r'"(?:\\.|[^"\\])*"|' + pat
        text = re.sub(
            rx, lambda m: m[0] if m[0].startswith('"') else "", text, flags=re.DOTALL
        )
    return json.loads(text)


def _loads_json(text: str) -> object:
    text = text.removeprefix("\ufeff")
    return json.loads(text) if text.strip() else {}


_DJ = partial(json.dumps, indent=2)
_DY = partial(yaml.safe_dump, sort_keys=False)
_JE = json.JSONDecodeError
TOML = Codec("TOML", tomllib.loads, tomli_w.dumps, tomllib.TOMLDecodeError)
JSON = Codec("JSON", _loads_json, _DJ, _JE)
JSONC = Codec("JSONC", _loads_jsonc, _DJ, _JE)
YAML = Codec("YAML", yaml.safe_load, _DY, yaml.YAMLError)


def _is_disabled(entry: object) -> bool:
    return isinstance(entry, Mapping) and (
        entry.get("enabled") is False or entry.get("disabled") is True
    )


def _deep_merge(earlier: dict, later: dict) -> dict:
    out = dict(earlier)
    for k, v in later.items():
        prev = out.get(k)
        both = isinstance(prev, dict) and isinstance(v, dict)
        out[k] = _deep_merge(prev, v) if both else v
    return out


@dataclass(frozen=True)
class CliConfig:
    """Declarative CLI config spec for a backend (docs/adr/0020)."""

    path: str
    codec: Codec
    connection_keys: frozenset[str]
    servers_key: str | None = "mcp_servers"
    dropped_keys: frozenset[str] = frozenset()
    entry: Callable[[ResolvedMcpServer], dict] = ResolvedMcpServer.entry
    pinned: Callable[[], dict] = dict
    source_paths: tuple[str, ...] = ()
    normalize: Callable[[dict], dict] = lambda config: config

    def sources(self, real: Path) -> list[Path]:
        if self.source_paths and real.name == self.path:
            return [p for n in self.source_paths if (p := real.parent / n).is_file()]
        return [real] if real.is_file() else []

    def write(self, ctx: RunContext, home: Path, *, backend: str, real: Path) -> None:
        """Write the 0600 attempt config copy into ``home`` (docs/adr/0009)."""
        declared = (
            {n: self.entry(s) for n, s in resolve_servers(ctx.mcp_servers).items()}
            if self.servers_key is not None
            else {}
        )
        pinned, sources = self.pinned(), self.sources(real)
        if not (sources or declared or pinned):
            return
        cfg: dict = {}
        for src in sources:
            cfg = _deep_merge(cfg, self.normalize(self._read_file(src, backend)))
        servers = (
            merge_user_servers(cfg.get(self.servers_key), declared, ctx)
            if self.servers_key is not None
            else {}
        )
        keep = cfg.keys() if ctx.user_customizations else self.connection_keys
        cfg = {k: v for k, v in cfg.items() if k in keep and k not in self.dropped_keys}
        if pinned:
            cfg = _deep_merge(cfg, pinned)
        if self.servers_key is not None:
            cfg.pop(self.servers_key, None)
            if servers:
                cfg[self.servers_key] = servers
        write_private(home / self.path, self.codec.dumps(cfg))

    def _read_file(self, path: Path, backend: str | None = None) -> dict:
        try:
            loaded = self.codec.loads(path.read_text("utf-8-sig"))
        except self.codec.error as exc:
            if backend is None:
                raise
            raise HarnessConfigurationError(
                f"{backend}'s config at {path} is not valid {self.codec.name} ({exc}).\n\n"
                f"caliper copies it into each attempt, and {backend} would refuse it "
                "there too. Fix the file, then rerun caliper."
            ) from exc
        return loaded if isinstance(loaded, dict) else {}

    def read(self, home: Path) -> dict:
        return self._read_file(p) if (p := home / self.path).exists() else {}

    def servers(self, home: Path) -> set[str]:
        if self.servers_key is None:
            return set()
        s = self.read(home).get(self.servers_key)
        if not isinstance(s, dict):
            return set()
        return {name for name, entry in s.items() if not _is_disabled(entry)}
