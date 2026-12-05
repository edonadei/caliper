from __future__ import annotations

from dataclasses import dataclass
from typing import Protocol

from caliper.harness.base import ConversationTurn
from caliper.schema.spec import PlantedTurn, TaskSpec
from caliper.workdir import AttemptWorkdir


@dataclass
class JudgeResult:
    passed: bool
    assert_passed: bool | None = None
    assert_evidence: str | None = None
    autorater_passed: bool | None = None
    autorater_reasoning: str | None = None
    errored: bool = False
    resolved_model: str | None = None
    autorater_seconds: float | None = None
    autorater_script: str | None = None


class Judge(Protocol):
    backend: str
    model: str | None
    effort: str | None
    prompt_version: str | None

    def cli_version(self) -> str | None: ...
    def evaluate(
        self,
        task: TaskSpec,
        transcript: list[ConversationTurn],
        workdir: AttemptWorkdir,
        history: list[PlantedTurn] | None = None,
    ) -> JudgeResult: ...
