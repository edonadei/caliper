"""EvalJudge behavior plus the per-backend bare-prompt path.

The autorater rides the backend seam's ``run_prompt`` half, so every backend's
judge path is mocked at the single spawn chokepoint
(``caliper.harness.base.subprocess.run``) rather than per judge module.
"""

from __future__ import annotations

import json
import subprocess
from dataclasses import asdict
from pathlib import Path
from types import SimpleNamespace

import pytest
from conftest import patch_cli_calls

from caliper.harness.base import (
    CliHarness,
    ConversationTurn,
    HarnessConfigurationError,
    LoginRequired,
    ProcessResult,
    PromptResult,
)
from caliper.harness.claude_code import NO_ACCOUNT_CONTENT
from caliper.harness.codex import CodexHarness, _extract_codex_error
from caliper.harness.hermes import HermesHarness
from caliper.harness.pi import JUDGE_FLAGS, PiHarness
from caliper.judge import EvalJudge, eval_judge, render_judge_prompt
from caliper.schema.results import TranscriptTurn
from caliper.schema.spec import TaskSpec
from caliper.workdir import _STEP_TIMEOUTS, StepCancelled


def _task(**overrides) -> TaskSpec:
    fields = {"id": "t1", "name": "t", "prompt": "p", "expect": "says ok"}
    fields.update(overrides)
    return TaskSpec(**fields)


def _spawn(monkeypatch, stdout: str = "", returncode: int = 0, stderr: str = ""):
    """Patch the CLI spawn chokepoint; returns the recorded (cmd, kwargs) calls."""
    calls: list[tuple[list[str], dict]] = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        return subprocess.CompletedProcess(
            cmd, returncode, stdout=stdout, stderr=stderr
        )

    patch_cli_calls(monkeypatch, fake_run)
    return calls


class ScriptedPrompt:
    """Answers the autorater's one prompt, and remembers being asked."""

    def __init__(self, result: PromptResult) -> None:
        self.result = result
        self.calls = 0
        self.prompts: list[str] = []

    def run_prompt(self, prompt, *, model=None, cwd, timeout=60) -> PromptResult:
        self.calls += 1
        self.prompts.append(prompt)
        return self.result


def _verdict(passed: bool, model: str | None = None) -> ScriptedPrompt:
    text = json.dumps({"mode": "verdict", "passed": passed, "reasoning": "LLM says so"})
    return ScriptedPrompt(PromptResult(text=text, resolved_model=model))


def _flaky() -> ScriptedPrompt:
    return ScriptedPrompt(PromptResult(text="", error="judge flaked"))


# --- EvalJudge check-combination rules (backend-agnostic) -------------------


def test_eval_judge_expect_only_calls_llm(attempt_workdir) -> None:
    judge = EvalJudge(
        backend="codex", model="test-model", harness=_verdict(True, "test-model")
    )
    result = judge.evaluate(
        task=_task(expect="should say hello"),
        transcript=[ConversationTurn(role="assistant", content="hello")],
        workdir=attempt_workdir,
    )

    assert result.passed is True
    assert result.assert_passed is None
    assert result.autorater_passed is True
    assert result.resolved_model == "test-model"


def test_judge_input_can_be_rebuilt_from_the_saved_transcript(attempt_workdir) -> None:
    """The prompt a saved run's judge saw is re-renderable from what it stores."""
    turns = [
        ConversationTurn(role="assistant", content="writing it"),
        ConversationTurn(
            role="tool_use", content="", tool_name="Write", tool_input={"path": "a.txt"}
        ),
        ConversationTurn(role="tool_result", content="", tool_output="x" * 3000),
        ConversationTurn(role="assistant", content="done"),
    ]
    backend = _verdict(True)

    EvalJudge(backend="codex", harness=backend).evaluate(
        task=_task(expect="writes a.txt"),
        transcript=turns,
        workdir=attempt_workdir,
    )

    saved = [TranscriptTurn(**asdict(t)) for t in turns]
    assert backend.prompts == [render_judge_prompt("writes a.txt", "p", saved)]


def test_the_judge_reads_the_request_it_grades_against(attempt_workdir) -> None:
    """ "Answers the question" can't be graded without the question.

    The request reaches the judge from the task, not the transcript: no backend
    but hermes records the user turn, so reading it there would make the
    judge's input depend on the backend.
    """
    backend = _verdict(True)

    EvalJudge(backend="codex", harness=backend).evaluate(
        task=_task(
            prompt="What is the capital of France?",
            expect="Answers the user question correctly.",
        ),
        transcript=[ConversationTurn(role="assistant", content="Paris")],
        workdir=attempt_workdir,
    )

    assert (
        "<request>\nWhat is the capital of France?\n</request>" in (backend.prompts[0])
    )


