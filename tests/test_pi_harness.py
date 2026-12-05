from __future__ import annotations

import json
import os
import shutil
import stat
import subprocess
import sys
from pathlib import Path

import pytest
from conftest import patch_cli_calls, run_context

from caliper.backends import mcp_server_of
from caliper.environment import resolve_environment
from caliper.harness.base import (
    HarnessConfigurationError,
    LoginRequired,
    ProcessResult,
)
from caliper.harness.pi import JUDGE_FLAGS, PiHarness, _windows_bash
from caliper.harness.refusal import RefusalKind
from caliper.schema.spec import EvalSpec, McpServer, TaskSpec
from caliper.skills import resolve_skills


def _version(cmd):
    return subprocess.CompletedProcess(cmd, 0, stdout="0.80.2\n", stderr="")


def test_pi_installs_the_skill_and_passes_no_preload_flag(
    monkeypatch, tmp_path
) -> None:
    skill_dir = tmp_path / "src"
    skill_dir.mkdir()
    (skill_dir / "SKILL.md").write_text(
        "---\nname: careful\ndescription: test\n---\n\nUse caliper carefully."
    )
    refs = resolve_skills([str(skill_dir / "SKILL.md")], tmp_path)
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)

    PiHarness().run(
        run_context(
            prompt="Validate the spec",
            skill_refs=refs,
            model="claude-sonnet-4-6",
            timeout=30,
            isolated_home=str(tmp_path),
            extra_path=[str(tmp_path / "bin")],
        )
    )

    run_cmd = calls[1][0]
    assert run_cmd[0] == "pi"
    assert "--print" in run_cmd
    assert run_cmd[run_cmd.index("--mode") + 1] == "json"
    assert "--no-session" in run_cmd
    assert "--approve" in run_cmd
    assert not (set(JUDGE_FLAGS) & set(run_cmd))
    assert calls[1][1]["stdin"] is subprocess.DEVNULL
    assert run_cmd[run_cmd.index("--model") + 1] == "claude-sonnet-4-6"
    # --skill preloads; pi's own --no-skills exists because discovery is its
    # default, so the skill is installed under the agent dir and left to be found.
    assert "--skill" not in run_cmd
    assert (tmp_path / ".pi" / "agent" / "skills" / "careful" / "SKILL.md").exists()
    # prompt is the final positional arg
    assert run_cmd[-1] == "Validate the spec"
    # config is pointed at the per-attempt copy, not the real ~/.pi
    env = calls[1][1]["env"]
    assert env["PI_CODING_AGENT_DIR"] == str(tmp_path / ".pi" / "agent")
    assert env["HOME"] == str(tmp_path)


def test_pi_omits_model_and_skill_when_unspecified(monkeypatch, tmp_path) -> None:
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)

    PiHarness().run(
        run_context(
            prompt="Hello",
            model=None,
            timeout=12,
            isolated_home=str(tmp_path),
        )
    )

    run_cmd = calls[1][0]
    assert "--model" not in run_cmd
    assert "--skill" not in run_cmd


def test_pi_passes_a_flag_shaped_prompt_as_the_task(monkeypatch, tmp_path) -> None:
    """A prompt like ``--version`` is the task, not an option pi acts on."""
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append(cmd)
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)

    PiHarness().run(
        run_context(prompt="--version", timeout=12, isolated_home=str(tmp_path))
    )

    assert calls[1][-2:] == ["--", "--version"]


def test_pi_judge_passes_a_flag_shaped_prompt_as_the_message(
    monkeypatch, tmp_path
) -> None:
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    monkeypatch.delenv("PI_CLI_PATH", raising=False)
    patch_cli_calls(monkeypatch, fake_run)

    PiHarness().run_prompt("--help", cwd=str(tmp_path))

    assert calls[-1][-2:] == ["--", "--help"]


def test_pi_judge_disables_tools_mcp_skills_and_project_approval(
    monkeypatch, tmp_path
) -> None:
    """The pi judge runs text-only without tools, MCP, skills, extensions, or CWD trust."""
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    monkeypatch.delenv("PI_CLI_PATH", raising=False)
    patch_cli_calls(monkeypatch, fake_run)

    PiHarness(effort="low").run_prompt(
        "--version", model="claude-sonnet-4-6", cwd=str(tmp_path)
    )

    cmd = calls[-1]
    sep = cmd.index("--")
    options = cmd[:sep]
    assert "--approve" not in options
    assert "--no-session" in options
    expected = (
        "--no-approve",
        "--no-tools",
        "--no-mcp",
        "--no-skills",
        "--no-extensions",
        "--no-prompt-templates",
        "--no-themes",
        "--no-context-files",
    )
    for flag in expected:
        assert flag in options
    assert options[options.index("--model") + 1] == "claude-sonnet-4-6"
    assert options[options.index("--thinking") + 1] == "low"
    assert cmd[sep:] == ["--", "--version"]


def test_pi_json_stream_captures_tool_calls(monkeypatch, tmp_path) -> None:
    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        events = [
            {"type": "session", "version": 3, "id": "abc", "cwd": "/tmp"},
            {"type": "agent_start"},
            {"type": "turn_start"},
            {
                "type": "tool_execution_start",
                "toolCallId": "toolu_1",
                "toolName": "write",
                "args": {"path": "notes.txt", "content": "HELLO"},
            },
            {
                "type": "tool_execution_end",
                "toolCallId": "toolu_1",
                "toolName": "write",
                "result": {
                    "content": [
                        {
                            "type": "text",
                            "text": "Successfully wrote 5 bytes to notes.txt",
                        }
                    ]
                },
                "isError": False,
            },
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "All done."}],
                },
            },
            {"type": "turn_end"},
            {"type": "agent_end", "messages": []},
        ]
        stdout = "\n".join(json.dumps(e) for e in events)
        return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)

    result = PiHarness().run(
        run_context(
            prompt="Write a file",
            model=None,
            timeout=12,
            isolated_home=str(tmp_path),
        )
    )

    assert result.final_output == "All done."
    assert [turn.role for turn in result.transcript] == [
        "tool_use",
        "tool_result",
        "assistant",
    ]
    assert result.transcript[0].tool_name == "write"
    # tool_input carries file paths so the cheat-detector can inspect them
    assert result.transcript[0].tool_input == {"path": "notes.txt", "content": "HELLO"}
    assert result.transcript[1].tool_name == "write"
    assert "Successfully wrote 5 bytes" in result.transcript[1].tool_output


def test_pi_tool_result_preserves_bash_tool_name(monkeypatch, tmp_path) -> None:
    events = [
        {
            "type": "tool_execution_start",
            "toolCallId": "call_1",
            "toolName": "bash",
            "args": {"command": "echo hello"},
        },
        {
            "type": "tool_execution_end",
            "toolCallId": "call_1",
            "toolName": "bash",
            "result": {"content": [{"type": "text", "text": "hello\n"}]},
            "isError": False,
        },
        {
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "Done."}],
            },
        },
    ]
    result = _run_with_stream(
        monkeypatch, tmp_path, "\n".join(json.dumps(e) for e in events)
    )

    tool_results = [t for t in result.transcript if t.role == "tool_result"]
    assert len(tool_results) == 1
    assert tool_results[0].tool_name == "bash"
    assert tool_results[0].tool_output == "hello"


@pytest.mark.parametrize(
    "extra",
    [
        {},
        {"toolName": None},
        {"toolName": ""},
        {"toolName": 42},
        {"toolName": ["bash"]},
        {"toolName": {"name": "bash"}},
    ],
    ids=["missing", "none", "empty", "int", "list", "dict"],
)
def test_pi_tool_result_invalid_or_missing_tool_name_falls_back_to_none(
    monkeypatch, tmp_path, extra: dict
) -> None:
    events = [
        {
            "type": "tool_execution_start",
            "toolCallId": "call_1",
            "toolName": "bash",
            "args": {"command": "echo hi"},
        },
        {
            "type": "tool_execution_end",
            "toolCallId": "call_1",
            "result": {"content": [{"type": "text", "text": "hi"}]},
            "isError": False,
            **extra,
        },
    ]
    result = _run_with_stream(
        monkeypatch, tmp_path, "\n".join(json.dumps(e) for e in events)
    )

    tool_results = [t for t in result.transcript if t.role == "tool_result"]
    assert len(tool_results) == 1
    assert tool_results[0].tool_name is None
    assert tool_results[0].tool_output == "hi"


