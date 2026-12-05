from __future__ import annotations

import hashlib
import json
import time
from collections.abc import Sequence
from contextlib import suppress
from dataclasses import dataclass, field
from pathlib import Path

from caliper.backends import DEFAULT_BACKEND
from caliper.harness import get_harness
from caliper.harness.base import ConversationTurn, HarnessBackend, json_dict
from caliper.judge.base import Judge, JudgeResult
from caliper.schema import spec
from caliper.schema.results import TranscriptTurn
from caliper.workdir import AttemptWorkdir

_SYSTEM = (
    "You are an evaluation judge for an AI assistant. You will be shown the user's "
    "request, the transcript of the assistant's attempt at it, and an expectation "
    "describing what success looks like.\n\n"
    "You have two response modes:\n\n"
    "1. **Direct verdict** — if you can tell from the transcript alone whether the "
    "expectation was met, respond with:\n"
    '   {"mode": "verdict", "passed": true|false, "reasoning": "<one or two sentences>"}\n\n'
    "2. **Assertion script** — if verifiable facts (files exist, output matches a "
    "pattern, a value equals something) would make your judgment more reliable, write "
    "a Python script that asserts those facts and respond with:\n"
    '   {"mode": "script", "code": "<python script>", "reasoning": "<why you chose this>"}\n\n'
    "The script must use `assert` statements. `assert` failure = task failed. "
    "The script runs with no extra imports beyond the standard library, in the "
    "directory the assistant worked in, so relative paths name the files it wrote.\n\n"
    "Respond with valid JSON only — no markdown fences, no extra text.\n"
)


def _format_transcript(turns: Sequence[ConversationTurn | TranscriptTurn]) -> str:
    lines: list[str] = []
    for turn in turns:
        if turn.role == "assistant":
            lines.append(f"[assistant] {turn.content}")
        elif turn.role == "tool_use":
            raw = turn.tool_input
            inp = json.dumps(raw, ensure_ascii=False) if raw else ""
            lines.append(f"[tool_use: {turn.tool_name}] {inp}")
        elif turn.role == "tool_result":
            lines.append(f"[tool_result] {(turn.tool_output or '')[:2000]}")
    return "\n".join(lines) or "(empty transcript)"


def render_judge_prompt(
    expect: str,
    request: str,
    transcript: Sequence[ConversationTurn | TranscriptTurn],
    history: Sequence[spec.PlantedTurn] | None = None,
) -> str:
    """Render the autorater prompt so saved runs can rebuild it (docs/adr/0036)."""
    prior = ""
    if history:
        out: list[str] = []
        for turn in history:
            if turn.user is not None:
                out.append(f"[user] {turn.user}")
                continue
            if turn.assistant:
                out.append(f"[assistant] {turn.assistant}")
            for call in turn.shell:
                out.append(f"[tool_use: shell] {call.run}")
                out.append(f"[tool_result] {call.output[:2000]}")
        prior = (
            "\n<prior_context>\nEarlier turns of this conversation, written by the "
            "eval author, not the agent's. Use them as context; grade only the "
            "transcript below.\n" + "\n".join(out) + "\n</prior_context>\n"
        )
    return (
        f"{_SYSTEM}\n\n<expectation>\n{expect}\n</expectation>\n{prior}\n"
        f"<request>\n{request}\n</request>\n\n"
        f"<transcript>\n{_format_transcript(transcript)}\n</transcript>\n\n"
        "Evaluate the transcript. Respond with JSON.\n"
    )