def test_prompt_version_moves_when_transcript_formatting_changes(monkeypatch) -> None:
    """Not only the templates: the formatting decides the judge's input too."""
    from caliper.judge import eval_judge

    assert eval_judge._prompt_version() == eval_judge.JUDGE_PROMPT_VERSION
    original = eval_judge._format_transcript

    def longer_cut(turns):
        return original(turns) + "x" * 1000

    monkeypatch.setattr(eval_judge, "_format_transcript", longer_cut)

    assert eval_judge._prompt_version() != eval_judge.JUDGE_PROMPT_VERSION


def _script(code: str) -> ScriptedPrompt:
    text = json.dumps({"mode": "script", "code": code, "reasoning": "check the file"})
    return ScriptedPrompt(PromptResult(text=text))


@pytest.mark.parametrize("code", ["assert True", "assert False, 'missing'"])
def test_script_mode_keeps_the_autorater_script(code, attempt_workdir) -> None:
    """Kept pass or fail: the workdir it asserted on does not outlive the attempt."""
    result = EvalJudge(backend="codex", harness=_script(code)).evaluate(
        task=_task(), transcript=[], workdir=attempt_workdir
    )

    assert result.autorater_script == code


def test_direct_verdict_has_no_autorater_script(attempt_workdir) -> None:
    result = EvalJudge(backend="codex", harness=_verdict(True)).evaluate(
        task=_task(), transcript=[], workdir=attempt_workdir
    )

    assert result.autorater_script is None


def test_eval_judge_assert_only_runs_script_no_llm(tmp_path, attempt_workdir) -> None:
    judge = EvalJudge(backend="codex")
    result = judge.evaluate(
        task=_task(expect=None, assert_script="assert 1 == 1"),
        transcript=[],
        workdir=attempt_workdir,
    )

    assert result.passed is True
    assert result.assert_passed is True
    assert result.autorater_passed is None


def test_eval_judge_assert_failure_makes_overall_fail(
    tmp_path, attempt_workdir
) -> None:
    judge = EvalJudge(backend="codex")
    result = judge.evaluate(
        task=_task(expect=None, assert_script="assert False, 'nope'"),
        transcript=[],
        workdir=attempt_workdir,
    )

    assert result.passed is False
    assert result.assert_passed is False


def test_eval_judge_both_checks_must_pass(attempt_workdir) -> None:
    judge = EvalJudge(backend="codex", harness=_verdict(True))
    result = judge.evaluate(
        task=_task(expect="pass", assert_script="assert False, 'script fails'"),
        transcript=[],
        workdir=attempt_workdir,
    )

    assert result.passed is False
    assert result.autorater_passed is True
    assert result.assert_passed is False


def test_errored_autorater_dropped_when_assert_passes(attempt_workdir) -> None:
    # Rule B: a surviving assert verdict stands; the errored autorater is dropped.
    judge = EvalJudge(backend="codex", harness=_flaky())
    result = judge.evaluate(
        task=_task(expect="x", assert_script="assert True"),
        transcript=[],
        workdir=attempt_workdir,
    )
    assert result.errored is False
    assert result.passed is True
    assert result.autorater_passed is None


def test_errored_autorater_does_not_override_failing_assert(attempt_workdir) -> None:
    judge = EvalJudge(backend="codex", harness=_flaky())
    result = judge.evaluate(
        task=_task(expect="x", assert_script="assert False"),
        transcript=[],
        workdir=attempt_workdir,
    )
    assert result.errored is False  # assert gave a real (failing) verdict
    assert result.passed is False


def test_judge_error_when_only_check_errors(attempt_workdir) -> None:
    # expect-only task whose autorater flakes: no verdict survives -> errored.
    judge = EvalJudge(backend="codex", harness=_flaky())
    result = judge.evaluate(
        task=_task(expect="x"),
        transcript=[],
        workdir=attempt_workdir,
    )
    assert result.errored is True
    assert result.passed is False