def test_pi_multiple_tool_calls_preserve_each_tool_result_name(
    monkeypatch, tmp_path
) -> None:
    events = [
        {
            "type": "tool_execution_start",
            "toolCallId": "call_1",
            "toolName": "read",
            "args": {"path": "a.txt"},
        },
        {
            "type": "tool_execution_end",
            "toolCallId": "call_1",
            "toolName": "read",
            "result": {"content": [{"type": "text", "text": "old"}]},
            "isError": False,
        },
        {
            "type": "tool_execution_start",
            "toolCallId": "call_2",
            "toolName": "write",
            "args": {"path": "a.txt", "content": "new"},
        },
        {
            "type": "tool_execution_end",
            "toolCallId": "call_2",
            "toolName": "write",
            "result": {"content": [{"type": "text", "text": "wrote 3 bytes"}]},
            "isError": False,
        },
        {
            "type": "tool_execution_start",
            "toolCallId": "call_3",
            "toolName": "bash",
            "args": {"command": "cat a.txt"},
        },
        {
            "type": "tool_execution_end",
            "toolCallId": "call_3",
            "toolName": "bash",
            "result": {"content": [{"type": "text", "text": "new"}]},
            "isError": False,
        },
        {
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "Updated a.txt."}],
            },
        },
    ]
    result = _run_with_stream(
        monkeypatch, tmp_path, "\n".join(json.dumps(e) for e in events)
    )

    assert [(t.role, t.tool_name) for t in result.transcript] == [
        ("tool_use", "read"),
        ("tool_result", "read"),
        ("tool_use", "write"),
        ("tool_result", "write"),
        ("tool_use", "bash"),
        ("tool_result", "bash"),
        ("assistant", None),
    ]


def test_pi_run_captures_token_usage_end_to_end(monkeypatch, tmp_path) -> None:
    """Smoke test: a full pi run parses per-message usage into AttemptResult.usage.

    The stream shape (``message_end`` assistant events carrying
    ``usage{input,output,cacheRead,cacheWrite}``) mirrors real ``pi --mode json``
    output captured from the live CLI; pi's ``input`` is already non-cached.
    """

    def assistant_msg(text, inp, out, cache_read, cache_write):
        return {
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": text}],
                "api": "anthropic-messages",
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "usage": {
                    "input": inp,
                    "output": out,
                    "cacheRead": cache_read,
                    "cacheWrite": cache_write,
                    "totalTokens": inp + out + cache_read + cache_write,
                    "cost": {"total": 0.01},
                },
            },
        }

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        events = [
            {"type": "session", "version": 3, "id": "abc", "cwd": "/tmp"},
            {"type": "agent_start"},
            {"type": "turn_start"},
            {"type": "message_end", "message": {"role": "user", "content": []}},
            # Two assistant turns; usage is summed across them.
            assistant_msg("Working on it.", 1200, 15, 100, 0),
            assistant_msg("Wrote hello to the file.", 300, 25, 0, 0),
            {"type": "turn_end"},
            {"type": "agent_end", "messages": []},
        ]
        stdout = "\n".join(json.dumps(e) for e in events)
        return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)

    result = PiHarness().run(
        run_context(
            prompt="Write hello to a file",
            model=None,
            timeout=12,
            isolated_home=str(tmp_path),
        )
    )

    assert result.final_output == "Wrote hello to the file."
    assert result.usage is not None
    assert result.usage.input_tokens == 1500  # 1200 + 300, non-cached
    assert result.usage.output_tokens == 40  # 15 + 25
    assert result.usage.cache_read_tokens == 100
    assert result.usage.cache_creation_tokens == 0
    # Disjoint fields: total never double-counts cache.
    assert result.usage.total_tokens == 1640


def test_pi_missing_cli_raises_configuration_error(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: None)
    monkeypatch.delenv("PI_CLI_PATH", raising=False)

    with pytest.raises(HarnessConfigurationError, match="pi CLI is not available"):
        PiHarness().run(
            run_context(
                prompt="Hello",
                model=None,
                timeout=12,
                isolated_home=str(tmp_path),
            )
        )


def test_pi_auth_failure_raises_configuration_error(monkeypatch, tmp_path) -> None:
    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(
            cmd, 1, stdout="", stderr="Error: not authenticated. Please run /login."
        )

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)

    with pytest.raises(HarnessConfigurationError, match="authentication"):
        PiHarness().run(
            run_context(
                prompt="Hello",
                model=None,
                timeout=12,
                isolated_home=str(tmp_path),
            )
        )


# A real pi 0.87.1 stream from an expired OAuth login, recorded with a bogus
# refresh token (system prompt trimmed, paths scrubbed). pi exits 0 and reports
# the failure only as an errored assistant message inside the stream.
_OAUTH_EXPIRED = (
    Path(__file__).parent / "fixtures" / "pi" / "oauth_refresh_expired.jsonl"
)


def _run_with_stream(monkeypatch, tmp_path, stdout: str):
    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)
    return PiHarness().run(
        run_context(
            prompt="Hello",
            model="claude-haiku-4-5",
            timeout=12,
            isolated_home=str(tmp_path),
        )
    )


def test_pi_expired_oauth_on_a_zero_exit_raises_configuration_error(
    monkeypatch, tmp_path
) -> None:
    with pytest.raises(LoginRequired, match="/login") as exc:
        _run_with_stream(monkeypatch, tmp_path, _OAUTH_EXPIRED.read_text())
    assert "OAuth refresh failed" in str(exc.value)
    # pi logs in only from its own terminal UI: there is no command to offer.
    assert exc.value.command is None
    # The stack trace pi appends is noise to whoever has to fix their login.
    assert "processTicksAndRejections" not in str(exc.value)


def test_pi_expired_oauth_stops_the_run_and_saves_nothing(
    monkeypatch, tmp_path
) -> None:
    """The #132 repro end to end: exit 2 with the /login guidance, no saved run."""
    from typer.testing import CliRunner

    from caliper.main import app

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(
            cmd, 0, stdout=_OAUTH_EXPIRED.read_text(), stderr=""
        )

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)
    # Never let the test copy a real ~/.pi login into the attempt home.
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    monkeypatch.chdir(tmp_path)
    spec_file = tmp_path / "basic.eval.yaml"
    spec_file.write_text(
        "tasks:\n"
        "  - name: Probe\n    prompt: Do it\n    activates: []\n"
        "  - name: Judged\n    prompt: Do it\n    expect: it works\n"
    )

    result = CliRunner().invoke(
        app, ["run", str(spec_file), "--k", "1", "--model", "pi:claude-haiku-4-5"]
    )

    assert result.exit_code == 2, result.stdout
    assert "/login" in result.stdout
    assert "Nothing ran" in result.stdout
    assert not (tmp_path / ".caliper").exists()


def _errored_stream(message: str) -> str:
    assistant = {
        "role": "assistant",
        "content": [],
        "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "stopReason": "error",
        "errorMessage": message,
    }
    return json.dumps({"type": "message_end", "message": assistant}) + "\n"


def test_pi_stream_error_that_is_not_auth_is_left_to_the_outcome(
    monkeypatch, tmp_path
) -> None:
    # An overloaded provider is a transient infra signal, not a broken login:
    # it must not abort the run.
    result = _run_with_stream(
        monkeypatch, tmp_path, _errored_stream("529 overloaded_error: Overloaded")
    )
    assert result.exit_code == 0
    assert result.refusal is not None
    assert result.refusal.kind is RefusalKind.THROTTLE


