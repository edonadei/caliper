"""Contain a suspended Windows MCP launcher and all of its children in a job."""

from __future__ import annotations

import ctypes
import subprocess
import sys
import time
from ctypes import wintypes as wt

import psutil

CREATE_SUSPENDED = 0x00000004

if sys.platform == "win32":
    _k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    for _name, _args, _res in (
        ("CreateJobObjectW", (wt.LPVOID, wt.LPCWSTR), wt.HANDLE),
        ("AssignProcessToJobObject", (wt.HANDLE, wt.HANDLE), wt.BOOL),
        ("TerminateJobObject", (wt.HANDLE, wt.UINT), wt.BOOL),
        ("OpenThread", (wt.DWORD, wt.BOOL, wt.DWORD), wt.HANDLE),
        ("ResumeThread", (wt.HANDLE,), wt.DWORD),
        ("CloseHandle", (wt.HANDLE,), wt.BOOL),
        (
            "QueryInformationJobObject",
            (wt.HANDLE, ctypes.c_int, wt.LPVOID, wt.DWORD, wt.LPDWORD),
            wt.BOOL,
        ),
    ):
        _fn = getattr(_k32, _name)
        _fn.argtypes, _fn.restype = _args, _res


class _BasicAccounting(ctypes.Structure):
    _fields_ = [
        *((f"time_{i}", wt.LARGE_INTEGER) for i in range(4)),
        *(
            (n, wt.DWORD)
            for n in ("PageFaults", "Total", "ActiveProcesses", "Terminated")
        ),
    ]


def _check(value: int, bad: int | None = None) -> int:
    if sys.platform == "win32" and (value == bad if bad is not None else not value):
        raise ctypes.WinError(ctypes.get_last_error())
    return value


def assign_and_resume(process: subprocess.Popen) -> int:
    """Assign before the launcher can start children, then resume its thread."""
    if sys.platform != "win32":
        return 0
    job = _check(_k32.CreateJobObjectW(None, None))
    try:
        handle = int(getattr(process, "_handle"))  # noqa: B009 - Windows-only CPython attribute
        _check(_k32.AssignProcessToJobObject(job, handle))
        threads = psutil.Process(process.pid).threads()
        if not threads:
            raise OSError("suspended MCP launcher has no thread to resume")
        thread = _check(_k32.OpenThread(0x0002, False, threads[0].id))
        try:
            _check(_k32.ResumeThread(thread), bad=0xFFFFFFFF)
        finally:
            _k32.CloseHandle(thread)
        return job
    except Exception:
        close(job)
        raise


def close(job: int, timeout: float = 2.0) -> None:
    """End every process in the job and wait up to ``timeout`` for exit."""
    if sys.platform != "win32":
        return
    try:
        _check(_k32.TerminateJobObject(job, 1))
        deadline, info = time.monotonic() + timeout, _BasicAccounting()
        while (
            time.monotonic() < deadline
            and _k32.QueryInformationJobObject(
                job, 1, ctypes.byref(info), ctypes.sizeof(info), None
            )
            and info.ActiveProcesses
        ):
            time.sleep(0.01)
    finally:
        _k32.CloseHandle(job)