_MALFORMED_ANSWERS = [
    '{"mode": "verdict", "passed": "false", "reasoning": "a string, not a bool"}',
    '{"mode": "verdict", "passed": 1}',
    '{"mode": "verdict", "reasoning": "no passed field"}',
    "{}",
    "[]",
    '"passed"',
    "null",
    '{"mode": "banana", "passed": true}',
    '{"mode": "script", "code": 42}',
    '{"mode": "script", "code": ["assert True"]}',
    '{"mode": "script", "code": ""}',
    '{"mode": "script", "code": "   "}',
    '{"mode": "script", "code": "\\n\\t\\n"}',
]


@pytest.mark.parametrize("answer", _MALFORMED_ANSWERS)
def test_malformed_judge_answer_is_no_verdict(answer, attempt_workdir) -> None:
    """Valid JSON is not a verdict: anything off the two modes' shapes errors."""
    judge = EvalJudge(backend="codex", harness=ScriptedPrompt(PromptResult(answer)))
    result = judge.evaluate(task=_task(), transcript=[], workdir=attempt_workdir)

    assert (result.passed, result.errored) == (False, True)
    assert result.autorater_passed is None


@pytest.mark.parametrize("answer", _MALFORMED_ANSWERS)
def test_static_assert_survives_a_malformed_judge_answer(
    answer, attempt_workdir
) -> None:
    """Rule B: the assert's verdict stands when the autorater gives none."""
    judge = EvalJudge(backend="codex", harness=ScriptedPrompt(PromptResult(answer)))
    result = judge.evaluate(
        task=_task(assert_script="assert True"), transcript=[], workdir=attempt_workdir
    )

    assert (result.passed, result.errored) == (True, False)
    assert result.autorater_passed is None


def test_verdict_without_a_mode_is_still_a_verdict(attempt_workdir) -> None:
    answer = '{"passed": true, "reasoning": "ok"}'
    judge = EvalJudge(backend="codex", harness=ScriptedPrompt(PromptResult(answer)))
    result = judge.evaluate(task=_task(), transcript=[], workdir=attempt_workdir)

    assert (result.passed, result.errored) == (True, False)


def test_unknown_judge_backend_errors(tmp_path, attempt_workdir) -> None:
    judge = EvalJudge(backend="not-a-backend")
    result = judge.evaluate(
        task=_task(),
        transcript=[],
        workdir=attempt_workdir,
    )
    assert result.errored is True
    assert "Unknown judge backend" in result.autorater_reasoning


# --- claude-code prompt path -------------------------------------------------


def test_eval_judge_claude_code_invokes_claude_cli(
    monkeypatch, tmp_path, attempt_workdir
) -> None:
    calls = _spawn(
        monkeypatch,
        stdout='{"mode": "verdict", "passed": true, "reasoning": "The transcript says hello."}',
    )

    result = EvalJudge(backend="claude", model="claude-test").evaluate(
        task=_task(expect="The assistant says hello."),
        transcript=[ConversationTurn(role="assistant", content="hello")],
        workdir=attempt_workdir,
    )

    assert result.passed is True
    assert result.autorater_passed is True
    assert result.autorater_reasoning == "The transcript says hello."

    cmd, kwargs = calls[0]
    assert cmd[:2] == ["claude", "-p"]
    assert "--output-format" in cmd
    # The judge must not see the account's claude.ai connectors (#129), nor its
    # synced skills and plugins: the isolated attempt's own switches.
    start = cmd.index(NO_ACCOUNT_CONTENT[0])
    assert tuple(cmd[start : start + len(NO_ACCOUNT_CONTENT)]) == NO_ACCOUNT_CONTENT
    assert cmd[cmd.index("--model") + 1] == "claude-test"
    assert "The assistant says hello." in cmd[-1]
    # The harness polls communicate() while enforcing the 60s deadline.
    assert 0 < kwargs["timeout"] <= 60


def test_eval_judge_claude_code_defers_to_cli_default_model(
    monkeypatch, tmp_path, attempt_workdir
) -> None:
    calls = _spawn(
        monkeypatch,
        stdout='{"mode": "verdict", "passed": true, "reasoning": "ok"}',
    )

    EvalJudge(backend="claude-code").evaluate(
        task=_task(),
        transcript=[ConversationTurn(role="assistant", content="ok")],
        workdir=attempt_workdir,
    )

    cmd, _kwargs = calls[0]
    assert "--model" not in cmd