@pytest.mark.parametrize(
    "message",
    [
        "You have reached your subscription usage limit. Try again at 4pm.",
        "429 rate_limit_error: authentication rate limit exceeded",
    ],
)
def test_pi_cap_or_throttle_that_mentions_auth_is_not_a_login_failure(
    monkeypatch, tmp_path, message
) -> None:
    # A cap or throttle whose wording brushes an auth marker belongs to the
    # cap/retry handling — not to /login.
    result = _run_with_stream(monkeypatch, tmp_path, _errored_stream(message))
    assert result.exit_code == 0
    assert result.refusal is not None
    assert result.refusal.kind in (RefusalKind.SPENDING_CAP, RefusalKind.THROTTLE)


# Recorded from pi 1.4.0: `pi --print --mode json --no-session --approve
# --model caliper-bogus-model-xyz -- "Reply OK"` exits 1 with empty stdout and
# this on stderr (issue #77).
_UNKNOWN_MODEL_STDERR = (
    'Error: Model "caliper-bogus-model-xyz" not found. Use --list-models to '
    "see available models.\n"
)


def _exit_with_stderr(monkeypatch, returncode: int, stderr: str) -> None:
    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, returncode, stdout="", stderr=stderr)

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)


def test_pi_unknown_model_stops_the_run(monkeypatch, tmp_path) -> None:
    _exit_with_stderr(monkeypatch, 1, _UNKNOWN_MODEL_STDERR)

    with pytest.raises(HarnessConfigurationError) as exc:
        PiHarness(model="caliper-bogus-model-xyz").run(
            run_context(
                prompt="Hello",
                model="caliper-bogus-model-xyz",
                timeout=12,
                isolated_home=str(tmp_path),
            )
        )

    # Logging in again cannot make pi know a model.
    assert type(exc.value) is HarnessConfigurationError
    message = str(exc.value)
    assert message.startswith("pi cannot run the requested model")
    assert 'Model "caliper-bogus-model-xyz" not found' in message
    assert "`pi --list-models`" in message
    assert "`--model pi:<model>`" in message


def test_pi_judge_on_an_unknown_model_names_the_judge_flag(
    monkeypatch, tmp_path
) -> None:
    _exit_with_stderr(monkeypatch, 1, _UNKNOWN_MODEL_STDERR)

    with pytest.raises(HarnessConfigurationError) as exc:
        PiHarness(model="caliper-bogus-model-xyz").run_prompt(
            "anything", cwd=str(tmp_path)
        )

    message = str(exc.value)
    assert message.startswith("The pi judge cannot run.")
    assert "`--judge-model pi:<model>`" in message
    assert "`--model " not in message


def test_pi_custom_model_id_without_a_key_is_a_credential_failure(
    monkeypatch, tmp_path
) -> None:
    # Recorded from pi 1.4.0 with `--model openai/caliper-bogus-model-xyz` and no
    # OpenAI key: pi only warns about the model id, then fails on the key.
    _exit_with_stderr(
        monkeypatch,
        1,
        'Warning: Model "caliper-bogus-model-xyz" not found for provider "openai". '
        "Using custom model id.\n"
        "No API key found for openai.\n\n"
        "Use /login to log into a provider via OAuth or API key.\n",
    )

    with pytest.raises(HarnessConfigurationError) as exc:
        PiHarness(model="openai/caliper-bogus-model-xyz").run(
            run_context(
                prompt="Hello",
                model="openai/caliper-bogus-model-xyz",
                timeout=12,
                isolated_home=str(tmp_path),
            )
        )

    assert "requested model" not in str(exc.value)


def test_pi_answer_mentioning_auth_on_a_zero_exit_is_not_a_misconfiguration(
    monkeypatch, tmp_path
) -> None:
    # An agent *writing about* a 401 is answering, not failing to authenticate.
    assistant = {
        "role": "assistant",
        "content": [{"type": "text", "text": "Return 401 Unauthorized here."}],
        "stopReason": "stop",
    }
    stream = json.dumps({"type": "message_end", "message": assistant}) + "\n"
    result = _run_with_stream(monkeypatch, tmp_path, stream)
    assert result.final_output == "Return 401 Unauthorized here."


def test_pi_seeds_models_json_so_custom_providers_resolve(
    monkeypatch, tmp_path
) -> None:
    # A provider defined only in ~/.pi/agent/models.json must exist in the
    # attempt's agent dir too, or `--model pi:<provider>/<model>` fails (#178).
    real = tmp_path / "real" / ".pi" / "agent"
    real.mkdir(parents=True)
    (real / "models.json").write_text('{"providers": {"mock": {}}}')
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")

    harness = PiHarness()
    ctx = run_context(isolated_home=str(tmp_path / "home"))
    harness.stage_home(ctx)

    seeded = tmp_path / "home" / ".pi" / "agent" / "models.json"
    assert seeded.read_text() == '{"providers": {"mock": {}}}'


_real_popen = subprocess.Popen
_real_which = shutil.which


def _host_run(cmd, **kwargs) -> subprocess.CompletedProcess:
    """Really run ``cmd``: ``patch_cli_calls`` replaces ``Popen`` for everyone."""
    with _real_popen(
        cmd,
        shell=kwargs.get("shell", False),
        stdin=subprocess.PIPE if "input" in kwargs else subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors=kwargs.get("errors"),
    ) as proc:
        out, err = proc.communicate(kwargs.get("input"), kwargs.get("timeout"))
    return subprocess.CompletedProcess(cmd, proc.returncode, out, err)


def _attempt_models(monkeypatch, tmp_path, models: dict) -> dict:
    """Run an attempt with ``models`` as the user's models.json; return the seeded one."""
    return json.loads(_attempt_models_text(monkeypatch, tmp_path, json.dumps(models)))


def _attempt_models_text(monkeypatch, tmp_path, text: str) -> str:
    """Run an attempt with ``text`` as the user's models.json; return the seeded one.

    The real home is ``tmp_path / "real"`` for this process and any child it
    spawns, so a home-relative credential command can only resolve on the host.
    """
    real_home = tmp_path / "real"
    agent = real_home / ".pi" / "agent"
    agent.mkdir(parents=True, exist_ok=True)
    (agent / "models.json").write_text(text, encoding="utf-8")
    monkeypatch.setattr(Path, "home", lambda: real_home)
    monkeypatch.setenv("HOME", str(real_home))
    monkeypatch.setenv("USERPROFILE", str(real_home))

    def fake_run(cmd, **kwargs):
        if isinstance(cmd, str) or cmd[0] != "pi":
            return _host_run(cmd, **kwargs)  # a credential command, on the host
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    # Only pi is faked: the host's bash must still be found for a credential.
    monkeypatch.setattr(
        "caliper.harness.base.shutil.which",
        lambda name, **kw: "pi" if name == "pi" else _real_which(name, **kw),
    )
    patch_cli_calls(monkeypatch, fake_run)
    PiHarness().run(run_context(isolated_home=str(tmp_path / "home"), timeout=30))
    seeded = tmp_path / "home" / ".pi" / "agent" / "models.json"
    return seeded.read_text(encoding="utf-8")


def _python(code: str) -> str:
    """A shell command running ``code`` that sh, bash and cmd.exe all parse alike."""
    return f'"{Path(sys.executable).as_posix()}" -c "{code}"'


def test_pi_resolves_a_home_relative_credential_command_on_the_host(
    monkeypatch, tmp_path
) -> None:
    # pi runs `!command` keys at request time, and inside the attempt HOME is
    # the attempt's own empty home, so `!cat ~/token` would read nothing (#219).
    (tmp_path / "real").mkdir()
    (tmp_path / "real" / "token").write_text("s3cret\n")
    read_token = _python(
        "import pathlib; print((pathlib.Path.home() / 'token').read_text())"
    )
    models = {"providers": {"mine": {"apiKey": "!" + read_token}}}

    seeded = _attempt_models(monkeypatch, tmp_path, models)

    assert seeded["providers"]["mine"]["apiKey"] == "s3cret"


