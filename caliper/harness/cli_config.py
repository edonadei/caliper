"""Rewrite a backend's CLI config into the attempt's config home (docs/adr/0012, 0028)."""

from __future__ import annotations

import json
import re
import sys
from collections.abc import Callable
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

from caliper.harness.base import HarnessConfigurationError
from caliper.harness.mcp import ResolvedMcpServer, merge_user_servers, resolve_servers

if TYPE_CHECKING:
    from caliper.harness.base import RunContext


@dataclass(frozen=True)
class Codec:
    name: str
    loads: Callable[[str], object]
    dumps: Callable[[dict], str]
    error: type[Exception]


def _loads_json(text: str) -> object:
    return json.loads(text) if text.strip() else {}


def _loads_jsonc(text: str) -> object:
    if not (text := text.removeprefix("\ufeff")):
        return {}
    for pat in (r"//[^\n]*|/\*.*?\*/", r",(?=\s*[}\]])"):
        text = re.sub(
            r'"(?:\\.|[^"\\])*"|' + pat,
            lambda m: m[0] if m[0].startswith('"') else "",
            text,
            flags=re.DOTALL,
        )
    return json.loads(text)


_DUMP_JSON = partial(json.dumps, indent=2)
TOML = Codec("TOML", tomllib.loads, tomli_w.dumps, tomllib.TOMLDecodeError)
JSON = Codec("JSON", _loads_json, _DUMP_JSON, json.JSONDecodeError)
JSONC = Codec("JSONC", _loads_jsonc, _DUMP_JSON, json.JSONDecodeError)
YAML = Codec(
    "YAML", yaml.safe_load, partial(yaml.safe_dump, sort_keys=False), yaml.YAMLError
)


def _deep_merge(earlier: dict, later: dict) -> dict:
    merged = dict(earlier)
    for k, v in later.items():
        prev = merged.get(k)
        merged[k] = (
            _deep_merge(prev, v)
            if isinstance(prev, dict) and isinstance(v, dict)
            else v
        )
    return merged


@dataclass(frozen=True)
class CliConfig:
    """Declarative CLI config spec for a backend (docs/adr/0020)."""

    path: str
    codec: Codec
    connection_keys: frozenset[str]
    servers_key: str = "mcp_servers"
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
        declared = {
            n: self.entry(s) for n, s in resolve_servers(ctx.mcp_servers).items()
        }
        pinned, sources = self.pinned(), self.sources(real)
        if not (sources or declared or pinned):
            return
        config: dict = {}
        for src in sources:
            config = _deep_merge(config, self.normalize(self._read_file(src, backend)))
        servers = merge_user_servers(config.get(self.servers_key), declared, ctx)
        if not ctx.user_customizations:
            config = {k: v for k, v in config.items() if k in self.connection_keys}
        config = {k: v for k, v in config.items() if k not in self.dropped_keys}
        if pinned:
            config = _deep_merge(config, pinned)
        config.pop(self.servers_key, None)
        if servers:
            config[self.servers_key] = servers
        target = home / self.path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(self.codec.dumps(config), encoding="utf-8")
        target.chmod(0o600)

    def _read_file(self, path: Path, backend: str | None = None) -> dict:
        try:
            loaded = self.codec.loads(path.read_text(encoding="utf-8"))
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
        target = home / self.path
        return self._read_file(target) if target.exists() else {}

    def servers(self, home: Path) -> set[str]:
        servers = self.read(home).get(self.servers_key)
        return set(servers) if isinstance(servers, dict) else set()