def test_claude_judge_extracts_concrete_model_from_envelope(
    monkeypatch, tmp_path, attempt_workdir
) -> None:
    """The verdict lives in `.result`; the concrete model in `.modelUsage`."""
    envelope = {
        "type": "result",
        "result": '{"mode": "verdict", "passed": true, "reasoning": "ok"}',
        "modelUsage": {"claude-opus-4-8": {"inputTokens": 10, "outputTokens": 2}},
    }
    _spawn(monkeypatch, stdout=json.dumps(envelope))

    # No model requested → the judge should still record what Claude actually used.
    result = EvalJudge(backend="claude-code").evaluate(
        task=_task(),
        transcript=[ConversationTurn(role="assistant", content="ok")],
        workdir=attempt_workdir,
    )

    assert result.passed is True
    assert result.autorater_passed is True
    assert result.resolved_model == "claude-opus-4-8"


# --- codex prompt path --------------------------------------------------------


def _codex_cli_present(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex.cmd")
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    monkeypatch.delenv("CODEX_CLI_PATH", raising=False)


def test_codex_judge_uses_output_last_message(
    monkeypatch, tmp_path, attempt_workdir
) -> None:
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        output_path = cmd[cmd.index("--output-last-message") + 1]
        with Path(output_path).open("w") as f:
            json.dump(
                {
                    "mode": "verdict",
                    "passed": True,
                    "reasoning": "The transcript matches.",
                },
                f,
            )
        return subprocess.CompletedProcess(
            cmd, 0, stdout="noisy session log", stderr=""
        )

    _codex_cli_present(monkeypatch, tmp_path)
    patch_cli_calls(monkeypatch, fake_run)

    result = EvalJudge(backend="codex", model="test-model").evaluate(
        task=_task(expect="The assistant says hello."),
        transcript=[ConversationTurn(role="assistant", content="hello")],
        workdir=attempt_workdir,
    )

    assert result.passed is True
    assert result.errored is False
    assert result.autorater_reasoning == "The transcript matches."
    cmd, kwargs = calls[0]
    assert cmd[:2] == ["codex.cmd", "exec"]
    assert cmd[cmd.index("--model") + 1] == "test-model"
    assert cmd[-1] == "-"
    # The judge must not see the account's hosted connectors (#129).
    overrides = [cmd[i + 1] for i, arg in enumerate(cmd) if arg == "-c"]
    assert {"features.apps=false", "features.plugins=false"} <= set(overrides)
    assert "Respond with valid JSON only" in kwargs["input"]
    assert kwargs["cwd"] == attempt_workdir.path


def test_codex_missing_cli_errors(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: None)
    monkeypatch.setattr(
        "caliper.harness.codex.CODEX_APP_CLI", tmp_path / "missing-codex"
    )
    monkeypatch.delenv("CODEX_CLI_PATH", raising=False)

    result = CodexHarness().run_prompt("anything", cwd=str(tmp_path))

    assert result.error is not None
    assert "codex CLI not found" in result.error


def test_codex_judge_timeout_removes_its_output_file(monkeypatch, tmp_path) -> None:
    """The staged ``--output-last-message`` file is cleaned up on a timeout too.

    A timed-out call never reaches the reader that would otherwise consume and
    delete the file, so cleanup has to run regardless of how the call ended.
    """
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _name: "codex")
    monkeypatch.setattr("caliper.harness.codex.tempfile.tempdir", str(tmp_path))
    staged: list[Path] = []

    def timed_out(self, cmd, **kwargs):
        staged.append(Path(cmd[cmd.index("--output-last-message") + 1]))
        return ProcessResult(
            stdout="", stderr="timeout", returncode=124, timed_out=True
        )

    monkeypatch.setattr(CodexHarness, "_execute", timed_out)

    result = CodexHarness().run_prompt("anything", cwd=str(tmp_path), timeout=1)

    assert result.error is not None
    assert "timed out" in result.error
    assert staged
    assert not staged[0].exists()


def test_codex_judge_with_a_lapsed_login_stops_the_run(monkeypatch, tmp_path) -> None:
    _codex_cli_present(monkeypatch, tmp_path)
    _spawn(
        monkeypatch,
        returncode=1,
        stderr=(
            "OpenAI Codex v0.132.0\n"
            "ERROR: Your access token could not be refreshed. "
            "Please log out and sign in again.\n"
        ),
    )

    with pytest.raises(LoginRequired) as exc:
        CodexHarness().run_prompt("anything", cwd=str(tmp_path))

    message = str(exc.value)
    assert message.startswith("The codex judge cannot run.")
    assert "Your access token could not be refreshed." in message
    assert "Run `codex.cmd login`" in message
    # The binary caliper resolved, not whatever `codex` the shell finds first.
    assert exc.value.command == ["codex.cmd", "login"]