def test_pi_resolves_env_credentials_the_attempt_does_not_inherit(
    monkeypatch, tmp_path
) -> None:
    # The attempt env passes through only a few variables, so `$MY_TOKEN` in a
    # key or header would resolve to nothing there (#219).
    monkeypatch.setenv("MY_TOKEN", "tok")
    monkeypatch.setenv("MY_ORG", "acme")
    models = {
        "providers": {
            "mine": {
                "apiKey": "$MY_TOKEN",
                "headers": {"Authorization": "Bearer ${MY_TOKEN}"},
                "models": [{"id": "m", "headers": {"X-Org": "org-$MY_ORG"}}],
                "modelOverrides": {"m": {"headers": {"X-Team": "${MY_ORG}/core"}}},
            }
        }
    }

    provider = _attempt_models(monkeypatch, tmp_path, models)["providers"]["mine"]

    assert provider["apiKey"] == "tok"
    assert provider["headers"] == {"Authorization": "Bearer tok"}
    assert provider["models"][0]["headers"] == {"X-Org": "org-acme"}
    assert provider["modelOverrides"]["m"]["headers"] == {"X-Team": "acme/core"}


def test_pi_writes_resolved_credentials_so_pi_reads_them_literally(
    monkeypatch, tmp_path
) -> None:
    # pi still parses what caliper writes: a resolved `$` must be `$$` and a
    # leading `!` must be `$!`, or pi would expand or execute the secret itself.
    monkeypatch.setenv("DOLLAR_KEY", "p$ss$WORD")
    models = {
        "providers": {
            "dollar": {"apiKey": "$DOLLAR_KEY"},
            "bang": {"apiKey": "!" + _python("print('!x')")},
        }
    }

    providers = _attempt_models(monkeypatch, tmp_path, models)["providers"]

    assert providers["dollar"]["apiKey"] == "p$$ss$$WORD"
    assert providers["bang"]["apiKey"] == "$!x"


@pytest.mark.skipif(
    sys.platform == "win32" and _windows_bash() is None,
    reason="pi runs credential commands in bash on Windows; no bash here",
)
def test_pi_runs_credential_commands_in_the_shell_pi_uses(
    monkeypatch, tmp_path
) -> None:
    # pi runs `!command` with sh on POSIX and with bash on Windows, never
    # cmd.exe, so arithmetic expansion works in both and must work here too.
    models = {"providers": {"mine": {"apiKey": "!echo $((40 + 2))"}}}

    seeded = _attempt_models(monkeypatch, tmp_path, models)

    assert seeded["providers"]["mine"]["apiKey"] == "42"


def test_pi_leaves_credentials_the_host_cannot_resolve_as_written(
    monkeypatch, tmp_path
) -> None:
    # Unresolvable on the host means pi fails in the attempt with its own
    # error, naming the variable or command, as it would by hand.
    monkeypatch.delenv("UNSET_TOKEN", raising=False)
    models = {
        "providers": {
            "unset": {"apiKey": "$UNSET_TOKEN"},
            "failing": {"apiKey": "!" + _python("raise SystemExit(1)")},
            "literal": {"apiKey": "sk-abc$"},
        }
    }

    providers = _attempt_models(monkeypatch, tmp_path, models)["providers"]

    assert providers == models["providers"]


@pytest.mark.parametrize(
    "text",
    ['{"providers": {"a": {"apiKey": "sk-1"}}}', "{not json", '{"providers": []}'],
)
def test_pi_seeds_a_models_json_with_nothing_to_resolve_untouched(
    monkeypatch, tmp_path, text
) -> None:
    # A malformed file is pi's to report, as it would by hand, not a crash here.
    assert _attempt_models_text(monkeypatch, tmp_path, text) == text


def test_pi_resolves_credentials_in_a_models_json_with_a_bom(
    monkeypatch, tmp_path
) -> None:
    # pi strips a UTF-8 BOM before parsing, and Windows editors write one.
    monkeypatch.setenv("MY_TOKEN", "tok")
    text = "﻿" + json.dumps({"providers": {"mine": {"apiKey": "$MY_TOKEN"}}})

    seeded = json.loads(_attempt_models_text(monkeypatch, tmp_path, text))

    assert seeded["providers"]["mine"]["apiKey"] == "tok"


def test_pi_reads_a_credential_command_that_prints_non_utf8_without_crashing(
    monkeypatch, tmp_path
) -> None:
    # pi decodes the output leniently; a stray byte must not end the attempt.
    write_byte = _python("import sys; sys.stdout.buffer.write(bytes([255]))")
    models = {"providers": {"mine": {"apiKey": "!" + write_byte}}}

    seeded = _attempt_models(monkeypatch, tmp_path, models)

    assert seeded["providers"]["mine"]["apiKey"] == "�"


def test_pi_declares_native_mcp_support() -> None:
    harness = PiHarness()
    assert harness.supports_mcp is True
    assert harness.mcp_unsupported_hint is None
    assert harness.speaks_modern_mcp is False


