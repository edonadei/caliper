"""Shared MCP secret interpolation, rendering, and stdio preflight (docs/adr/0009, 0011)."""

from __future__ import annotations

import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Generator
from contextlib import contextmanager, suppress
from dataclasses import dataclass, field
from functools import partial
from pathlib import Path

import psutil

from caliper import cancel
from caliper.harness import windows_job
from caliper.harness.base import HarnessConfigurationError, RunContext
from caliper.schema.spec import McpServer

ENV_VAR_RE = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}")
_KNOWN_VERSIONS = frozenset({"2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"})
# MCP 2026-07-28 sends version and client identity in params._meta (docs/adr/0035).
_MODERN = "2026-07-28"
_CLIENT = {"name": "caliper-preflight", "version": "1"}
_INIT = {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": _CLIENT}
_MODERN_META = {
    "io.modelcontextprotocol/protocolVersion": _MODERN,
    "io.modelcontextprotocol/clientInfo": _CLIENT,
    "io.modelcontextprotocol/clientCapabilities": {},
}
_METHOD_NOT_FOUND = {"error": {"code": -32601, "message": "Method not found"}}


class McpPreflightInterrupted(Exception):
    """Cooperative cancellation while checking a declared MCP server."""


def _shape(obj: object, **spec: type) -> dict | None:
    if not isinstance(obj, dict):
        return None
    return obj if all(isinstance(obj.get(k), t) for k, t in spec.items()) else None


def resolve_declared_paths(
    declared: dict[str, McpServer], spec_dir: Path
) -> dict[str, McpServer]:
    """Anchor explicitly relative stdio paths to the spec directory."""

    def fix(val: str) -> str:
        return str((spec_dir / val).resolve()) if val.startswith(("./", "../")) else val

    out: dict[str, McpServer] = {}
    for name, srv in declared.items():
        if srv.is_remote:
            out[name] = srv
            continue
        cmd = fix(srv.command) if srv.command is not None else None
        upd = {"command": cmd, "args": [fix(a) for a in srv.args]}
        out[name] = srv.model_copy(update=upd)
    return out


def preflight_stdio_servers(
    declared: dict[str, McpServer],
    *,
    extra_path: list[str] | None = None,
    env: dict[str, str] | None = None,
    cwd: str | None = None,
    timeout: float = 15.0,
    speaks_modern: bool = False,
) -> None:
    """Verify each local stdio server speaks MCP before the agent starts (docs/adr/0035)."""
    deadline = time.monotonic() + timeout

    @contextmanager
    def open_srv(
        srv: ResolvedMcpServer, srv_name: str
    ) -> Generator[_Session, None, None]:
        with tempfile.TemporaryDirectory(prefix="caliper-mcp-preflight-") as tmp:
            path = os.pathsep.join([*(extra_path or ()), os.environ.get("PATH", "")])
            proc_env = {"HOME": tmp, "PATH": path} if env is None else dict(env)
            if env is None and sys.platform == "win32" and "SystemRoot" in os.environ:
                proc_env["SystemRoot"] = os.environ["SystemRoot"]  # noqa: SIM112 - Windows spells it so
            proc_env.update(srv.env)
            assert srv.command is not None
            cmd = shutil.which(srv.command, path=proc_env.get("PATH")) or srv.command
            pipe = subprocess.PIPE
            flags = windows_job.CREATE_SUSPENDED if os.name == "nt" else 0
            proc = subprocess.Popen(
                [cmd, *srv.args],
                stdin=pipe,
                stdout=pipe,
                stderr=subprocess.DEVNULL,
                text=True,
                encoding="utf-8",
                cwd=str(cwd or tmp),
                env=proc_env,
                start_new_session=os.name == "posix",
                creationflags=flags,
            )
            job = 0
            try:
                job = windows_job.assign_and_resume(proc)
                with cancel.track(proc):
                    yield _Session(proc, srv_name, deadline, timeout)
            finally:
                _terminate(proc, job)

    for name, server in resolve_servers(declared).items():
        if cancel.requested():
            raise McpPreflightInterrupted
        if server.is_remote:
            continue
        try:
            with open_srv(server, name) as sess:
                if speaks_modern:
                    if (resp := sess.probe()) is not None:
                        if (disc := sess.discovery(resp)) is not None:
                            sess.check_tools(disc["capabilities"], _MODERN_META)
                            sess.still_running("discovery")
                        else:
                            sess.legacy()
                        continue
                else:
                    if "result" in (resp := sess.call("initialize", _INIT)):
                        sess.legacy(resp)
                        continue
                    if (resp := sess.probe()) is None or sess.discovery(resp) is None:
                        raise sess.fail("rejected initialize")
                    msg = (
                        f"speaks only MCP {_MODERN}, which this backend's agent cannot connect "
                        f"to. Use a server that also answers initialize, or a backend that speaks {_MODERN}."
                    )
                    raise sess.fail(msg)
            with open_srv(server, name) as sess:
                sess.legacy()
        except (OSError, ValueError) as exc:
            msg = f"MCP server '{name}' failed to start: {exc}"
            raise HarnessConfigurationError(msg) from exc


def _terminate(proc: subprocess.Popen[str], job: int) -> None:
    if os.name == "posix":
        kids: list[psutil.Process] = []
        with suppress(psutil.Error):
            kids = psutil.Process(proc.pid).children(recursive=True)
        for sig in (signal.SIGTERM, signal.SIGKILL):
            with suppress(OSError, subprocess.TimeoutExpired):
                os.killpg(proc.pid, sig)
                if sig is signal.SIGTERM:
                    proc.wait(timeout=1)
        for kid in kids:
            with suppress(psutil.Error):
                kid.kill()
        psutil.wait_procs(kids, timeout=1)
    elif job:
        windows_job.close(job)
    elif proc.poll() is None:
        proc.kill()
    with suppress(subprocess.TimeoutExpired):
        proc.wait(timeout=1)
        return
    proc.kill()
    proc.wait(timeout=1)


class _Session:
    """Bounded JSON-RPC 2.0 session over one spawned stdio MCP server."""

    def __init__(
        self, proc: subprocess.Popen[str], name: str, deadline: float, timeout: float
    ) -> None:
        assert proc.stdin is not None
        assert proc.stdout is not None
        self.proc, self.stdin, self.stdout = proc, proc.stdin, proc.stdout
        self.name, self.deadline, self.timeout, self._id = name, deadline, timeout, 0

    def fail(self, detail: str) -> HarnessConfigurationError:
        return HarnessConfigurationError(f"MCP server '{self.name}' {detail}")

    def _unsupported(self, supported: object) -> HarnessConfigurationError:
        extra = ""
        if isinstance(supported, list) and supported:
            extra = f" (it supports {', '.join(map(str, supported))})"
        return self.fail(f"does not support MCP {_MODERN}{extra}")

    def call(self, method: str, params: dict | None = None, mode: str = "") -> dict:
        notify, discover = mode == "notify", mode == "discover"
        req: dict = {"jsonrpc": "2.0", "method": method}
        if not notify:
            self._id += 1
            req["id"] = self._id
        if params is not None:
            req["params"] = params
        done, out, err = threading.Event(), [], []

        def send(msg: dict) -> None:
            self.stdin.write(json.dumps(msg) + "\n")
            self.stdin.flush()

        def run() -> None:
            try:
                send(req)
                if notify:
                    out.append({})
                    return
                while True:
                    if not (line := self.stdout.readline()):
                        if cancel.requested():
                            raise McpPreflightInterrupted
                        raise self.fail(f"exited before answering {method}")
                    if not isinstance(resp := json.loads(line), dict):
                        raise self.fail("sent an invalid response")
                    if "method" in resp and "id" in resp:
                        ping = resp["method"] == "ping"
                        body = {"result": {}} if ping else _METHOD_NOT_FOUND
                        send({"jsonrpc": "2.0", "id": resp["id"], **body})
                    elif resp.get("id") == req["id"]:
                        both = "result" in resp and resp.get("error") is not None
                        if resp.get("jsonrpc") != "2.0" or both:
                            raise self.fail(f"sent an invalid response to {method}")
                        out.append(resp)
                        return
            except BaseException as exc:  # noqa: BLE001 - re-raised on calling thread
                err.append(exc)
            finally:
                done.set()

        threading.Thread(target=run, daemon=True).start()
        verb = "accept" if notify else "answer"
        limit = 3.0 if discover else self.timeout
        dl = min(self.deadline, time.monotonic() + 3.0) if discover else self.deadline
        while True:
            if cancel.requested():
                raise McpPreflightInterrupted
            if (left := dl - time.monotonic()) <= 0:
                raise self.fail(f"did not {verb} {method} within {limit:g} seconds")
            if done.wait(min(0.05, left)):
                if err:
                    raise err[0]
                return out[0]

    def probe(self) -> dict | None:
        with suppress(HarnessConfigurationError, ValueError):
            return self.call("server/discover", {"_meta": _MODERN_META}, "discover")
        return None

    def discovery(self, resp: dict) -> dict | None:
        if (err := _shape(resp.get("error"))) and err.get("code") == -32022:
            data = _shape(err.get("data"))
            raise self._unsupported(data.get("supported") if data else None)
        res = _shape(resp.get("result"), supportedVersions=list, capabilities=dict)
        if not res or "error" in resp:
            return None
        if _MODERN not in res["supportedVersions"]:
            raise self._unsupported(res["supportedVersions"])
        return res

    def check_tools(self, caps: dict, meta: dict | None = None) -> None:
        if "tools" not in caps:
            return
        resp = self.call("tools/list", {"_meta": meta} if meta else None)
        res = _shape(resp.get("result"), tools=list)
        if not res or (meta and "error" in resp):
            raise self.fail("did not list tools")
        if not all(_shape(t, name=str, inputSchema=dict) for t in res["tools"]):
            raise self.fail("listed a tool without a name and inputSchema")
        if not meta:
            return
        ttl = res.get("ttlMs", 0)
        ok_ttl = type(ttl) in (int, float) and 0 <= ttl <= 2**53 - 1 and ttl == int(ttl)
        bad_scope = res.get("cacheScope", "public") not in ("public", "private")
        if res.get("resultType", "complete") != "complete" or not ok_ttl or bad_scope:
            raise self.fail(
                "listed tools with an invalid resultType, ttlMs or cacheScope"
            )

    def still_running(self, stage: str) -> None:
        with suppress(subprocess.TimeoutExpired):
            self.proc.wait(timeout=0.05)
            raise self.fail(f"exited after {stage}")

    def legacy(self, resp: dict | None = None) -> None:
        if resp is None and "result" not in (resp := self.call("initialize", _INIT)):
            raise self.fail("rejected initialize")
        res = _shape(resp["result"], capabilities=dict, serverInfo=dict)
        info = _shape(res["serverInfo"], name=str, version=str) if res else None
        if not res or res.get("protocolVersion") not in _KNOWN_VERSIONS or not info:
            raise self.fail("returned an invalid initialization")
        self.call("notifications/initialized", mode="notify")
        self.check_tools(res["capabilities"])
        self.still_running("initialization")


def interpolate(value: str, *, server_name: str, field_label: str) -> str:
    """Resolve ``${VAR}`` references in ``value`` from ``os.environ`` (docs/adr/0009)."""

    def sub(match: re.Match[str]) -> str:
        if (var := match.group(1)) not in os.environ:
            raise HarnessConfigurationError(
                f"MCP server '{server_name}' needs env var {var} (referenced "
                f"by {field_label}), but it is not set.\n\nexport {var}=... and rerun caliper."
            )
        return os.environ[var]

    return ENV_VAR_RE.sub(sub, value)


@dataclass
class ResolvedMcpServer:
    """Declared MCP server with all ``${VAR}`` references resolved to literals."""

    type: str
    is_remote: bool
    url: str | None = None
    headers: dict[str, str] = field(default_factory=dict)
    command: str | None = None
    args: list[str] = field(default_factory=list)
    env: dict[str, str] = field(default_factory=dict)

    def entry(self) -> dict:
        raw: dict[str, object] = {"url": self.url, "headers": self.headers}
        if not self.is_remote:
            raw = {"command": self.command, "args": self.args, "env": self.env}
        return {k: v for k, v in raw.items() if v or k in ("url", "command")}


def merge_user_servers(
    user_servers: object, declared: dict[str, dict], ctx: RunContext
) -> dict[str, dict]:
    """Merge user MCP servers under declared ones when loading customizations (docs/adr/0028)."""
    if not ctx.user_customizations or not isinstance(user_servers, dict):
        return dict(declared)
    kept = {k: v for k, v in user_servers.items() if k not in ctx.spec_mcp_names}
    return {**kept, **declared}


def resolve_servers(
    declared: dict[str, McpServer] | None,
) -> dict[str, ResolvedMcpServer]:
    """Interpolate declared MCP servers at the harness boundary."""
    out: dict[str, ResolvedMcpServer] = {}
    for name, srv in (declared or {}).items():
        sub = partial(interpolate, server_name=name)
        if srv.is_remote:
            assert srv.url is not None
            url = sub(srv.url, field_label="url")
            hdrs = {
                k: sub(v, field_label=f"headers.{k}") for k, v in srv.headers.items()
            }
            out[name] = ResolvedMcpServer(srv.type, True, url, hdrs)
        else:
            env = {k: sub(v, field_label=f"env.{k}") for k, v in srv.env.items()}
            out[name] = ResolvedMcpServer(
                srv.type, False, None, {}, srv.command, list(srv.args), env
            )
    return out