def test_codex_judge_prompt_echoed_on_stderr_is_not_a_login(
    monkeypatch, tmp_path
) -> None:
    # codex echoes the judge prompt to stderr; an answer about a 401 is not one.
    _codex_cli_present(monkeypatch, tmp_path)
    _spawn(
        monkeypatch,
        returncode=1,
        stderr=(
            "OpenAI Codex v0.132.0\n"
            "user\nThe middleware returns 401 Unauthorized when the API key is "
            "missing. Authentication works.\n"
            "ERROR: stream disconnected before completion\n"
        ),
    )

    result = CodexHarness().run_prompt("anything", cwd=str(tmp_path))

    assert result.error == ("codex judge failed: stream disconnected before completion")


def test_codex_judge_crash_does_not_read_the_echoed_prompt(
    monkeypatch, tmp_path
) -> None:
    # A crash prints no ERROR line of codex's own; the echoed answer has one.
    prompt = 'The agent said:\n{"error":{"message":"Incorrect API key provided"}}'
    _codex_cli_present(monkeypatch, tmp_path)
    _spawn(
        monkeypatch,
        returncode=101,
        stderr=f"OpenAI Codex v0.145.0\n--------\nuser\n{prompt}\n\nthread 'main' panicked\n",
    )

    result = CodexHarness().run_prompt(prompt, cwd=str(tmp_path))

    assert result.error == "codex judge exited 101"


def test_codex_judge_refused_model_is_not_a_login(monkeypatch, tmp_path) -> None:
    _codex_cli_present(monkeypatch, tmp_path)

    def fake_run(cmd, **kwargs):
        if cmd == ["codex.cmd", "--version"]:
            return subprocess.CompletedProcess(
                cmd, 0, stdout="codex-cli 0.155.0\n", stderr=""
            )
        return subprocess.CompletedProcess(
            cmd,
            1,
            stdout="",
            stderr=(
                'ERROR: {"type":"error","status":400,"error":{"type":'
                '"invalid_request_error","message":"The \'bad-model\' model is '
                'not supported when using Codex with a ChatGPT account."}}\n'
            ),
        )

    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError) as exc:
        CodexHarness().run_prompt("anything", cwd=str(tmp_path))

    message = str(exc.value)
    assert "Codex CLI cannot run the requested model" in message
    assert "codex login" not in message
    # A stale binary is the usual cause: name the one that ran, and the override.
    assert "Caliper ran codex.cmd (codex-cli 0.155.0)" in message
    assert "CODEX_CLI_PATH" in message
    # Leaving the model out is not a fix: the judge then reads config.toml's pin.
    assert "(no model)" not in message
    assert "can come from your Codex config" in message
    assert "`--judge-model codex:<model>`" in message
    assert "`--model codex" not in message


def test_a_cancelled_judge_call_is_not_a_verdict(monkeypatch, tmp_path) -> None:
    # The run's cancellation killed the judge: it saw nothing, so no judge_error.
    _codex_cli_present(monkeypatch, tmp_path)
    monkeypatch.setattr(
        CliHarness,
        "_execute",
        lambda self, *a, **k: ProcessResult("", "", -9, False, cancelled=True),
    )

    with pytest.raises(StepCancelled):
        CodexHarness().run_prompt("anything", cwd=str(tmp_path))


def test_codex_error_extraction_from_noisy_cli_output() -> None:
    output = """
2026-05-21T02:05:29Z WARN lots of startup noise
OpenAI Codex v0.132.0
ERROR: {"type":"error","status":400,"error":{"type":"invalid_request_error","message":"The 'bad-model' model is not supported when using Codex with a ChatGPT account."}}
"""

    assert _extract_codex_error(output) == (
        "codex judge failed: The 'bad-model' model is not supported when using "
        "Codex with a ChatGPT account."
    )


# --- hermes prompt path -------------------------------------------------------


def _hermes_cli_present(monkeypatch) -> None:
    monkeypatch.setattr(
        "caliper.harness.base.shutil.which", lambda _: "/usr/bin/hermes"
    )
    monkeypatch.delenv("HERMES_CLI_PATH", raising=False)