def test_pi_isolated_settings_strips_behavioral_and_resource_keys(
    monkeypatch, tmp_path
) -> None:
    """Isolated runs keep only connection/default-model keys from settings.json (#376)."""
    real = tmp_path / "real" / ".pi" / "agent"
    real.mkdir(parents=True)
    (real / "settings.json").write_text(
        json.dumps(
            {
                "defaultProvider": "anthropic",
                "defaultModel": "claude-sonnet-4-6",
                "httpProxy": "http://proxy.local:8080",
                "defaultThinkingLevel": "high",
                "modelThinkingLevels": {"anthropic/claude-sonnet-4-6": "max"},
                "thinkingBudgets": {"high": 16000},
                "enabledModels": ["sonnet:high"],
                "skills": ["/tmp/personal-skill"],
                "extensions": ["/tmp/ext.ts", "-builtin:mcp"],
                "packages": ["npm:pi-extras"],
                "prompts": ["/tmp/prompts"],
                "themes": ["/tmp/themes"],
                "enableSkillCommands": False,
                "defaultTools": ["read", "+codemode"],
                "codemode": {"mode": "only"},
                "compaction": {"enabled": False},
                "branchSummary": {"skipPrompt": True},
                "retry": {"maxRetries": 0},
                "steeringMode": "all",
                "followUpMode": "all",
                "shellPath": "/bin/zsh",
                "shellCommandPrefix": "set -x;",
                "images": {"blockImages": True},
                "cacheWarming": "idle",
                "sessionDir": "/tmp/sessions",
                "unknownFutureSetting": True,
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")

    ctx = run_context(isolated_home=str(tmp_path / "home"), user_customizations=False)
    PiHarness().stage_home(ctx)

    staged = tmp_path / "home" / ".pi" / "agent" / "settings.json"
    assert json.loads(staged.read_text(encoding="utf-8")) == {
        "defaultProvider": "anthropic",
        "defaultModel": "claude-sonnet-4-6",
        "httpProxy": "http://proxy.local:8080",
    }
    if os.name == "posix":
        assert stat.S_IMODE(staged.stat().st_mode) == 0o600


def test_pi_isolated_settings_reads_from_pi_coding_agent_dir(
    monkeypatch, tmp_path
) -> None:
    default_agent = tmp_path / "real" / ".pi" / "agent"
    default_agent.mkdir(parents=True)
    (default_agent / "settings.json").write_text(
        json.dumps({"defaultProvider": "default-prov", "defaultModel": "default-m"}),
        encoding="utf-8",
    )
    selected = tmp_path / "selected"
    selected.mkdir()
    (selected / "settings.json").write_text(
        json.dumps(
            {
                "defaultProvider": "selected-prov",
                "defaultModel": "selected-m",
                "defaultThinkingLevel": "high",
                "skills": ["/tmp/undeclared"],
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")
    monkeypatch.setenv("PI_CODING_AGENT_DIR", str(selected))

    ctx = run_context(isolated_home=str(tmp_path / "home"), user_customizations=False)
    PiHarness().stage_home(ctx)

    staged = tmp_path / "home" / ".pi" / "agent" / "settings.json"
    assert json.loads(staged.read_text(encoding="utf-8")) == {
        "defaultProvider": "selected-prov",
        "defaultModel": "selected-m",
    }


@pytest.mark.parametrize(
    "raw",
    [
        "",
        "   \n",
        "[]",
        "null",
        json.dumps({"defaultThinkingLevel": "high", "skills": ["/tmp/s"]}),
    ],
    ids=["empty", "whitespace", "array", "null", "only-stripped-keys"],
)
def test_pi_isolated_settings_handles_empty_non_object_and_stripped_only(
    monkeypatch, tmp_path, raw
) -> None:
    real = tmp_path / "real" / ".pi" / "agent"
    real.mkdir(parents=True)
    (real / "settings.json").write_text(raw, encoding="utf-8")
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")

    ctx = run_context(isolated_home=str(tmp_path / "home"), user_customizations=False)
    PiHarness().stage_home(ctx)

    staged = tmp_path / "home" / ".pi" / "agent" / "settings.json"
    assert json.loads(staged.read_text(encoding="utf-8")) == {}


def test_pi_isolated_settings_missing_writes_nothing(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")

    ctx = run_context(isolated_home=str(tmp_path / "home"), user_customizations=False)
    PiHarness().stage_home(ctx)

    assert not (tmp_path / "home" / ".pi" / "agent" / "settings.json").exists()


def test_pi_isolated_settings_handles_utf8_bom(monkeypatch, tmp_path) -> None:
    real = tmp_path / "real" / ".pi" / "agent"
    real.mkdir(parents=True)
    (real / "settings.json").write_text(
        "\ufeff"
        + json.dumps(
            {
                "defaultProvider": "openai-codex",
                "defaultModel": "gpt-6-luna",
                "defaultThinkingLevel": "high",
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")

    ctx = run_context(isolated_home=str(tmp_path / "home"), user_customizations=False)
    PiHarness().stage_home(ctx)

    staged = tmp_path / "home" / ".pi" / "agent" / "settings.json"
    assert json.loads(staged.read_text(encoding="utf-8")) == {
        "defaultProvider": "openai-codex",
        "defaultModel": "gpt-6-luna",
    }


def test_pi_isolated_settings_rejects_corrupt_json_cleanly(
    monkeypatch, tmp_path
) -> None:
    real = tmp_path / "real" / ".pi" / "agent"
    real.mkdir(parents=True)
    (real / "settings.json").write_text("{not valid json", encoding="utf-8")
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")

    ctx = run_context(isolated_home=str(tmp_path / "home"), user_customizations=False)
    with pytest.raises(HarnessConfigurationError, match="not valid JSON") as exc:
        PiHarness().stage_home(ctx)
    assert "settings.json" in str(exc.value)


def test_pi_explicit_effort_and_declared_skills_work_while_user_settings_strip(
    monkeypatch, tmp_path
) -> None:
    real = tmp_path / "real" / ".pi" / "agent"
    real.mkdir(parents=True)
    (real / "settings.json").write_text(
        json.dumps(
            {
                "defaultProvider": "openai-codex",
                "defaultModel": "gpt-6-luna",
                "defaultThinkingLevel": "high",
                "skills": [str(tmp_path / "undeclared-skill")],
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")

    declared = tmp_path / "declared-skill"
    declared.mkdir()
    (declared / "SKILL.md").write_text(
        "---\nname: declared\ndescription: test\n---\n\nFollow declared."
    )
    refs = resolve_skills([str(declared / "SKILL.md")], tmp_path)
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)

    PiHarness(effort="low").run(
        run_context(
            prompt="Run with declared skill",
            skill_refs=refs,
            model=None,
            timeout=12,
            isolated_home=str(tmp_path / "home"),
            user_customizations=False,
        )
    )

    run_cmd = calls[1][0]
    assert run_cmd[run_cmd.index("--thinking") + 1] == "low"
    assert (
        tmp_path / "home" / ".pi" / "agent" / "skills" / "declared" / "SKILL.md"
    ).is_file()
    staged_settings = json.loads(
        (tmp_path / "home" / ".pi" / "agent" / "settings.json").read_text("utf-8")
    )
    assert staged_settings == {
        "defaultProvider": "openai-codex",
        "defaultModel": "gpt-6-luna",
    }


def _pi_message_end(
    *,
    role: str = "assistant",
    provider: object = "openai-codex",
    model: object = "gpt-6-luna",
    text: str = "OK",
    thinking: str | None = "medium",
) -> dict:
    msg: dict = {"role": role, "content": [{"type": "text", "text": text}]}
    if provider is not None:
        msg["provider"] = provider
    if model is not None:
        msg["model"] = model
    if thinking is not None:
        msg["thinkingLevel"] = thinking
    return {"type": "message_end", "message": msg}


@pytest.mark.parametrize(
    ("provider", "model", "expected"),
    [
        ("openai-codex", "gpt-6-luna", "openai-codex/gpt-6-luna"),
        (
            "openrouter",
            "anthropic/claude-sonnet-4-6",
            "openrouter/anthropic/claude-sonnet-4-6",
        ),
        (
            "anthropic",
            "anthropic/claude-sonnet-4-6",
            "anthropic/claude-sonnet-4-6",
        ),
        (None, "gpt-6-luna", "gpt-6-luna"),
        ("", "gpt-6-luna", "gpt-6-luna"),
        ("   ", "gpt-6-luna", "gpt-6-luna"),
        (123, "gpt-6-luna", "gpt-6-luna"),
        ("openai-codex", "", None),
        ("openai-codex", "   ", None),
        ("openai-codex", None, None),
        ("openai-codex", 42, None),
    ],
)
def test_pi_formats_resolved_model_from_assistant_message_end(
    monkeypatch, tmp_path, provider, model, expected
) -> None:
    stream = json.dumps(_pi_message_end(provider=provider, model=model)) + "\n"

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout=stream, stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)

    result = PiHarness().run(
        run_context(prompt="Hello", model=None, isolated_home=str(tmp_path))
    )

    assert result.resolved_model == expected


def test_pi_expands_fuzzy_model_and_ignores_non_assistant_messages(
    monkeypatch, tmp_path
) -> None:
    events = [
        _pi_message_end(role="system", provider="fake", model="sys-model"),
        _pi_message_end(role="user", provider="fake", model="user-model"),
        _pi_message_end(
            role="assistant",
            provider="openai-codex",
            model="gpt-6-luna",
            thinking="low",
        ),
        _pi_message_end(role="toolResult", provider="fake", model="tool-model"),
    ]
    stream = "\n".join(json.dumps(e) for e in events) + "\n"

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout=stream, stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)

    result = PiHarness(model="luna").run(
        run_context(prompt="Hello", model="luna", isolated_home=str(tmp_path))
    )

    assert result.resolved_model == "openai-codex/gpt-6-luna"
    assert result.effort == "low"
    assert result.effort_source == "reported"


def test_pi_judge_extracts_resolved_model_from_stream(monkeypatch, tmp_path) -> None:
    stream = json.dumps(
        _pi_message_end(
            provider="openai-codex",
            model="gpt-6-luna",
            text='{"mode":"verdict","passed":true,"reasoning":"ok"}',
        )
    )
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    monkeypatch.delenv("PI_CLI_PATH", raising=False)
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, stdout=stream, stderr=""),
    )

    result = PiHarness().run_prompt("Grade this", cwd=str(tmp_path))

    assert result.error is None
    assert result.resolved_model == "openai-codex/gpt-6-luna"


def test_pi_writes_declared_mcp_servers_into_attempt_mcp_json(
    monkeypatch, tmp_path
) -> None:
    real_home = tmp_path / "real"
    agent = real_home / ".pi" / "agent"
    agent.mkdir(parents=True)
    # UTF-8 BOM + personal server + top-level option must all be stripped when isolated.
    user_mcp = "\ufeff" + json.dumps(
        {
            "autoEnableCodemode": False,
            "mcpServers": {"personal": {"command": "personal-cli"}},
        }
    )
    (agent / "mcp.json").write_text(user_mcp, encoding="utf-8")
    (agent / "mcp-auth.json").write_text('{"personal": {"token": "x"}}')
    monkeypatch.setattr(Path, "home", lambda: real_home)
    monkeypatch.setenv("MCP_TOKEN", "s3cr$t")
    monkeypatch.setenv("MCP_BANG", "!literal")
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )

    def fake_run(cmd, **kwargs):
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(monkeypatch, fake_run)

    attempt_home = tmp_path / "attempt"
    result = PiHarness().run(
        run_context(
            isolated_home=str(attempt_home),
            user_customizations=False,
            mcp_servers={
                "echo": McpServer(
                    command="python3",
                    args=["echo.py"],
                    env={"SECRET": "${MCP_BANG}"},
                ),
                "remote": McpServer(
                    type="http",
                    url="https://x.example/mcp",
                    headers={"Authorization": "Bearer ${MCP_TOKEN}"},
                ),
                "legacy": McpServer(type="sse", url="https://y.example/mcp"),
            },
            spec_mcp_names=frozenset({"echo", "remote", "legacy"}),
        )
    )

    written = attempt_home / ".pi" / "agent" / "mcp.json"
    assert json.loads(written.read_text(encoding="utf-8")) == {
        "mcpServers": {
            "echo": {
                "command": "python3",
                "args": ["echo.py"],
                "env": {"SECRET": "$!literal"},
            },
            "remote": {
                "url": "https://x.example/mcp",
                "headers": {"Authorization": "Bearer s3cr$$t"},
            },
            "legacy": {"url": "https://y.example/mcp"},
        }
    }
    if os.name == "posix":
        assert stat.S_IMODE(written.stat().st_mode) == 0o600
    assert not (attempt_home / ".pi" / "agent" / "mcp-auth.json").exists()
    assert (agent / "mcp.json").read_text(encoding="utf-8") == user_mcp
    assert result.loaded_user_customizations is None


def test_pi_strips_user_mcp_json_when_isolated_without_declared_servers(
    monkeypatch, tmp_path
) -> None:
    real_home = tmp_path / "real"
    agent = real_home / ".pi" / "agent"
    agent.mkdir(parents=True)
    (agent / "mcp.json").write_text(
        json.dumps({"mcpServers": {"personal": {"command": "mine"}}})
    )
    monkeypatch.setattr(Path, "home", lambda: real_home)

    attempt_home = tmp_path / "attempt"
    PiHarness().stage_home(
        run_context(isolated_home=str(attempt_home), user_customizations=False)
    )

    written = attempt_home / ".pi" / "agent" / "mcp.json"
    assert json.loads(written.read_text(encoding="utf-8")) == {}


def test_pi_mcp_tool_calls_and_hyphenated_server_attribution(
    monkeypatch, tmp_path
) -> None:
    # Mirrors real pi 1.4.0 codemode output: a nested MCP tool call emits
    # tool_execution_start/end with parentToolCallId and `-` sanitized to `_`.
    events = [
        {
            "type": "tool_execution_start",
            "toolCallId": "call_1",
            "toolName": "codemode",
            "args": {"code": "return await tools.mcp__my_echo__secret_word({});"},
        },
        {
            "type": "tool_execution_start",
            "toolCallId": "call_1/1",
            "parentToolCallId": "call_1",
            "toolName": "mcp__my_echo__secret_word",
            "args": {},
        },
        {
            "type": "tool_execution_end",
            "toolCallId": "call_1/1",
            "parentToolCallId": "call_1",
            "toolName": "mcp__my_echo__secret_word",
            "result": {
                "content": [{"type": "text", "text": "caliper"}],
                "details": {"server": "my-echo", "tool": "secret_word"},
            },
            "isError": False,
        },
        {
            "type": "tool_execution_end",
            "toolCallId": "call_1",
            "toolName": "codemode",
            "result": {"content": [{"type": "text", "text": "caliper"}]},
            "isError": False,
        },
        {
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "caliper"}],
                "stopReason": "stop",
            },
        },
    ]
    stdout = "\n".join(json.dumps(e) for e in events)
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kw: (
            _version(cmd)
            if cmd[1:] == ["--version"]
            else subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")
        ),
    )

    result = PiHarness().run(
        run_context(
            isolated_home=str(tmp_path / "attempt"),
            mcp_servers={"my-echo": McpServer(command="python3", args=["echo.py"])},
            spec_mcp_names=frozenset({"my-echo"}),
        )
    )

    tool_names = [t.tool_name for t in result.transcript if t.role == "tool_use"]
    assert tool_names == ["codemode", "mcp__my-echo__secret_word"]
    assert mcp_server_of(tool_names[1], ["my-echo"], "pi") == "my-echo"
    assert result.final_output == "caliper"


def test_pi_ablate_omits_declared_mcp_server_even_when_user_has_same_name(
    monkeypatch, tmp_path
) -> None:
    real_home = tmp_path / "real"
    agent = real_home / ".pi" / "agent"
    agent.mkdir(parents=True)
    (agent / "mcp.json").write_text(
        json.dumps(
            {
                "mcpServers": {
                    "echo": {"command": "user-echo"},
                    "personal": {"command": "personal-cli"},
                }
            }
        )
    )
    monkeypatch.setattr(Path, "home", lambda: real_home)
    spec_path = tmp_path / "s.eval.yaml"
    spec_path.write_text("tasks: []\n")
    spec = EvalSpec(
        mcp={"echo": McpServer(command="python3", args=["echo.py"])},
        tasks=[
            TaskSpec(id="task-001", name="t", prompt="p", assert_script="assert True")
        ],
    )
    harness = PiHarness()
    env = resolve_environment(
        spec,
        spec_path,
        harness=harness,
        ablate=["mcp:echo"],
        user_customizations=True,
        timeout=30,
    )
    attempt_home = tmp_path / "attempt"
    ctx = run_context(
        isolated_home=str(attempt_home),
        mcp_servers=env.base.mcp_servers,
        spec_mcp_names=env.base.spec_mcp_names,
        user_customizations=env.base.user_customizations,
    )
    harness.stage_home(ctx)

    written = json.loads(
        (attempt_home / ".pi" / "agent" / "mcp.json").read_text(encoding="utf-8")
    )
    assert list(written["mcpServers"]) == ["personal"]
    assert env.ablated == ["mcp:echo"]


def test_pi_user_customizations_loads_mcp_skills_rules_and_settings(
    monkeypatch, tmp_path
) -> None:
    real_agent = tmp_path / "custom-pi-agent"
    (real_agent / "skills" / "helper").mkdir(parents=True)
    (real_agent / "skills" / "helper" / "SKILL.md").write_text(
        "---\nname: helper\ndescription: Personal helper\n---\nHelp."
    )
    (real_agent / "AGENTS.md").write_text("Global agent rules.")
    (real_agent / "CLAUDE.md").write_text("Fallback rules.")
    (real_agent / "APPEND_SYSTEM.md").write_text("Extra prompt.")
    (real_agent / "settings.json").write_text('{"defaultProvider": "anthropic"}')
    (real_agent / "mcp-auth.json").write_text('{"oauth-srv": {"token": "abc"}}')
    (real_agent / "mcp.json").write_text(
        json.dumps(
            {
                "autoEnableCodemode": False,
                "mcpServers": {
                    "personal": {
                        "url": "https://docs.example/mcp",
                        "headers": {"Authorization": "Bearer ${USER_DOCS_TOK}"},
                        "oauth": {
                            "clientSecret": "!"
                            + _python("print('sec' + chr(36) + 'ret')")
                        },
                    },
                    "paused": {
                        "command": "paused-cli",
                        "env": {"BAD": "!" + _python("raise SystemExit(1)")},
                        "enabled": False,
                    },
                    "echo": {"command": "user-echo"},
                },
            }
        )
    )
    monkeypatch.setenv("PI_CODING_AGENT_DIR", str(real_agent))
    monkeypatch.setenv("USER_DOCS_TOK", "doc-tok")
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )

    def fake_run(cmd, **kwargs):
        if isinstance(cmd, str) or cmd[0] != "pi":
            return _host_run(cmd, **kwargs)
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    monkeypatch.setattr(
        "caliper.harness.base.shutil.which",
        lambda name, **kw: "pi" if name == "pi" else _real_which(name, **kw),
    )
    patch_cli_calls(monkeypatch, fake_run)

    attempt_home = tmp_path / "attempt"
    result = PiHarness().run(
        run_context(
            isolated_home=str(attempt_home),
            user_customizations=True,
            mcp_servers={
                "echo": McpServer(
                    command="python3",
                    args=["spec_echo.py"],
                    env={"RAW": "!echo not-a-cmd"},
                )
            },
            spec_mcp_names=frozenset({"echo"}),
        )
    )

    staged = attempt_home / ".pi" / "agent"
    written = json.loads((staged / "mcp.json").read_text(encoding="utf-8"))
    assert written["autoEnableCodemode"] is False
    assert written["mcpServers"]["echo"] == {
        "command": "python3",
        "args": ["spec_echo.py"],
        "env": {"RAW": "$!echo not-a-cmd"},
    }
    assert written["mcpServers"]["personal"] == {
        "url": "https://docs.example/mcp",
        "headers": {"Authorization": "Bearer doc-tok"},
        "oauth": {"clientSecret": "sec$$ret"},
    }
    assert written["mcpServers"]["paused"]["enabled"] is False
    assert (staged / "mcp-auth.json").read_text() == '{"oauth-srv": {"token": "abc"}}'
    assert (staged / "skills" / "helper" / "SKILL.md").is_file()
    assert (staged / "AGENTS.md").read_text() == "Global agent rules."
    assert (staged / "CLAUDE.md").read_text() == "Fallback rules."
    assert (staged / "APPEND_SYSTEM.md").read_text() == "Extra prompt."
    assert result.loaded_user_customizations == [
        "mcp:personal",
        "rules:AGENTS.md",
        "rules:APPEND_SYSTEM.md",
        "rules:CLAUDE.md",
        "settings:settings.json",
        "skill:helper",
    ]


def test_pi_isolated_run_excludes_user_customizations(monkeypatch, tmp_path) -> None:
    real_agent = tmp_path / "custom-pi-agent"
    (real_agent / "skills" / "helper").mkdir(parents=True)
    (real_agent / "skills" / "helper" / "SKILL.md").write_text(
        "---\nname: helper\ndescription: Personal helper\n---\nHelp."
    )
    (real_agent / "AGENTS.md").write_text("Global agent rules.")
    (real_agent / "mcp-auth.json").write_text('{"personal": {"token": "abc"}}')
    (real_agent / "mcp.json").write_text(
        json.dumps({"mcpServers": {"personal": {"command": "personal-cli"}}})
    )
    monkeypatch.setenv("PI_CODING_AGENT_DIR", str(real_agent))
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "pi")
    patch_cli_calls(
        monkeypatch,
        lambda cmd, **kw: (
            _version(cmd)
            if cmd[1:] == ["--version"]
            else subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")
        ),
    )

    attempt_home = tmp_path / "attempt"
    result = PiHarness().run(
        run_context(isolated_home=str(attempt_home), user_customizations=False)
    )

    staged = attempt_home / ".pi" / "agent"
    assert json.loads((staged / "mcp.json").read_text(encoding="utf-8")) == {}
    assert not (staged / "mcp-auth.json").exists()
    assert not (staged / "skills" / "helper").exists()
    assert not (staged / "AGENTS.md").exists()
    assert result.loaded_user_customizations is None


def _pi_timed_proc(
    pairs: list[tuple[float, dict]],
    *,
    timed_out: bool = False,
    end_monotonic: float | None = None,
) -> ProcessResult:
    lines = [(ts, json.dumps(ev)) for ts, ev in pairs]
    stdout = "\n".join(line for _, line in lines)
    return ProcessResult(
        stdout=stdout,
        stderr="",
        returncode=124 if timed_out else 0,
        timed_out=timed_out,
        stdout_lines=lines,
        end_monotonic=end_monotonic,
    )


def test_pi_tool_time_live_sequential_and_parallel_union() -> None:
    seq = _pi_timed_proc(
        [
            (
                10.0,
                {
                    "type": "tool_execution_start",
                    "toolCallId": "c1",
                    "toolName": "bash",
                    "args": {"command": "a"},
                },
            ),
            (
                12.0,
                {
                    "type": "tool_execution_end",
                    "toolCallId": "c1",
                    "toolName": "bash",
                    "result": {"content": [{"type": "text", "text": "ok"}]},
                    "durationMs": 1950,
                },
            ),
            (
                13.0,
                {
                    "type": "tool_execution_start",
                    "toolCallId": "c2",
                    "toolName": "read",
                    "args": {"path": "x.txt"},
                },
            ),
            (
                15.5,
                {
                    "type": "tool_execution_end",
                    "toolCallId": "c2",
                    "toolName": "read",
                    "result": {"content": [{"type": "text", "text": "data"}]},
                    "durationMs": 2480,
                },
            ),
            (16.0, _pi_message_end(text="done")),
        ]
    )
    seq_report = PiHarness()._read(seq, run_context())
    assert seq_report.tool_seconds == pytest.approx(4.5)
    assert [
        t.duration_seconds for t in seq_report.transcript if t.role == "tool_use"
    ] == [pytest.approx(1.95), pytest.approx(2.48)]

    par = _pi_timed_proc(
        [
            (
                10.0,
                {
                    "type": "tool_execution_start",
                    "toolCallId": "p1",
                    "toolName": "bash",
                    "args": {},
                },
            ),
            (
                10.5,
                {
                    "type": "tool_execution_start",
                    "toolCallId": "p2",
                    "toolName": "read",
                    "args": {},
                },
            ),
            (
                13.0,
                {
                    "type": "tool_execution_end",
                    "toolCallId": "p2",
                    "toolName": "read",
                    "result": "r2",
                    "durationMs": 2400,
                },
            ),
            (
                14.0,
                {
                    "type": "tool_execution_end",
                    "toolCallId": "p1",
                    "toolName": "bash",
                    "result": "r1",
                    "durationMs": 3900,
                },
            ),
            (14.5, _pi_message_end(text="done")),
        ]
    )
    par_report = PiHarness()._read(par, run_context())
    assert [
        t.duration_seconds for t in par_report.transcript if t.role == "tool_use"
    ] == [pytest.approx(3.9), pytest.approx(2.4)]
    # Live union of [10.0, 14.0] and [10.5, 13.0] is 4.0s (< 6.3s native sum).
    assert par_report.tool_seconds == pytest.approx(4.0)


def test_pi_tool_time_excludes_nested_parent_tool_call_id() -> None:
    events = [
        (
            10.0,
            {
                "type": "tool_execution_start",
                "toolCallId": "call_1",
                "toolName": "codemode",
                "args": {"code": "run()"},
            },
        ),
        (
            11.0,
            {
                "type": "tool_execution_start",
                "toolCallId": "call_1/1",
                "parentToolCallId": "call_1",
                "toolName": "mcp__my_echo__secret_word",
                "args": {},
            },
        ),
        (
            14.0,
            {
                "type": "tool_execution_end",
                "toolCallId": "call_1/1",
                "parentToolCallId": "call_1",
                "toolName": "mcp__my_echo__secret_word",
                "result": "caliper",
                "durationMs": 3000,
            },
        ),
        (
            15.0,
            {
                "type": "tool_execution_end",
                "toolCallId": "call_1",
                "toolName": "codemode",
                "result": "caliper",
                "durationMs": 5000,
            },
        ),
        (15.5, _pi_message_end(text="caliper")),
    ]
    live_report = PiHarness()._read(_pi_timed_proc(events), run_context())
    assert [
        t.duration_seconds for t in live_report.transcript if t.role == "tool_use"
    ] == [pytest.approx(5.0), pytest.approx(3.0)]
    assert live_report.tool_seconds == pytest.approx(5.0)

    offline_proc = ProcessResult(
        stdout="\n".join(json.dumps(ev) for _, ev in events),
        stderr="",
        returncode=0,
        timed_out=False,
    )
    offline_report = PiHarness()._read(offline_proc, run_context())
    assert [
        t.duration_seconds for t in offline_report.transcript if t.role == "tool_use"
    ] == [pytest.approx(5.0), pytest.approx(3.0)]
    assert offline_report.tool_seconds == pytest.approx(5.0)


def test_pi_tool_time_offline_duration_ms_fallback_and_legacy_none() -> None:
    # Pi >= 1.1.0 offline stdout fallback sums top-level native durationMs.
    modern_stdout = "\n".join(
        json.dumps(ev)
        for ev in [
            {
                "type": "tool_execution_start",
                "toolCallId": "c1",
                "toolName": "bash",
                "args": {},
            },
            {
                "type": "tool_execution_end",
                "toolCallId": "c1",
                "toolName": "bash",
                "result": "a",
                "durationMs": 1200,
            },
            {
                "type": "tool_execution_start",
                "toolCallId": "c2",
                "toolName": "read",
                "args": {},
            },
            {
                "type": "tool_execution_end",
                "toolCallId": "c2",
                "toolName": "read",
                "result": "b",
                "durationMs": 800,
            },
        ]
    )
    modern = PiHarness()._read(
        ProcessResult(stdout=modern_stdout, stderr="", returncode=0, timed_out=False),
        run_context(),
    )
    assert modern.tool_seconds == pytest.approx(2.0)
    assert [t.duration_seconds for t in modern.transcript if t.role == "tool_use"] == [
        pytest.approx(1.2),
        pytest.approx(0.8),
    ]

    # Pi < 1.1.0 offline mock omits durationMs -> tool_seconds stays None.
    legacy_events = [
        {
            "type": "tool_execution_start",
            "toolCallId": "c1",
            "toolName": "bash",
            "args": {},
        },
        {
            "type": "tool_execution_end",
            "toolCallId": "c1",
            "toolName": "bash",
            "result": "a",
        },
    ]
    legacy_offline = PiHarness()._read(
        ProcessResult(
            stdout="\n".join(json.dumps(ev) for ev in legacy_events),
            stderr="",
            returncode=0,
            timed_out=False,
        ),
        run_context(),
    )
    assert legacy_offline.tool_seconds is None
    assert [
        t.duration_seconds for t in legacy_offline.transcript if t.role == "tool_use"
    ] == [None]

    # Pi < 1.1.0 live run still times via stdout_lines.
    legacy_live = PiHarness()._read(
        _pi_timed_proc([(10.0, legacy_events[0]), (12.5, legacy_events[1])]),
        run_context(),
    )
    assert legacy_live.tool_seconds == pytest.approx(2.5)
    assert [
        t.duration_seconds for t in legacy_live.transcript if t.role == "tool_use"
    ] == [pytest.approx(2.5)]


def test_pi_tool_time_zero_tool_clean_run_vs_untimed_mock() -> None:
    live_zero = _pi_timed_proc([(1.0, _pi_message_end(text="done"))])
    assert PiHarness()._read(live_zero, run_context()).tool_seconds == 0.0

    live_unparsed = ProcessResult(
        stdout="not-json",
        stderr="",
        returncode=1,
        timed_out=False,
        stdout_lines=[(1.0, "not-json")],
    )
    assert PiHarness()._read(live_unparsed, run_context()).tool_seconds is None

    offline_zero = ProcessResult(
        stdout=json.dumps(_pi_message_end(text="done")),
        stderr="",
        returncode=0,
        timed_out=False,
    )
    assert PiHarness()._read(offline_zero, run_context()).tool_seconds is None


def test_pi_tool_time_closes_hung_tool_on_timeout() -> None:
    proc = _pi_timed_proc(
        [
            (
                10.0,
                {
                    "type": "tool_execution_start",
                    "toolCallId": "c1",
                    "toolName": "bash",
                    "args": {},
                },
            ),
            (
                11.5,
                {
                    "type": "tool_execution_end",
                    "toolCallId": "c1",
                    "toolName": "bash",
                    "result": "ok",
                },
            ),
            (
                13.0,
                {
                    "type": "tool_execution_start",
                    "toolCallId": "c2",
                    "toolName": "codemode",
                    "args": {},
                },
            ),
            (
                14.0,
                {
                    "type": "tool_execution_start",
                    "toolCallId": "c2/1",
                    "parentToolCallId": "c2",
                    "toolName": "bash",
                    "args": {},
                },
            ),
        ],
        timed_out=True,
        end_monotonic=20.0,
    )
    report = PiHarness()._read(proc, run_context())

    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_turns] == [
        pytest.approx(1.5),
        pytest.approx(7.0),
        pytest.approx(6.0),
    ]
    # Top-level [10.0, 11.5] + [13.0, 20.0] = 8.5s (nested c2/1 excluded).
    assert report.tool_seconds == pytest.approx(8.5)


