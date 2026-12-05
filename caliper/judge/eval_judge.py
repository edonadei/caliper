from __future__ import annotations

import hashlib
import json
import time
from collections.abc import Sequence
from pathlib import Path

from caliper.backends import DEFAULT_BACKEND
from caliper.harness import get_harness
from caliper.harness.base import ConversationTurn, HarnessBackend
from caliper.judge.base import Judge, JudgeResult, PromptBackend
from caliper.schema import spec
from caliper.schema.results import TranscriptTurn
from caliper.workdir import AttemptWorkdir, StepPhase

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
            inp = (
                json.dumps(turn.tool_input, ensure_ascii=False)
                if turn.tool_input
                else ""
            )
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
        lines: list[str] = []
        for turn in history:
            if turn.user is not None:
                lines.append(f"[user] {turn.user}")
            else:
                if turn.assistant:
                    lines.append(f"[assistant] {turn.assistant}")
                for call in turn.shell:
                    lines.append(f"[tool_use: shell] {call.run}")
                    lines.append(f"[tool_result] {call.output[:2000]}")
        prior = (
            "\n<prior_context>\nEarlier turns of this conversation, written by the "
            "eval author, not the agent's. Use them as context; grade only the "
            "transcript below.\n" + "\n".join(lines) + "\n</prior_context>\n"
        )
    return (
        f"{_SYSTEM}\n\n<expectation>\n{expect}\n</expectation>\n{prior}\n"
        f"<request>\n{request}\n</request>\n\n"
        f"<transcript>\n{_format_transcript(transcript)}\n</transcript>\n\n"
        "Evaluate the transcript. Respond with JSON.\n"
    )


def _prompt_version() -> str:
    Turn, Call = spec.PlantedTurn, spec.PlantedShellCall
    probe = [
        TranscriptTurn(role="user", content="question"),
        TranscriptTurn(role="assistant", content="answer"),
        TranscriptTurn(
            role="tool_use", content="", tool_name="Write", tool_input={"path": "é"}
        ),
        TranscriptTurn(role="tool_result", content="", tool_output="x" * 100_000),
        TranscriptTurn(role="tool_result", content=""),
    ]
    hist = [
        Turn(user="question"),
        Turn(assistant="looking", shell=[Call(run="ls", output="x" * 100_000)]),
        Turn(assistant="", shell=[Call(run="pwd", output="/")]),
    ]
    rendered = (
        render_judge_prompt("expectation", "request", probe)
        + render_judge_prompt("expectation", "request", [])
        + render_judge_prompt("expectation", "request", [], hist)
    )
    return hashlib.sha256(rendered.encode()).hexdigest()[:12]


JUDGE_PROMPT_VERSION = _prompt_version()


def _run_script(
    code: str, workdir: AttemptWorkdir, phase: StepPhase
) -> tuple[bool | None, str]:
    step = workdir.run_python(phase, code)
    if step.timed_out_after is not None:
        return None, f"{phase} timed out after {step.timed_out_after}s"
    return (True, "") if step.ok else (False, step.output[-500:])


def _parse_verdict(
    raw: str, workdir: AttemptWorkdir
) -> tuple[bool | None, str, str | None]:
    raw = raw.strip()
    if raw.startswith("```"):
        raw = "\n".join(
            ln for ln in raw.splitlines() if not ln.startswith("```")
        ).strip()
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        return None, f"Judge returned unparseable response: {raw[:200]}", None
    if not isinstance(data, dict):
        return None, f"Judge returned a non-object: {raw[:200]}", None
    mode, reason = data.get("mode", "verdict"), str(data.get("reasoning", ""))
    if mode == "script":
        code = data.get("code", "")
        if not isinstance(code, str):
            return None, f"Judge returned non-string code: {code!r}", None
        if not code.strip():
            return None, "Judge returned empty script", None
        passed, ev = _run_script(code, workdir, "check")
        return passed, f"{reason} | script: {'ok' if passed else ev}", code
    if mode != "verdict":
        return None, f"Judge returned unknown mode: {mode!r}", None
    if not isinstance(passed := data.get("passed"), bool):
        return None, f"Judge verdict has no boolean 'passed': {passed!r}", None
    return passed, reason, None


class EvalJudge(Judge):
    """Universal judge: runs the static assert and/or an LLM autorater (docs/adr/0001)."""

    prompt_version = JUDGE_PROMPT_VERSION

    def __init__(
        self,
        backend: str = DEFAULT_BACKEND,
        model: str | None = None,
        effort: str | None = None,
        *,
        harness: PromptBackend | None = None,
    ) -> None:
        self.backend, self.model = backend, model
        self.effort, self._harness = effort, harness

    def _prompt_harness(self) -> PromptBackend | None:
        if self._harness is None:
            try:
                self._harness = get_harness(self.backend, self.model, self.effort)
            except ValueError:
                return None
        return self._harness

    def cli_version(self) -> str | None:
        harness = self._prompt_harness()
        return (
            harness.cli_version(prompt=True)
            if isinstance(harness, HarnessBackend)
            else None
        )

    def evaluate(
        self,
        task: spec.TaskSpec,
        transcript: list[ConversationTurn],
        workdir: AttemptWorkdir,
        history: list[spec.PlantedTurn] | None = None,
    ) -> JudgeResult:
        assert_ok = assert_ev = None
        if task.assert_script:
            path = spec.assert_script_path(task.assert_script, Path(workdir.spec_dir))
            if path is not None and not path.is_file():
                assert_ok, assert_ev = False, f"assert script not found: {path}"
            else:
                code = path.read_text() if path else task.assert_script.strip()
                assert_ok, assert_ev = _run_script(code, workdir, "assert")

        auto_ok = auto_reason = auto_script = resolved = auto_secs = None
        if task.expect:
            if (harness := self._prompt_harness()) is None:
                auto_reason = f"Unknown judge backend: {self.backend!r}"
            else:
                # Timed around the model call in the attempt workdir (docs/adr/0046, 0030).
                prompt = render_judge_prompt(
                    task.expect, task.prompt, transcript, history
                )
                started = time.monotonic()
                res = harness.run_prompt(prompt, cwd=workdir.path, timeout=60)
                elapsed = time.monotonic() - started
                auto_secs = elapsed if res.seconds is None else res.seconds
                resolved = res.resolved_model
                if res.error:
                    auto_reason = res.error
                else:
                    auto_ok, auto_reason, auto_script = _parse_verdict(
                        res.text, workdir
                    )

        # Rule B (docs/adr/0001): only checks that produced a verdict count.
        checks = [c for c in (assert_ok, auto_ok) if c is not None]
        return JudgeResult(
            passed=bool(checks) and all(checks),
            assert_passed=assert_ok,
            assert_evidence=assert_ev,
            autorater_passed=auto_ok,
            autorater_reasoning=auto_reason,
            errored=not checks,
            resolved_model=resolved,
            autorater_seconds=auto_secs,
            autorater_script=auto_script,
        )