def test_hermes_backend_is_a_valid_judge(
    monkeypatch, tmp_path, attempt_workdir
) -> None:
    """Regression: `--judge-model hermes` must dispatch, not 'Unknown judge backend'."""
    _hermes_cli_present(monkeypatch)
    calls = _spawn(
        monkeypatch, stdout='{"mode": "verdict", "passed": true, "reasoning": "ok"}'
    )

    result = EvalJudge(backend="hermes", model="anthropic/claude-sonnet-4.6").evaluate(
        task=_task(),
        transcript=[ConversationTurn(role="assistant", content="ok")],
        workdir=attempt_workdir,
    )

    assert result.passed is True
    assert result.autorater_passed is True
    cmd, _ = calls[0]
    assert cmd[0] == "/usr/bin/hermes"
    assert "says ok" in cmd[cmd.index("-z") + 1]
    assert "--ignore-rules" in cmd
    assert cmd[cmd.index("--model") + 1] == "anthropic/claude-sonnet-4.6"


def test_judge_strips_markdown_fence(monkeypatch, tmp_path, attempt_workdir) -> None:
    _hermes_cli_present(monkeypatch)
    _spawn(
        monkeypatch,
        stdout='```json\n{"mode": "verdict", "passed": false, "reasoning": "no"}\n```',
    )

    result = EvalJudge(backend="hermes").evaluate(
        task=_task(expect="anything"),
        transcript=[],
        workdir=attempt_workdir,
    )

    assert (result.passed, result.errored) == (False, False)
    assert result.autorater_reasoning == "no"


def test_hermes_judge_reports_cli_error_as_errored(monkeypatch, tmp_path) -> None:
    _hermes_cli_present(monkeypatch)
    _spawn(monkeypatch, returncode=1, stderr="connection reset by peer")

    result = HermesHarness().run_prompt("anything", cwd=str(tmp_path))

    assert result.error is not None
    assert "connection reset by peer" in result.error


def test_hermes_judge_missing_cli_errors(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _: None)
    monkeypatch.delenv("HERMES_CLI_PATH", raising=False)

    result = HermesHarness().run_prompt("anything", cwd=str(tmp_path))

    assert result.error is not None
    assert "hermes CLI not found" in result.error


# --- pi prompt path -----------------------------------------------------------


def _pi_stream(text: str) -> str:
    """A minimal pi JSON event stream ending in an assistant message."""
    return json.dumps(
        {
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": text}],
            },
        }
    )


def test_pi_backend_is_a_valid_judge(monkeypatch, tmp_path, attempt_workdir) -> None:
    """Regression: `--judge-model pi` must dispatch, not report 'Unknown judge backend'."""
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _: "/usr/bin/pi")
    monkeypatch.delenv("PI_CLI_PATH", raising=False)
    calls = _spawn(
        monkeypatch,
        stdout=_pi_stream('{"mode": "verdict", "passed": true, "reasoning": "ok"}'),
    )

    result = EvalJudge(backend="pi", model="claude-sonnet-4-6", effort="low").evaluate(
        task=_task(),
        transcript=[ConversationTurn(role="assistant", content="ok")],
        workdir=attempt_workdir,
    )

    assert result.passed is True
    assert result.autorater_passed is True
    # The judge model and lockdown flags reach the CLI before `--`.
    cmd, _ = calls[0]
    sep = cmd.index("--")
    options = cmd[:sep]
    assert "--print" in options
    assert "--mode" in options
    assert "--no-session" in options
    assert "--approve" not in options
    start = options.index(JUDGE_FLAGS[0])
    assert tuple(options[start : start + len(JUDGE_FLAGS)]) == JUDGE_FLAGS
    assert options[options.index("--model") + 1] == "claude-sonnet-4-6"
    assert options[options.index("--thinking") + 1] == "low"
    assert len(cmd) == sep + 2
    assert "says ok" in cmd[sep + 1]


def test_pi_judge_reports_cli_error_as_errored(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _: "/usr/bin/pi")
    monkeypatch.delenv("PI_CLI_PATH", raising=False)
    _spawn(monkeypatch, returncode=1, stderr="connection reset by peer")

    result = PiHarness().run_prompt("anything", cwd=str(tmp_path))

    assert result.error is not None
    assert "connection reset by peer" in result.error


def test_pi_judge_with_a_rejected_key_stops_the_run(monkeypatch, tmp_path) -> None:
    """pi exits 0 and reports the 401 only as an errored message in its stream."""
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _: "/usr/bin/pi")
    monkeypatch.delenv("PI_CLI_PATH", raising=False)
    error = (
        '401 {"type":"error","error":{"type":"authentication_error",'
        '"message":"API key is invalid."},"request_id":null}'
    )
    message_end = {
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "errorMessage": error,
        },
    }
    _spawn(monkeypatch, stdout=json.dumps(message_end))

    with pytest.raises(LoginRequired) as exc:
        PiHarness().run_prompt("anything", cwd=str(tmp_path))

    message = str(exc.value)
    assert message.startswith("The pi judge cannot run.")
    assert "API key is invalid." in message
    assert "`pi` then `/login`" in message
    # pi logs in only from its own terminal UI: there is no command to offer.
    assert exc.value.command is None


