"""Write planted history as a resumable CLI session (docs/adr/0036)."""

from __future__ import annotations

import json
import os
import uuid
from abc import ABC, abstractmethod
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import TYPE_CHECKING

from caliper.skills import declared_slash_command, skill_body

if TYPE_CHECKING:
    from caliper.harness.base import RunContext
    from caliper.schema.spec import PlantedShellCall


@dataclass(frozen=True)
class Session:
    id: str
    cwd: str
    config_dir: Path
    now: datetime
    timestamp: str
    stamp: str
    millis: int


@dataclass(frozen=True)
class PlantedSkill:
    name: str
    args: str
    skill_md: Path

    @property
    def text(self) -> str:
        return self.skill_md.read_text(encoding="utf-8")

    @property
    def body(self) -> str:
        return skill_body(self.text)


@dataclass(frozen=True)
class PlantedSession:
    id: str
    path: Path


class SessionFormat(ABC):
    """Backend declaration of its resumable session file (docs/adr/0020)."""

    call_prefix: str = "call_planted"

    @abstractmethod
    def path(self, sess: Session) -> Path: ...
    @abstractmethod
    def user(self, text: str) -> list[dict]: ...
    @abstractmethod
    def skill(self, skill: PlantedSkill) -> list[dict]: ...
    @abstractmethod
    def assistant(
        self, text: str | None, calls: list[tuple[str, PlantedShellCall]]
    ) -> list[dict]: ...
    @abstractmethod
    def envelope(self, msg: dict, prev: dict | None, sess: Session) -> dict: ...

    def session_id(self, now: datetime) -> str:
        return str(uuid.uuid4())

    def header(self, sess: Session) -> dict | None:
        return None

    def render(self, lines: list[dict]) -> str:
        return "".join(json.dumps(line) + "\n" for line in lines)

    def plant(
        self, ctx: RunContext, config_home: Path, skills_root: Path
    ) -> PlantedSession:
        now, cwd = datetime.now(timezone.utc), os.path.realpath(ctx.workdir)
        ts = now.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"
        stamp, ms = now.strftime("%Y-%m-%dT%H-%M-%S"), int(now.timestamp() * 1000)
        sess = Session(self.session_id(now), cwd, config_home, now, ts, stamp, ms)
        msgs: list[dict] = []
        for idx, turn in enumerate(ctx.history or ()):
            if turn.user is None:
                pfx = f"{self.call_prefix}_{idx}"
                calls = [(f"{pfx}_{i}", c) for i, c in enumerate(turn.shell)]
                msgs += self.assistant(turn.assistant, calls)
            elif cmd := declared_slash_command(turn, ctx.skill_refs):
                md = skills_root / cmd[0] / "SKILL.md"
                msgs += self.skill(PlantedSkill(cmd[0], cmd[1], md))
            else:
                msgs += self.user(turn.user)
        lines: list[dict] = []
        for msg in msgs:
            lines.append(self.envelope(msg, lines[-1] if lines else None, sess))
        if (hdr := self.header(sess)) is not None:
            lines.insert(0, hdr)
        path = self.path(sess)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(self.render(lines), encoding="utf-8")
        return PlantedSession(sess.id, path)
