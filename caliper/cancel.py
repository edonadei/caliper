"""Process-global cooperative cancellation for in-flight runs and subprocesses."""

from __future__ import annotations

import os
import signal
import sys
import weakref
from contextlib import contextmanager, suppress
from subprocess import Popen
from threading import Event, Lock, Thread

import psutil

_lock, _requested = Lock(), Event()
_killed: weakref.WeakSet[Popen] = weakref.WeakSet()
_descendants: dict[Popen, set[psutil.Process]] = {}
_live = _descendants
_tags: dict[Popen, str] = {}

PROCESS_TAG = "CALIPER_PROCESS_TAG"
requested = _requested.is_set


def sleep_unless_stopped(seconds: float) -> bool:
    return _requested.wait(timeout=seconds)


def reset() -> None:
    _requested.clear()
    with _lock:
        for store in (_killed, _descendants, _tags):
            store.clear()


def request() -> None:
    _requested.set()
    with _lock:
        live = list(_descendants)
    for proc in live:
        kill(proc)


@contextmanager
def track(
    proc: Popen, *, cancel_if_requested: bool = True, process_tag: str | None = None
):
    known, stopped = set[psutil.Process](), Event()

    def watch() -> None:
        with suppress(psutil.Error):
            while not stopped.is_set():
                children = psutil.Process(proc.pid).children(recursive=True)
                with _lock:
                    known.update(children)
                if proc.poll() is not None or stopped.wait(0.02):
                    return

    with _lock:
        _descendants[proc] = known
        if process_tag is not None:
            _tags[proc] = process_tag
    watcher = Thread(target=watch, name="caliper-process-tree", daemon=True)
    watcher.start()
    try:
        if cancel_if_requested and requested():
            kill(proc)
        yield proc
    finally:
        stopped.set()
        watcher.join()
        with _lock:
            _descendants.pop(proc, None)
            _tags.pop(proc, None)


def was_killed(proc: Popen) -> bool:
    with _lock:
        return proc in _killed


def kill(proc: Popen) -> None:
    def kill_all(procs) -> None:
        for child in procs:
            with suppress(psutil.NoSuchProcess, psutil.AccessDenied):
                child.kill()

    with _lock:
        desc, tag = set(_descendants.get(proc, ())), _tags.get(proc)
    with suppress(psutil.Error):
        desc.update(psutil.Process(proc.pid).children(recursive=True))
    if tag is not None:
        desc.update(c for c in _tagged_processes(tag) if c.pid != proc.pid)
    desc = {c for c in desc if c.is_running()}
    if proc.poll() is None:
        with _lock:
            _killed.add(proc)
    elif not desc:
        return
    kill_all(desc)
    with suppress(OSError):
        os.killpg(proc.pid, signal.SIGKILL) if hasattr(os, "killpg") else proc.kill()
    psutil.wait_procs(list(desc), timeout=1)
    if tag is not None:
        kill_all(c for c in _tagged_processes(tag) if c.pid != proc.pid)


def _tagged_processes(tag: str) -> set[psutil.Process]:
    procs = psutil.process_iter(["environ"])
    return {p for p in procs if (p.info["environ"] or {}).get(PROCESS_TAG) == tag}


def cancel_synchronous_io(reader: Thread) -> None:
    if reader.native_id is None or sys.platform != "win32":
        return
    from ctypes import WinDLL, wintypes

    k32 = WinDLL("kernel32", use_last_error=True)
    k32.OpenThread.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
    k32.OpenThread.restype = wintypes.HANDLE
    k32.CancelSynchronousIo.argtypes = k32.CloseHandle.argtypes = (wintypes.HANDLE,)
    k32.CancelSynchronousIo.restype = k32.CloseHandle.restype = wintypes.BOOL
    if handle := k32.OpenThread(0x0001, False, reader.native_id):
        try:
            k32.CancelSynchronousIo(handle)
        finally:
            k32.CloseHandle(handle)