def test_a_judge_answer_about_a_login_failure_is_a_verdict(
    monkeypatch, attempt_workdir
) -> None:
    """Only what the CLI wrote can stop the run, never what the judge answered."""
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _: "/usr/bin/pi")
    monkeypatch.delenv("PI_CLI_PATH", raising=False)
    answer = {
        "mode": "verdict",
        "passed": False,
        "reasoning": "The agent stopped at a 401: not logged in.",
    }
    _spawn(monkeypatch, stdout=_pi_stream(json.dumps(answer)))

    result = EvalJudge(backend="pi").evaluate(
        task=_task(),
        transcript=[ConversationTurn(role="assistant", content="not logged in")],
        workdir=attempt_workdir,
    )

    assert (result.passed, result.errored) == (False, False)
    assert result.autorater_reasoning == "The agent stopped at a 401: not logged in."


def test_pi_judge_missing_cli_errors(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _: None)
    monkeypatch.delenv("PI_CLI_PATH", raising=False)

    result = PiHarness().run_prompt("anything", cwd=str(tmp_path))

    assert result.error is not None
    assert "pi CLI not found" in result.error


def test_codex_pi_and_opencode_judges_report_resolved_model(
    monkeypatch, tmp_path, attempt_workdir
) -> None:
    verdict = json.dumps({"mode": "verdict", "passed": True, "reasoning": "ok"})

    # Codex judge reads model from stderr header.
    _codex_cli_present(monkeypatch, tmp_path)
    codex_stderr = (
        "OpenAI Codex v0.164.0\n--------\nworkdir: /w\nmodel: gpt-6.1-sol\n--------\n"
    )

    def fake_codex(cmd, **kwargs):
        Path(cmd[cmd.index("--output-last-message") + 1]).write_text(verdict)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr=codex_stderr)

    patch_cli_calls(monkeypatch, fake_codex)
    codex_res = EvalJudge(backend="codex").evaluate(
        task=_task(),
        transcript=[ConversationTurn(role="assistant", content="ok")],
        workdir=attempt_workdir,
    )
    assert codex_res.passed is True
    assert codex_res.resolved_model == "gpt-6.1-sol"

    # Pi judge reads provider/model from assistant message_end.
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _: "/usr/bin/pi")
    monkeypatch.delenv("PI_CLI_PATH", raising=False)
    pi_stream = json.dumps(
        {
            "type": "message_end",
            "message": {
                "role": "assistant",
                "provider": "openai-codex",
                "model": "gpt-6-luna",
                "content": [{"type": "text", "text": verdict}],
            },
        }
    )
    _spawn(monkeypatch, stdout=pi_stream)
    pi_res = EvalJudge(backend="pi").evaluate(
        task=_task(),
        transcript=[ConversationTurn(role="assistant", content="ok")],
        workdir=attempt_workdir,
    )
    assert pi_res.passed is True
    assert pi_res.resolved_model == "openai-codex/gpt-6-luna"

    # OpenCode judge reads providerID/modelID for its sessionID from opencode.db.
    import sqlite3

    data = tmp_path / "xdg-data"
    db = data / "opencode" / "opencode.db"
    db.parent.mkdir(parents=True)
    with sqlite3.connect(db) as con:
        con.execute(
            "CREATE TABLE message (id text, session_id text, "
            "time_created integer, time_updated integer, data text)"
        )
        info = {
            "role": "assistant",
            "providerID": "openai",
            "modelID": "gpt-5.6-terra-fast",
        }
        con.execute(
            "INSERT INTO message VALUES ('m1', 'ses_j', 1, 1, ?)", (json.dumps(info),)
        )
    con.close()
    monkeypatch.setenv("XDG_DATA_HOME", str(data))
    monkeypatch.setattr(
        "caliper.harness.base.shutil.which", lambda _: "/usr/bin/opencode"
    )
    monkeypatch.delenv("OPENCODE_CLI_PATH", raising=False)
    oc_stream = json.dumps(
        {"type": "text", "sessionID": "ses_j", "part": {"text": verdict}}
    )
    _spawn(monkeypatch, stdout=oc_stream)
    oc_res = EvalJudge(backend="opencode").evaluate(
        task=_task(),
        transcript=[ConversationTurn(role="assistant", content="ok")],
        workdir=attempt_workdir,
    )
    assert oc_res.passed is True
    assert oc_res.resolved_model == "openai/gpt-5.6-terra-fast"