def test_pi_tool_time_rescues_same_chunk_and_end_only_duration_ms() -> None:
    # Start and end arriving in the same stdout read chunk share a timestamp;
    # durationMs must anchor [ts - native_s, ts] instead of collapsing to 0.0.
    proc = _pi_timed_proc(
        [
            (
                10.0,
                {
                    "type": "tool_execution_start",
                    "toolCallId": "c1",
                    "toolName": "bash",
                    "args": {},
                },
            ),
            (
                10.0,
                {
                    "type": "tool_execution_end",
                    "toolCallId": "c1",
                    "toolName": "bash",
                    "result": "ok",
                    "durationMs": 450,
                },
            ),
            # End-only event (missing start) with durationMs is also anchored.
            (
                15.0,
                {
                    "type": "tool_execution_end",
                    "toolCallId": "c_end_only",
                    "toolName": "read",
                    "result": "ok",
                    "durationMs": 300,
                },
            ),
            (15.5, _pi_message_end(text="done")),
        ]
    )
    report = PiHarness()._read(proc, run_context())

    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert [t.duration_seconds for t in tool_turns] == [pytest.approx(0.45)]
    # [9.55, 10.0] + [14.7, 15.0] = 0.75s.
    assert report.tool_seconds == pytest.approx(0.75)


