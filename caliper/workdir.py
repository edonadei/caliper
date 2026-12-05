"""Fresh per-attempt workdir and step runner (docs/adr/0029, docs/adr/0046)."""

from __future__ import annotations

import os
import select
import shutil
import sys
import tempfile
import time
import uuid
from contextlib import suppress
from dataclasses import dataclass
from pathlib import Path
from subprocess import PIPE, STDOUT, Popen, TimeoutExpired
from threading import Event, Thread
from typing import Literal

from caliper import cancel

WORKDIR_ENV = "CALIPER_WORKDIR"
SPEC_DIR_ENV = "CALIPER_SPEC_DIR"
StepPhase = Literal["setup", "assert", "check", "cleanup"]

_STEP_TIMEOUTS = {"setup": 600, "cleanup": 600, "assert": 30, "check": 30}
_OUTPUT_TAIL = 16000


class StepCancelled(Exception):
    pass


@dataclass(frozen=True)
class StepResult:
    exit_code: int
    output: str
    timed_out_after: int | None = None

    @property
    def ok(self) -> bool:
        return self.exit_code == 0 and self.timed_out_after is None


class AttemptWorkdir:
    def __init__(self, spec_dir: str | Path) -> None:
        self.spec_dir = str(Path(spec_dir).resolve())
        self._root: Path | None = None

    def __enter__(self) -> AttemptWorkdir:
        self._root = Path(tempfile.mkdtemp(prefix="caliper-"))
        (self._root / "work").mkdir()
        return self

    def __exit__(self, *exc: object) -> None:
        if self._root is not None:
            shutil.rmtree(self._root, ignore_errors=True)

    @property
    def home(self) -> str:
        if self._root is None:
            raise RuntimeError("AttemptWorkdir used outside its `with` block")
        return str(self._root)

    @property
    def path(self) -> str:
        return str(Path(self.home) / "work")

    def run_shell(self, phase: StepPhase, cmd: str) -> StepResult:
        return self._run(phase, cmd, shell=True)

    def run_python(self, phase: StepPhase, code: str) -> StepResult:
        script = Path(self.home) / f"step-{uuid.uuid4().hex}.py"
        script.write_text(code, encoding="utf-8")
        try:
            return self._run(phase, [sys.executable, str(script)], shell=False)
        finally:
            script.unlink(missing_ok=True)

    def _run(
        self, phase: StepPhase, args: str | list[str], *, shell: bool
    ) -> StepResult:
        limit, tag = _STEP_TIMEOUTS[phase], uuid.uuid4().hex
        env = os.environ | {
            WORKDIR_ENV: self.path,
            SPEC_DIR_ENV: self.spec_dir,
            cancel.PROCESS_TAG: tag,
        }
        if not shell:
            env.pop("PYTHONOPTIMIZE", None)
        tail = bytearray()

        def keep(chunk: bytes) -> None:
            tail.extend(chunk)
            del tail[:-_OUTPUT_TAIL]

        with (
            Popen(
                args,
                shell=shell,
                cwd=self.path,
                env=env,
                stdout=PIPE,
                stderr=STDOUT,
                start_new_session=True,
            ) as proc,
            cancel.track(proc, cancel_if_requested=phase != "cleanup", process_tag=tag),
        ):
            assert proc.stdout is not None
            drain = _drain_windows if os.name == "nt" else _drain_posix
            finished = drain(proc, proc.stdout.fileno(), keep, time.monotonic() + limit)
            if not finished:
                cancel.kill(proc)
                proc.wait()
        if finished and cancel.was_killed(proc):
            raise StepCancelled(phase)
        output = tail.decode("utf-8", errors="replace").strip()
        if not finished:
            marker = f"[caliper: {phase} timed out after {limit}s]"
            output = f"{output}\n{marker}" if output else marker
        return StepResult(proc.returncode, output, None if finished else limit)


def _drain_posix(proc: Popen, fd: int, keep, deadline: float) -> bool:
    while proc.poll() is None:
        if time.monotonic() > deadline:
            return False
        if select.select([fd], [], [], 0.1)[0]:
            if chunk := os.read(fd, 8192):
                keep(chunk)
            else:
                try:
                    proc.wait(timeout=max(0.0, deadline - time.monotonic()))
                    break
                except TimeoutExpired:
                    return False
    for _ in range(128):
        if not select.select([fd], [], [], 0)[0] or not (chunk := os.read(fd, 8192)):
            break
        keep(chunk)
    return True


def _drain_windows(proc: Popen, fd: int, keep, deadline: float) -> bool:
    stopped = Event()

    def drain() -> None:
        with suppress(OSError):
            while not stopped.is_set() and (chunk := os.read(fd, 8192)):
                keep(chunk)

    reader = Thread(target=drain, name="caliper-hook-output", daemon=True)
    reader.start()
    finished = True
    try:
        proc.wait(timeout=max(0.0, deadline - time.monotonic()))
    except TimeoutExpired:
        cancel.kill(proc)
        proc.wait()
        finished = False
    reader.join(timeout=0.1)
    if reader.is_alive():
        stopped.set()
        cancel.cancel_synchronous_io(reader)
        assert proc.stdout is not None
        proc.stdout.close()
        reader.join(timeout=1)
        if reader.is_alive():
            raise RuntimeError("Could not stop lifecycle hook output reader")
    return finished