def _prompt_version() -> str:
    Turn, Call, Tr = spec.PlantedTurn, spec.PlantedShellCall, TranscriptTurn
    probe = [
        Tr(role="user", content="question"),
        Tr(role="assistant", content="answer"),
        Tr(role="tool_use", content="", tool_name="Write", tool_input={"path": "é"}),
        Tr(role="tool_result", content="", tool_output="x" * 100_000),
        Tr(role="tool_result", content=""),
    ]
    hist = [
        Turn(user="question"),
        Turn(assistant="looking", shell=[Call(run="ls", output="x" * 100_000)]),
        Turn(assistant="", shell=[Call(run="pwd", output="/")]),
    ]
    rendered = "".join(
        render_judge_prompt("expectation", "request", turns, h)
        for turns, h in ((probe, None), ([], None), ([], hist))
    )
    return hashlib.sha256(rendered.encode()).hexdigest()[:12]


JUDGE_PROMPT_VERSION = _prompt_version()


def _run_script(code: str, wd: AttemptWorkdir, phase: str) -> tuple[bool | None, str]:
    step = wd.run_python(phase, code)
    if step.timed_out_after is not None:
        return None, f"{phase} timed out after {step.timed_out_after}s"
    return (True, "") if step.ok else (False, step.output[-500:])


def _apply_verdict(raw: str, wd: AttemptWorkdir, out: JudgeResult) -> None:
    text = raw.strip()
    if text.startswith("```"):
        keep = [ln for ln in text.splitlines() if not ln.startswith("```")]
        text = "\n".join(keep).strip()
    out.autorater_reasoning = f"Judge returned malformed response: {text[:200]}"
    if data := json_dict(text):
        mode, why = data.get("mode", "verdict"), str(data.get("reasoning", ""))
        code = data.get("code")
        if mode == "script" and isinstance(code, str) and code.strip():
            ok, ev = _run_script(code, wd, "check")
            out.autorater_passed, out.autorater_script = ok, code
            out.autorater_reasoning = f"{why} | script: {'ok' if ok else ev}"
        elif mode == "verdict" and isinstance(ok := data.get("passed"), bool):
            out.autorater_passed, out.autorater_reasoning = ok, why


@dataclass
class EvalJudge(Judge):
    backend: str = DEFAULT_BACKEND
    model: str | None = None
    effort: str | None = None
    harness: HarnessBackend | None = field(default=None, kw_only=True, repr=False)
    prompt_version: str | None = field(default=JUDGE_PROMPT_VERSION, init=False)

    def _prompt_harness(self) -> HarnessBackend | None:
        if self.harness is None:
            with suppress(ValueError):
                self.harness = get_harness(self.backend, self.model, self.effort)
        return self.harness

    def cli_version(self) -> str | None:
        hb = self._prompt_harness()
        return hb.cli_version(prompt=True) if isinstance(hb, HarnessBackend) else None

    def evaluate(
        self,
        task: spec.TaskSpec,
        transcript: list[ConversationTurn],
        workdir: AttemptWorkdir,
        history: list[spec.PlantedTurn] | None = None,
    ) -> JudgeResult:
        out = JudgeResult(passed=False)
        if script := task.assert_script:
            path = spec.assert_script_path(script, Path(workdir.spec_dir))
            if path and not path.is_file():
                ok, ev = False, f"assert script not found: {path}"
            else:
                code = path.read_text(encoding="utf-8") if path else script.strip()
                ok, ev = _run_script(code, workdir, "assert")
            out.assert_passed, out.assert_evidence = ok, ev
        if task.expect and (harness := self._prompt_harness()) is None:
            out.autorater_reasoning = f"Unknown judge backend: {self.backend!r}"
        elif task.expect and harness is not None:
            prompt = render_judge_prompt(task.expect, task.prompt, transcript, history)
            started = time.monotonic()
            res = harness.run_prompt(prompt, cwd=workdir.path, timeout=60)
            elapsed = time.monotonic() - started
            out.autorater_seconds = elapsed if res.seconds is None else res.seconds
            out.resolved_model = res.resolved_model
            if res.error:
                out.autorater_reasoning = res.error
            else:
                _apply_verdict(res.text, workdir, out)
        checks = [c for c in (out.assert_passed, out.autorater_passed) if c is not None]
        out.passed, out.errored = bool(checks) and all(checks), not checks
        return out
