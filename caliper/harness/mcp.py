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
from collections.abc import Callable, Generator
from contextlib import contextmanager, suppress
from dataclasses import dataclass, field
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
    if isinstance(obj, dict) and all(
        isinstance(obj.get(key), typ) for key, typ in spec.items()
    ):
        return obj
    return None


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
        else:
            cmd = fix(srv.command) if srv.command is not None else None
            args = [fix(arg) for arg in srv.args]
            out[name] = srv.model_copy(update={"command": cmd, "args": args})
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
            proc = subprocess.Popen(
                [cmd, *srv.args],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                encoding="utf-8",
                cwd=str(cwd or tmp),
                env=proc_env,
                start_new_session=os.name == "posix",
                creationflags=windows_job.CREATE_SUSPENDED if os.name == "nt" else 0,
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
            _check_server(
                lambda srv=server, srv_name=name: open_srv(srv, srv_name), speaks_modern
            )
        except (OSError, ValueError) as exc:
            raise HarnessConfigurationError(
                f"MCP server '{name}' failed to start: {exc}"
            ) from exc


def _bounded(work: Callable, deadline: float, timeout_msg: str):
    done = threading.Event()
    out: list[object] = []
    err: list[BaseException] = []

    def run() -> None:
        try:
            out.append(work())
        except BaseException as exc:  # noqa: BLE001 - re-raised on calling thread
            err.append(exc)
        finally:
            done.set()

    threading.Thread(target=run, daemon=True).start()
    while True:
        if cancel.requested():
            raise McpPreflightInterrupted
        if (left := deadline - time.monotonic()) <= 0:
            raise HarnessConfigurationError(timeout_msg)
        if done.wait(min(0.05, left)):
            if err:
                raise err[0]
            return out[0]


def _terminate(proc: subprocess.Popen[str], job: int) -> None:
    if os.name == "posix":
        kids: list[psutil.Process] = []
        with suppress(psutil.Error):
            kids = psutil.Process(proc.pid).children(recursive=True)
        with suppress(OSError, subprocess.TimeoutExpired):
            os.killpg(proc.pid, signal.SIGTERM)
            proc.wait(timeout=1)
        with suppress(OSError):
            os.killpg(proc.pid, signal.SIGKILL)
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
        msg = f"does not support MCP {_MODERN}"
        if isinstance(supported, list) and supported:
            msg += f" (it supports {', '.join(map(str, supported))})"
        return self.fail(msg)

    def _send(self, msg: dict) -> None:
        self.stdin.write(json.dumps(msg) + "\n")
        self.stdin.flush()

    def call(
        self,
        method: str,
        params: dict | None = None,
        *,
        discover: bool = False,
        notify: bool = False,
    ) -> dict:
        req: dict = {"jsonrpc": "2.0", "method": method}
        if not notify:
            self._id += 1
            req["id"] = self._id
        if params is not None:
            req["params"] = params

        def work() -> dict:
            self._send(req)
            if notify:
                return {}
            while True:
                if not (line := self.stdout.readline()):
                    if cancel.requested():
                        raise McpPreflightInterrupted
                    raise self.fail(f"exited before answering {method}")
                if not isinstance(resp := json.loads(line), dict):
                    raise self.fail("sent an invalid response")
                if "method" in resp and "id" in resp:
                    body = (
                        {"result": {}}
                        if resp["method"] == "ping"
                        else _METHOD_NOT_FOUND
                    )
                    self._send({"jsonrpc": "2.0", "id": resp["id"], **body})
                elif resp.get("id") == req["id"]:
                    if resp.get("jsonrpc") != "2.0" or (
                        "result" in resp and resp.get("error") is not None
                    ):
                        raise self.fail(f"sent an invalid response to {method}")
                    return resp

        verb = "accept" if notify else "answer"
        limit = 3.0 if discover else self.timeout
        dl = min(self.deadline, time.monotonic() + 3.0) if discover else self.deadline
        msg = (
            f"MCP server '{self.name}' did not {verb} {method} within {limit:g} seconds"
        )
        return _bounded(work, dl, msg)

    def probe(self) -> dict | None:
        try:
            return self.call("server/discover", {"_meta": _MODERN_META}, discover=True)
        except (HarnessConfigurationError, ValueError):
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
        if not all(_shape(tool, name=str, inputSchema=dict) for tool in res["tools"]):
            raise self.fail("listed a tool without a name and inputSchema")
        if not meta:
            return
        ttl = res.get("ttlMs", 0)
        ok_ttl = type(ttl) in (int, float) and 0 <= ttl <= 2**53 - 1 and ttl == int(ttl)
        if (
            res.get("resultType", "complete") != "complete"
            or not ok_ttl
            or res.get("cacheScope", "public") not in ("public", "private")
        ):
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
        if (
            not res
            or res.get("protocolVersion") not in _KNOWN_VERSIONS
            or not _shape(res["serverInfo"], name=str, version=str)
        ):
            raise self.fail("returned an invalid initialization")
        self.call("notifications/initialized", notify=True)
        self.check_tools(res["capabilities"])
        self.still_running("initialization")


def _check_server(open_srv, speaks_modern: bool) -> None:
    if speaks_modern:
        with open_srv() as sess:
            if (resp := sess.probe()) is not None:
                if (disc := sess.discovery(resp)) is not None:
                    sess.check_tools(disc["capabilities"], _MODERN_META)
                    sess.still_running("discovery")
                else:
                    sess.legacy()
                return
        with open_srv() as sess:
            sess.legacy()
        return
    with open_srv() as sess:
        if "result" in (resp := sess.call("initialize", _INIT)):
            sess.legacy(resp)
            return
        if (resp := sess.probe()) is None or sess.discovery(resp) is None:
            raise sess.fail("rejected initialize")
        raise sess.fail(
            f"speaks only MCP {_MODERN}, which this backend's agent cannot connect "
            "to. Use a server that also answers initialize, or a backend that "
            f"speaks {_MODERN}."
        )


def interpolate(value: str, *, server_name: str, field_label: str) -> str:
    """Resolve ``${VAR}`` references in ``value`` from ``os.environ`` (docs/adr/0009)."""

    def sub(match: re.Match[str]) -> str:
        if (var := match.group(1)) not in os.environ:
            raise HarnessConfigurationError(
                f"MCP server '{server_name}' needs env var {var} (referenced "
                f"by {field_label}), but it is not set.\n\n"
                f"export {var}=... and rerun caliper."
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
        if self.is_remote:
            raw: dict[str, object] = {"url": self.url, "headers": self.headers}
        else:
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


def _resolve_one(name: str, srv: McpServer) -> ResolvedMcpServer:
    def sub(val: str, lbl: str) -> str:
        return interpolate(val, server_name=name, field_label=lbl)

    if srv.is_remote:
        assert srv.url is not None
        hdrs = {k: sub(v, f"headers.{k}") for k, v in srv.headers.items()}
        return ResolvedMcpServer(srv.type, True, url=sub(srv.url, "url"), headers=hdrs)
    env = {k: sub(v, f"env.{k}") for k, v in srv.env.items()}
    return ResolvedMcpServer(
        srv.type, False, command=srv.command, args=list(srv.args), env=env
    )


def resolve_servers(
    declared: dict[str, McpServer] | None,
) -> dict[str, ResolvedMcpServer]:
    """Interpolate declared MCP servers at the harness boundary."""
    return {name: _resolve_one(name, srv) for name, srv in (declared or {}).items()}
