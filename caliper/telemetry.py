"""Opt-out anonymous command counts (docs/adr/0042-usage-telemetry-is-opt-out-after-a-notice.md)."""

from __future__ import annotations

import contextlib
import http.client
import json
import os
import re
import sys
import tempfile
import threading
import time
from importlib.metadata import PackageNotFoundError, version
from pathlib import Path
from typing import Any, Literal

import click
import typer
from typer.core import TyperCommand

from caliper import config
from caliper.backends import VALID_BACKENDS
from caliper.commands.diagnosis import CannotRun, ExitCode

# Public ingestion-only token; never put a personal API key here.
POSTHOG_PROJECT_TOKEN = "phc_oBpkgiYCN3XSHrA6VxgFpgaTzYhQkLhLPpKRJt2RLgrG"
POSTHOG_HOST = "https://us.i.posthog.com"
POSTHOG_HOSTS = {"https://eu.i.posthog.com", "https://us.i.posthog.com"}
DELIVERY_BUDGET_SECONDS = 0.2
COMMANDS = frozenset(
    {"run", "report", "compare", "list", "validate", "login", "logout"}
)
Outcome = Literal[
    "success", "bad_input", "cannot_run", "bar_not_met", "interrupted", "error"
]
NOTICE = (
    "Caliper collects anonymous usage metrics: the command, Caliper version, "
    "OS family, backend, outcome and a duration bucket. No prompts, outputs, "
    "paths, skill or model names, arguments or IDs are sent. Nothing was sent "
    "for this command.\n"
    "Opt out with `caliper telemetry disable` or CALIPER_TELEMETRY_DISABLED=1. "
    "Details: https://github.com/edonadei/caliper/blob/main/docs/telemetry.md"
)
_BUCKETS = ((1, "lt_1s"), (10, "1s_10s"), (60, "10s_60s"), (600, "1m_10m"))
_OS_FAMILY = {"darwin": "macos", "win32": "windows", "linux": "linux"}
_VERSION_RE = re.compile(r"\d{1,5}\.\d{1,5}\.\d{1,5}(?:(?:a|b|rc)\d{1,5})?")
_OUTCOMES: dict[int, Outcome] = {
    ExitCode.OK: "success",
    ExitCode.BAD_INPUT: "bad_input",
    ExitCode.CANNOT_RUN: "cannot_run",
    ExitCode.BAR_NOT_MET: "bar_not_met",
    ExitCode.INTERRUPTED: "interrupted",
}


def preference() -> bool | None:
    try:
        consent = json.loads((config.config_home() / "telemetry.json").read_text())
    except FileNotFoundError:
        return None
    except (OSError, RuntimeError, ValueError):
        return False
    return isinstance(consent, dict) and consent.get("enabled") is True


def enabled() -> bool:
    return preference() is True


def set_enabled(value: bool) -> None:
    home = config.config_home()
    home.mkdir(parents=True, exist_ok=True)
    tmp: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(mode="w", dir=home, delete=False) as stream:
            tmp = Path(stream.name)
            json.dump({"enabled": value}, stream)
        tmp.replace(home / "telemetry.json")
    finally:
        if tmp is not None:
            tmp.unlink(missing_ok=True)


def _env_truthy(name: str) -> bool:
    return os.environ.get(name, "").strip().lower() not in {"", "0", "false", "no"}


def forced_off() -> bool:
    return bool(os.environ.get("CALIPER_TELEMETRY_DISABLED")) or _env_truthy(
        "DO_NOT_TRACK"
    )


def in_ci() -> bool:
    return _env_truthy("CI")


def destination() -> tuple[str, str] | None:
    token = os.environ.get("CALIPER_TELEMETRY_PROJECT_TOKEN", POSTHOG_PROJECT_TOKEN)
    host = os.environ.get("CALIPER_TELEMETRY_HOST", POSTHOG_HOST)
    if host not in POSTHOG_HOSTS or not re.fullmatch(r"phc_[A-Za-z0-9]+", token):
        return None
    return host.removeprefix("https://"), token


def _post(host: str, body: bytes) -> None:
    try:
        conn = http.client.HTTPSConnection(host, timeout=DELIVERY_BUDGET_SECONDS)
        headers = {
            "Content-Type": "application/json",
            "User-Agent": "caliper-telemetry/1",
        }
        with contextlib.closing(conn):
            conn.request("POST", "/i/v0/e/", body, headers)
            conn.getresponse().close()
    except Exception:  # noqa: BLE001 — optional network delivery must never fail
        pass


def record(
    command: str, outcome: Outcome, seconds: float, model: str | None = None
) -> None:
    """Emit one anonymous command event with a bounded wait, never affecting CLI exit."""
    try:
        if command not in COMMANDS or forced_off():
            return
        saved = preference()
        if saved is None and not in_ci():
            typer.echo(NOTICE, err=True)
            set_enabled(True)
        if saved is not True or (target := destination()) is None:
            return
        host, token = target
        backend: str | None = None
        if command == "run":
            from caliper.commands.engine import resolve_engine

            with contextlib.suppress(CannotRun):
                chosen = resolve_engine(model, None).backend
                backend = chosen if chosen in VALID_BACKENDS else None
        caliper_version = "unknown"
        with contextlib.suppress(PackageNotFoundError):
            raw_version = version("caliper-eval")
            if _VERSION_RE.fullmatch(raw_version):
                caliper_version = raw_version
        bucket = next((name for limit, name in _BUCKETS if seconds < limit), "ge_10m")
        payload = {
            "api_key": token,
            "event": "caliper_command_completed",
            "distinct_id": "caliper-anonymous",
            "properties": {
                "schema_version": 1,
                "command": command,
                "caliper_version": caliper_version,
                "os_family": _OS_FAMILY.get(sys.platform, "other"),
                "backend": backend,
                "outcome": outcome,
                "duration_bucket": bucket,
                "$process_person_profile": False,
                "$geoip_disable": True,
                "$ip": "0.0.0.0",
            },
        }
        body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        worker = threading.Thread(target=_post, args=(host, body), daemon=True)
        worker.start()
        if outcome != "interrupted":
            worker.join(DELIVERY_BUDGET_SECONDS)
    except (Exception, KeyboardInterrupt):  # noqa: BLE001 — never alter CLI exit
        pass


class TelemetryCommand(TyperCommand):
    """Observe parsed commands while preserving Click's return and exception behavior."""

    def invoke(self, ctx: Any) -> object:
        started, outcome = time.monotonic(), "error"
        try:
            result = super().invoke(ctx)
            outcome = "success"
            return result
        except (typer.Exit, click.exceptions.Exit, SystemExit) as exc:
            raw = exc.code if isinstance(exc, SystemExit) else exc.exit_code
            code = 0 if raw is None else raw if isinstance(raw, int) else -1
            outcome = _OUTCOMES.get(code, "error")
            raise
        except (KeyboardInterrupt, typer.Abort, click.Abort):
            outcome = "interrupted"
            raise
        finally:
            elapsed = time.monotonic() - started
            record(
                self.name or "unknown", outcome, elapsed, model=ctx.params.get("model")
            )