def test_pi_tool_time_preserves_first_start_ts_and_guards_non_finite() -> None:
    proc = ProcessResult(
        stdout="",
        stderr="",
        returncode=0,
        timed_out=False,
        stdout_lines=[
            (
                10.0,
                json.dumps(
                    {
                        "type": "tool_execution_start",
                        "toolCallId": "c1",
                        "toolName": "bash",
                        "args": {},
                    }
                ),
            ),
            # Duplicate start must not overwrite 10.0.
            (
                12.0,
                json.dumps(
                    {
                        "type": "tool_execution_start",
                        "toolCallId": "c1",
                        "toolName": "bash",
                        "args": {},
                    }
                ),
            ),
            (
                13.5,
                json.dumps(
                    {
                        "type": "tool_execution_end",
                        "toolCallId": "c1",
                        "toolName": "bash",
                        "result": "ok",
                    }
                ),
            ),
            (
                float("nan"),
                json.dumps(
                    {
                        "type": "tool_execution_start",
                        "toolCallId": "c_bad",
                        "toolName": "read",
                        "args": {},
                    }
                ),
            ),
            (
                True,
                json.dumps(
                    {
                        "type": "tool_execution_end",
                        "toolCallId": "c_bad",
                        "toolName": "read",
                        "result": "ok",
                    }
                ),
            ),
        ],
    )
    report = PiHarness()._read(proc, run_context())

    tool_turns = [t for t in report.transcript if t.role == "tool_use"]
    assert tool_turns[0].duration_seconds == pytest.approx(3.5)
    assert tool_turns[2].duration_seconds is None
    assert report.tool_seconds == pytest.approx(3.5)
