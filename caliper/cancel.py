"""Process-global cooperative cancellation for in-flight runs and subprocesses."""

from __future__ import annotations

import os
import signal
import sys
import weakref
from collections.abc import Generator, Iterable
from contextlib import contextmanager, suppress
from subprocess import Popen
from threading import Event, Lock, Thread

import psutil

_lock, _requested = Lock(), Event()
_live: set[Popen] = set()
_killed: weakref.WeakSet[Popen] = weakref.WeakSet()
_descendants: dict[Popen, set[psutil.Process]] = {}
_tags: dict[Popen, str] = {}

PROCESS_TAG = "CALIPER_PROCESS_TAG"


def reset() -> None:
    _requested.clear()
    with _lock:
        for store in (_live, _killed, _descendants, _tags):
            store.clear()


def request() -> None:
    _requested.set()
    with _lock:
        live = list(_live)
    for proc in live:
        kill(proc)


def requested() -> bool:
    return _requested.is_set()


def sleep_unless_stopped(seconds: float) -> bool:
    return _requested.wait(timeout=seconds)


@contextmanager
def track(
    proc: Popen, *, cancel_if_requested: bool = True, process_tag: str | None = None
) -> Generator[Popen, None, None]:
    known, stopped = set[psutil.Process](), Event()

    def watch_tree() -> None:
        with suppress(psutil.Error):
            while not stopped.is_set():
                children = psutil.Process(proc.pid).children(recursive=True)
                with _lock:
                    known.update(children)
                if proc.poll() is not None or stopped.wait(0.02):
                    return

    with _lock:
        _live.add(proc)
        _descendants[proc] = known
        if process_tag is not None:
            _tags[proc] = process_tag
    watcher = Thread(target=watch_tree, name="caliper-process-tree", daemon=True)
    watcher.start()
    try:
        if cancel_if_requested and requested():
            kill(proc)
        yield proc
    finally:
        stopped.set()
        watcher.join()
        with _lock:
            _live.discard(proc)
            _descendants.pop(proc, None)
            _tags.pop(proc, None)


def was_killed(proc: Popen) -> bool:
    with _lock:
        return proc in _killed


def _kill_procs(procs: Iterable[psutil.Process]) -> None:
    for child in procs:
        with suppress(psutil.NoSuchProcess, psutil.AccessDenied):
            child.kill()


def kill(proc: Popen) -> None:
    with _lock:
        descendants, tag = set(_descendants.get(proc, ())), _tags.get(proc)
    with suppress(psutil.Error):
        descendants.update(psutil.Process(proc.pid).children(recursive=True))
    if tag is not None:
        descendants.update(c for c in _tagged_processes(tag) if c.pid != proc.pid)
    descendants = {c for c in descendants if c.is_running()}
    finished = proc.poll() is not None
    if finished and not descendants:
        return
    if not finished:
        with _lock:
            _killed.add(proc)
    _kill_procs(descendants)
    with suppress(OSError):
        if hasattr(os, "killpg"):
            os.killpg(proc.pid, signal.SIGKILL)
        else:  # pragma: no cover - posix-only project, kept honest anyway
            proc.kill()
    psutil.wait_procs(list(descendants), timeout=1)
    if tag is not None:
        _kill_procs(c for c in _tagged_processes(tag) if c.pid != proc.pid)


def _tagged_processes(tag: str) -> set[psutil.Process]:
    matches: set[psutil.Process] = set()
    for child in psutil.process_iter():
        with suppress(psutil.NoSuchProcess, psutil.AccessDenied):
            if child.environ().get(PROCESS_TAG) == tag:
                matches.add(child)
    return matches


def cancel_synchronous_io(reader: Thread) -> None:
    if reader.native_id is None or sys.platform != "win32":
        return
    import ctypes
    from ctypes import wintypes as wt

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.OpenThread.argtypes = (wt.DWORD, wt.BOOL, wt.DWORD)
    k32.OpenThread.restype = wt.HANDLE
    k32.CancelSynchronousIo.argtypes = k32.CloseHandle.argtypes = (wt.HANDLE,)
    k32.CancelSynchronousIo.restype = k32.CloseHandle.restype = wt.BOOL
    if handle := k32.OpenThread(0x0001, False, reader.native_id):
        try:
            k32.CancelSynchronousIo(handle)
        finally:
            k32.CloseHandle(handle)
