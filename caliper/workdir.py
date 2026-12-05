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

from caliper import cancel

_STEP_TIMEOUTS = {"setup": 600, "cleanup": 600, "assert": 30, "check": 30}


class StepCancelled(Exception): ...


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
        if self._root:
            shutil.rmtree(self._root, ignore_errors=True)

    @property
    def home(self) -> str:
        if self._root is None:
            raise RuntimeError("AttemptWorkdir used outside its `with` block")
        return str(self._root)

    @property
    def path(self) -> str:
        return str(Path(self.home) / "work")

    def run_shell(self, phase: str, cmd: str) -> StepResult:
        return self._run(phase, cmd, shell=True)

    def run_python(self, phase: str, code: str) -> StepResult:
        script = Path(self.home) / f"step-{uuid.uuid4().hex}.py"
        script.write_text(code, encoding="utf-8")
        try:
            return self._run(phase, [sys.executable, str(script)], shell=False)
        finally:
            script.unlink(missing_ok=True)

    def _run(self, phase: str, args: str | list[str], *, shell: bool):
        limit, tag = _STEP_TIMEOUTS[phase], uuid.uuid4().hex
        env = os.environ | {
            "CALIPER_WORKDIR": self.path,
            "CALIPER_SPEC_DIR": self.spec_dir,
            cancel.PROCESS_TAG: tag,
        }
        if not shell:
            env.pop("PYTHONOPTIMIZE", None)
        tail = bytearray()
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
            finished = _drain(proc, tail, time.monotonic() + limit)
            if not finished:
                cancel.kill(proc)
                proc.wait()
        output = tail.decode("utf-8", errors="replace").strip()
        if finished:
            if cancel.was_killed(proc):
                raise StepCancelled(phase)
            return StepResult(proc.returncode, output)
        note = f"[caliper: {phase} timed out after {limit}s]"
        return StepResult(proc.returncode, f"{output}\n{note}".lstrip("\n"), limit)


def _drain(proc: Popen[bytes], tail: bytearray, deadline: float) -> bool:
    assert proc.stdout is not None
    fd = proc.stdout.fileno()

    def read_chunk() -> bool:
        if chunk := os.read(fd, 8192):
            tail.extend(chunk)
            del tail[:-16000]
        return bool(chunk)

    if os.name == "nt":
        stopped = Event()

        def pump() -> None:
            with suppress(OSError):
                while not stopped.is_set() and read_chunk():
                    pass

        reader = Thread(target=pump, name="caliper-hook-output", daemon=True)
        reader.start()
        finished = False
        with suppress(TimeoutExpired):
            proc.wait(timeout=max(0.0, deadline - time.monotonic()))
            finished = True
        if not finished:
            cancel.kill(proc)
            proc.wait()
        reader.join(timeout=0.1)
        if reader.is_alive():
            stopped.set()
            cancel.cancel_synchronous_io(reader)
            proc.stdout.close()
            reader.join(timeout=1)
            if reader.is_alive():
                raise RuntimeError("Could not stop lifecycle hook output reader")
        return finished

    while proc.poll() is None:
        if time.monotonic() > deadline:
            return False
        if select.select([fd], [], [], 0.1)[0] and not read_chunk():
            with suppress(TimeoutExpired):
                proc.wait(timeout=max(0.0, deadline - time.monotonic()))
                break
            return False
    for _ in range(128):
        if not select.select([fd], [], [], 0)[0] or not read_chunk():
            break
    return True