def test_assert_script_file_resolves_from_spec_dir_and_runs_in_workdir(
    tmp_path, attempt_workdir
) -> None:
    # #130: `assert: ./check.py` names a file in the spec, but checks what the
    # agent left in the attempt workdir.
    (tmp_path / "check.py").write_text(
        "from pathlib import Path\nassert Path('out.txt').read_text() == 'banana'\n"
    )
    Path(attempt_workdir.path, "out.txt").write_text("banana")

    result = EvalJudge().evaluate(
        task=_task(expect=None, assert_script="./check.py"),
        transcript=[],
        workdir=attempt_workdir,
    )

    assert result.assert_passed is True, result.assert_evidence


def test_autorater_runs_in_the_attempt_workdir_not_the_spec_dir(
    monkeypatch, attempt_workdir
) -> None:
    # #130: a judge agent in the spec dir sits beside the answer key and can
    # write into the author's repo; the workdir is what it is grading.
    calls = _spawn(
        monkeypatch, stdout='{"mode": "verdict", "passed": true, "reasoning": "ok"}'
    )

    EvalJudge(backend="claude", model="claude-test").evaluate(
        task=_task(expect="says ok"),
        transcript=[ConversationTurn(role="assistant", content="ok")],
        workdir=attempt_workdir,
    )

    _cmd, kwargs = calls[0]
    assert kwargs["cwd"] == attempt_workdir.path


def test_an_assertion_that_hangs_has_no_verdict(attempt_workdir, monkeypatch) -> None:
    # A check that hung did not show the agent failed (docs/adr/0029).
    monkeypatch.setitem(_STEP_TIMEOUTS, "assert", 1)
    result = EvalJudge().evaluate(
        task=_task(expect=None, assert_script="import time\ntime.sleep(30)"),
        transcript=[],
        workdir=attempt_workdir,
    )

    assert result.errored is True
    assert result.assert_passed is None
    assert result.assert_evidence == "assert timed out after 1s"


# --- the autorater's time ----------------------------------------------------


@pytest.mark.parametrize(
    ("reported_seconds", "expected_seconds"),
    [(None, 3.5), (1.25, 1.25)],
    ids=["clock-fallback", "backend-time"],
)
def test_the_autorater_times_its_own_call(
    attempt_workdir, monkeypatch, reported_seconds, expected_seconds
) -> None:
    readings = iter([40.0, 43.5])
    monkeypatch.setattr(
        eval_judge, "time", SimpleNamespace(monotonic=lambda: next(readings))
    )
    harness = _verdict(True)
    harness.result.seconds = reported_seconds
    result = EvalJudge(backend="codex", harness=harness).evaluate(
        task=_task(expect="x", assert_script="assert True"),
        transcript=[],
        workdir=attempt_workdir,
    )

    assert result.autorater_seconds == expected_seconds


def test_an_assert_script_beside_the_autorater_is_not_judge_time(
    attempt_workdir, monkeypatch
) -> None:
    clock = [100.0]
    monkeypatch.setattr(eval_judge, "time", SimpleNamespace(monotonic=lambda: clock[0]))
    run_python = attempt_workdir.run_python

    def timed_script(phase, code):
        clock[0] += 7.0
        return run_python(phase, code)

    monkeypatch.setattr(attempt_workdir, "run_python", timed_script)
    harness = _verdict(True)
    run_prompt = harness.run_prompt

    def timed_prompt(*args, **kwargs):
        clock[0] += 2.5
        return run_prompt(*args, **kwargs)

    monkeypatch.setattr(harness, "run_prompt", timed_prompt)
    result = EvalJudge(backend="codex", harness=harness).evaluate(
        task=_task(expect="x", assert_script="assert True"),
        transcript=[],
        workdir=attempt_workdir,
    )

    assert result.assert_passed is True
    assert clock[0] == 109.5
    assert result.autorater_seconds == 2.5


def test_an_assert_only_task_records_no_autorater_time(attempt_workdir) -> None:
    harness = _verdict(True)
    result = EvalJudge(backend="codex", harness=harness).evaluate(
        task=_task(expect=None, assert_script="assert True"),
        transcript=[],
        workdir=attempt_workdir,
    )

    assert result.autorater_seconds is None
    assert harness.calls == 0
