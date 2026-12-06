from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
from pathlib import Path

import pytest
from conftest import patch_cli_calls, run_context, timed_proc

from caliper.backends import mcp_server_of, normalize_backend
from caliper.harness import get_harness
from caliper.harness.antigravity import AntigravityHarness
from caliper.harness.base import HarnessConfigurationError, LoginRequired, ProcessResult
from caliper.schema.spec import McpServer
from caliper.skills import resolve_skills

# A real agy 1.5.9 stream: the agent reads an installed skill, runs the shell
# command it names, then answers (tool list trimmed, paths scrubbed).
_SKILL_AND_SHELL = (
    Path(__file__).parent / "fixtures" / "antigravity" / "skill_and_shell.jsonl"
)

# What agy 1.5.9 writes when it has no login and no terminal to sign in from.
_AUTH_REQUIRED_STDERR = (
    "Authentication required. Please visit the URL to log in:\n"
    "  https://accounts.google.com/o/oauth2/auth?client_id=x\n\n"
    "Waiting for authentication (timeout 60s)...\n"
)

_UNKNOWN_MODEL = {
    "event": "result",
    "result": {
        "conversation_id": "",
        "status": "ERROR",
        "response": "",
        "error": (
            'invalid model selection (--model "nope" --effort ""): model nope '
            "is not recognized as a known model or custom model in settings\n"
            "Available models:\n  Gemini 3.8 Flash (Medium)"
        ),
        "num_turns": 0,
        "finished_reason": "error",
    },
}


def _version(cmd):
    return subprocess.CompletedProcess(cmd, 0, stdout="1.5.9\n", stderr="")


def _fake_agy(monkeypatch, *, stdout="", stderr="", returncode=0) -> list:
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        if cmd[1:] == ["--version"]:
            return _version(cmd)
        return subprocess.CompletedProcess(
            cmd, returncode, stdout=stdout, stderr=stderr
        )

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n, **_: "agy")
    patch_cli_calls(monkeypatch, fake_run)
    return calls


def _run(tmp_path, **overrides):
    fields = {"isolated_home": str(tmp_path), "workdir": str(tmp_path / "work")}
    return AntigravityHarness().run(run_context(**{**fields, **overrides}))


def test_antigravity_is_registered_with_an_agy_alias() -> None:
    assert normalize_backend("agy") == "antigravity"
    assert isinstance(get_harness("agy", model="m"), AntigravityHarness)


def test_antigravity_sends_the_prompt_on_stdin_and_installs_the_skill(
    monkeypatch, tmp_path
) -> None:
    skill_dir = tmp_path / "src"
    skill_dir.mkdir()
    (skill_dir / "SKILL.md").write_text(
        "---\nname: careful\ndescription: test\n---\n\nUse caliper carefully."
    )
    refs = resolve_skills([str(skill_dir / "SKILL.md")], tmp_path)
    calls = _fake_agy(monkeypatch)

    # A flag-shaped prompt: agy refuses one as --print's value.
    _run(tmp_path, prompt="--version", skill_refs=refs, model="gemini-3.8-flash")

    cmd, kwargs = calls[1]
    assert cmd[0] == "agy"
    assert "--print" not in cmd
    assert cmd[cmd.index("--input-format") + 1] == "stream-json"
    assert cmd[cmd.index("--output-format") + 1] == "stream-json"
    assert cmd[cmd.index("--model") + 1] == "gemini-3.8-flash"
    assert "--dangerously-skip-permissions" in cmd
    assert "--version" not in cmd
    message = json.loads(kwargs["input"])
    assert message == {"event": "user", "message": {"content": "--version"}}
    # Discovered, never preloaded (docs/adr/0013).
    installed = tmp_path / ".gemini" / "antigravity-cli" / "skills" / "careful"
    assert (installed / "SKILL.md").exists()
    env = kwargs["env"]
    assert env["HOME"] == str(tmp_path)
    assert env["AGY_CLI_DISABLE_AUTO_UPDATE"] == "1"


def test_antigravity_omits_model_when_unspecified(monkeypatch, tmp_path) -> None:
    calls = _fake_agy(monkeypatch)

    _run(tmp_path)

    assert "--model" not in calls[1][0]


def test_antigravity_seeds_the_cli_settings(monkeypatch, tmp_path) -> None:
    real_home = tmp_path / "real"
    settings = real_home / ".gemini" / "antigravity-cli" / "settings.json"
    settings.parent.mkdir(parents=True)
    settings.write_text('{"modelProvider": "gemini"}')
    monkeypatch.setattr(Path, "home", lambda: real_home)
    _fake_agy(monkeypatch)

    attempt_home = tmp_path / "attempt"
    _run(attempt_home)

    seeded = attempt_home / ".gemini" / "antigravity-cli" / "settings.json"
    assert seeded.read_text() == '{"modelProvider": "gemini"}'


@pytest.mark.skipif(sys.platform != "darwin", reason="the macOS keychain")
def test_antigravity_links_the_login_keychain_into_the_attempt_home(
    monkeypatch, tmp_path
) -> None:
    real_home = tmp_path / "real"
    (real_home / "Library" / "Keychains").mkdir(parents=True)
    monkeypatch.setattr(Path, "home", lambda: real_home)
    _fake_agy(monkeypatch)

    attempt_home = tmp_path / "attempt"
    _run(attempt_home)

    link = attempt_home / "Library" / "Keychains"
    assert link.is_symlink()
    assert link.resolve() == (real_home / "Library" / "Keychains").resolve()
    # Invoked again into the same home (docs/adr/0019): the link is kept.
    _run(attempt_home)
    assert link.is_symlink()


def test_antigravity_does_not_grade_an_unparsed_stream(monkeypatch, tmp_path) -> None:
    _fake_agy(monkeypatch, stdout="not an event\n")

    result = _run(tmp_path)

    assert result.transcript == []
    assert result.final_output == ""


def test_antigravity_rejected_option_names_the_cli(monkeypatch, tmp_path) -> None:
    _fake_agy(
        monkeypatch,
        stderr="flags provided but not defined: -bogus\nUsage of agy:\n",
        returncode=2,
    )

    with pytest.raises(HarnessConfigurationError, match="does not accept an option"):
        _run(tmp_path)


def test_antigravity_reads_tool_calls_answer_and_usage(monkeypatch, tmp_path) -> None:
    _fake_agy(monkeypatch, stdout=_SKILL_AND_SHELL.read_text())

    result = _run(tmp_path)

    assert result.final_output == "The secret word is **PAMPLEMOUSSE**."
    assert [turn.role for turn in result.transcript] == [
        "tool_use",
        "tool_result",
        "tool_use",
        "tool_result",
        "assistant",
    ]
    read, _, shell, ran, _ = result.transcript
    assert read.tool_name == "read_file"
    # The path is what activation matches a skill read on.
    assert read.tool_input["Path"].endswith("secret-word/SKILL.md")
    assert shell.tool_input == {"CommandLine": "echo checked > proof.txt"}
    assert "Command exited with code 0." in ran.tool_output
    # Summed over the finished steps; agy's input is already non-cached.
    assert result.usage.input_tokens == 14079
    assert result.usage.output_tokens == 355
    assert result.usage.cache_read_tokens == 15099
    assert result.usage.total_tokens == 14079 + 355 + 15099
    assert not result.salvaged


def test_antigravity_joins_streamed_text_deltas_into_one_turn(
    monkeypatch, tmp_path
) -> None:
    def step(state, delta):
        return {
            "event": "step_update",
            "step_update": {
                "step_index": 1,
                "state": state,
                "step_type": "agent_response",
                "text_delta": delta,
            },
        }

    events = [step("ACTIVE", "Hel"), step("ACTIVE", "lo"), step("DONE", "\n")]
    _fake_agy(monkeypatch, stdout="\n".join(json.dumps(e) for e in events))

    result = _run(tmp_path)

    assert [turn.content for turn in result.transcript] == ["Hello"]
    # No result event (a timeout cuts it off): the last turn is the answer.
    assert result.final_output == "Hello"


def test_antigravity_missing_cli_raises_configuration_error(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: None)
    monkeypatch.setattr(AntigravityHarness, "cli_candidates", lambda self: ())

    with pytest.raises(HarnessConfigurationError, match="Antigravity CLI is not"):
        _run(tmp_path)


def test_antigravity_without_a_login_asks_to_sign_in(monkeypatch, tmp_path) -> None:
    _fake_agy(monkeypatch, stderr=_AUTH_REQUIRED_STDERR, returncode=1)
    installed = tmp_path / "bin" / "agy"
    installed.parent.mkdir()
    installed.write_text("")
    monkeypatch.setenv("AGY_CLI_PATH", str(installed))

    with pytest.raises(LoginRequired, match="Authentication required") as exc:
        _run(tmp_path)

    # Bare `agy` opens its TUI, so there is no command to offer; the message
    # names the binary caliper resolved, which may not be the one on PATH.
    assert exc.value.command is None
    assert f"Caliper ran {installed}" in str(exc.value)
    assert "once with no arguments to sign in" in str(exc.value)


def test_antigravity_unknown_model_stops_the_run(monkeypatch, tmp_path) -> None:
    _fake_agy(monkeypatch, stdout=json.dumps(_UNKNOWN_MODEL), returncode=1)

    with pytest.raises(HarnessConfigurationError) as exc:
        _run(tmp_path, model="nope")

    assert type(exc.value) is HarnessConfigurationError
    message = str(exc.value)
    assert message.startswith("Antigravity CLI cannot run the requested model")
    assert "invalid model selection" in message
    assert "`agy models`" in message
    assert "`--model antigravity:<model>`" in message


def test_antigravity_judge_reads_the_result_answer(monkeypatch, tmp_path) -> None:
    result_event = {
        "event": "result",
        "result": {"status": "SUCCESS", "response": '{"pass": true}\n'},
    }
    calls = _fake_agy(monkeypatch, stdout=json.dumps(result_event))

    result = AntigravityHarness().run_prompt("--grade this", cwd=str(tmp_path))

    assert result.text == '{"pass": true}'
    assert result.error is None
    cmd, kwargs = calls[-1]
    assert "--dangerously-skip-permissions" not in cmd
    assert json.loads(kwargs["input"])["message"]["content"] == "--grade this"


def test_antigravity_judge_on_an_unknown_model_names_the_judge_flag(
    monkeypatch, tmp_path
) -> None:
    _fake_agy(monkeypatch, stdout=json.dumps(_UNKNOWN_MODEL), returncode=1)

    with pytest.raises(HarnessConfigurationError) as exc:
        AntigravityHarness(model="nope").run_prompt("anything", cwd=str(tmp_path))

    message = str(exc.value)
    assert message.startswith("The antigravity judge cannot run.")
    assert "`--judge-model antigravity:<model>`" in message


def test_antigravity_writes_declared_mcp_servers_into_the_attempt_config(
    monkeypatch, tmp_path
) -> None:
    real_home = tmp_path / "real"
    user_config = real_home / ".gemini" / "config" / "mcp_config.json"
    user_config.parent.mkdir(parents=True)
    # agy's installer leaves an empty file behind; it reads as no servers.
    user_config.write_text("")
    monkeypatch.setattr(Path, "home", lambda: real_home)
    monkeypatch.setenv("MCP_TOKEN", "s3cret")
    monkeypatch.setattr(
        "caliper.harness.mcp.preflight_stdio_servers", lambda *a, **kw: None
    )
    _fake_agy(monkeypatch)

    attempt_home = tmp_path / "attempt"
    result = _run(
        attempt_home,
        mcp_servers={
            "echo": McpServer(command="python3", args=["echo.py"]),
            "remote": McpServer(
                type="http",
                url="https://x/mcp",
                headers={"Authorization": "Bearer ${MCP_TOKEN}"},
            ),
        },
        spec_mcp_names=frozenset({"echo", "remote"}),
    )

    written = attempt_home / ".gemini" / "config" / "mcp_config.json"
    assert json.loads(written.read_text()) == {
        "mcpServers": {
            "echo": {"command": "python3", "args": ["echo.py"]},
            "remote": {
                "url": "https://x/mcp",
                "headers": {"Authorization": "Bearer s3cret"},
            },
        }
    }
    if os.name == "posix":
        assert stat.S_IMODE(written.stat().st_mode) == 0o600
    # The user's real config is never touched.
    assert user_config.read_text() == ""
    assert result.loaded_user_customizations is None


def test_antigravity_names_a_lazy_mcp_call_by_its_server_and_tool(
    monkeypatch, tmp_path
) -> None:
    parameters = {"Arguments": {"q": 1}, "ServerName": "echo", "ToolName": "word"}
    step = {
        "event": "step_update",
        "step_update": {
            "step_index": 4,
            "state": "DONE",
            "step_type": "tool",
            "tool_name": "call_mcp_tool",
            "tool_info": {
                "name": "call_mcp_tool",
                "parameters": parameters,
                "output": "caliper",
            },
        },
    }
    _fake_agy(monkeypatch, stdout=json.dumps(step))

    result = _run(tmp_path)

    call, answer = result.transcript
    assert call.tool_name == "mcp_echo_word"
    assert call.tool_input == {"q": 1}
    assert answer.tool_output == "caliper"
    assert mcp_server_of(call.tool_name, ["echo"], "antigravity") == "echo"


def test_antigravity_loads_user_rules_and_every_user_skill_dir(
    monkeypatch, tmp_path
) -> None:
    real_home = tmp_path / "real"
    gemini = real_home / ".gemini"
    for root, name in [
        (gemini / "antigravity-cli" / "skills", "cli-skill"),
        (gemini / "skills", "shared-skill"),
        (gemini / "config" / "skills", "app-skill"),
        # A skill the CLI's own dir already names: that one wins.
        (gemini / "skills", "cli-skill"),
    ]:
        skill = root / name
        skill.mkdir(parents=True, exist_ok=True)
        if not (skill / "SKILL.md").exists():
            (skill / "SKILL.md").write_text(
                f"---\nname: {name}\ndescription: test\n---\n{root.name}"
            )
    (gemini / "GEMINI.md").write_text("rules")
    (gemini / "config").mkdir(exist_ok=True)
    (gemini / "config" / "AGENTS.md").write_text("more rules")
    (gemini / "config" / "mcp_config.json").write_text(
        '{"mcpServers": {"mine": {"command": "mine"}}}'
    )
    monkeypatch.setattr(Path, "home", lambda: real_home)
    _fake_agy(monkeypatch)

    attempt_home = tmp_path / "attempt"
    result = _run(attempt_home, user_customizations=True)

    attempt_gemini = attempt_home / ".gemini"
    installed = attempt_gemini / "antigravity-cli" / "skills"
    assert sorted(p.name for p in installed.iterdir()) == [
        "app-skill",
        "cli-skill",
        "shared-skill",
    ]
    assert (installed / "cli-skill" / "SKILL.md").read_text().endswith("skills")
    assert (attempt_gemini / "GEMINI.md").read_text() == "rules"
    assert (attempt_gemini / "config" / "AGENTS.md").read_text() == "more rules"
    assert result.loaded_user_customizations == [
        "mcp:mine",
        "rules:GEMINI.md",
        "rules:config/AGENTS.md",
        "skill:app-skill",
        "skill:cli-skill",
        "skill:shared-skill",
    ]


def test_antigravity_refuses_planted_history_by_design() -> None:
    harness = AntigravityHarness()

    assert harness.supports_mcp
    assert not harness.supports_history
    assert "SQLite" in harness.history_unsupported_hint


@pytest.mark.parametrize("judge", [False, True])
def test_antigravity_missing_gemini_api_key_stops_the_run(
    monkeypatch, tmp_path, judge
) -> None:
    # agy 1.5.9's startup error, before any model request.
    _fake_agy(
        monkeypatch,
        stderr=(
            'modelProvider is set to "gemini" in settings.json, but the '
            "GEMINI_API_KEY environment variable is not set. Set GEMINI_API_KEY "
            'to your Gemini API key, or remove "modelProvider" from '
            "settings.json to use the default backend.\n"
        ),
        returncode=1,
    )

    invoke = (
        (lambda: AntigravityHarness().run_prompt("Reply OK.", cwd=str(tmp_path)))
        if judge
        else (lambda: _run(tmp_path))
    )
    with pytest.raises(HarnessConfigurationError, match="GEMINI_API_KEY") as exc:
        invoke()

    assert type(exc.value) is HarnessConfigurationError
    assert "Export `GEMINI_API_KEY`" in str(exc.value)


def test_antigravity_preserves_an_explicit_adc_credential_file(
    monkeypatch, tmp_path
) -> None:
    credentials = str(tmp_path / "external-adc.json")
    monkeypatch.setenv("AGY_ADC_AUTH", "true")
    monkeypatch.setenv("GOOGLE_APPLICATION_CREDENTIALS", credentials)
    calls = _fake_agy(monkeypatch)

    _run(tmp_path / "attempt")

    env = calls[1][1]["env"]
    assert env["AGY_ADC_AUTH"] == "true"
    assert env["GOOGLE_APPLICATION_CREDENTIALS"] == credentials


@pytest.mark.parametrize(
    "relative_root",
    ["antigravity-cli/skills", "skills", "config/skills"],
)
def test_antigravity_only_loads_direct_user_skill_children(
    monkeypatch, tmp_path, relative_root
) -> None:
    # agy 1.5.9's /skills lists direct, and skips group/nested.
    real_home = tmp_path / "real"
    root = real_home / ".gemini" / relative_root
    for relative, name in [("direct", "direct"), ("group/nested", "nested")]:
        skill = root / relative
        skill.mkdir(parents=True)
        (skill / "SKILL.md").write_text(
            f"---\nname: {name}\ndescription: test\n---\nNo actions."
        )
    monkeypatch.setattr(Path, "home", lambda: real_home)
    _fake_agy(monkeypatch)

    attempt_home = tmp_path / "attempt"
    result = _run(attempt_home, user_customizations=True)

    installed = attempt_home / ".gemini" / "antigravity-cli" / "skills"
    assert sorted(p.name for p in installed.iterdir()) == ["direct"]
    assert result.loaded_user_customizations == ["skill:direct"]


def test_antigravity_windows_profile_uses_the_attempt_home(
    monkeypatch, tmp_path
) -> None:
    monkeypatch.setattr(sys, "platform", "win32")
    monkeypatch.setenv("USERPROFILE", str(tmp_path / "real-home"))
    real_appdata = tmp_path / "real-appdata"
    adc = real_appdata / "gcloud" / "application_default_credentials.json"
    adc.parent.mkdir(parents=True)
    adc.write_text('{"type": "authorized_user"}')
    monkeypatch.setenv("APPDATA", str(real_appdata))
    attempt_home = tmp_path / "attempt"
    ctx = run_context(isolated_home=str(attempt_home))

    harness = AntigravityHarness()
    harness.stage_home(ctx)
    env = harness._environment(ctx)

    assert env["HOME"] == str(attempt_home)
    assert env["USERPROFILE"] == str(attempt_home)
    assert env["APPDATA"] == str(attempt_home / "AppData" / "Roaming")
    assert env["LOCALAPPDATA"] == str(attempt_home / "AppData" / "Local")
    seeded_adc = (
        attempt_home
        / "AppData"
        / "Roaming"
        / "gcloud"
        / "application_default_credentials.json"
    )
    assert seeded_adc.read_text() == '{"type": "authorized_user"}'


def test_antigravity_judge_disables_auto_update(monkeypatch, tmp_path) -> None:
    calls = _fake_agy(monkeypatch)

    AntigravityHarness().run_prompt("Grade this.", cwd=str(tmp_path))

    _, kwargs = calls[-1]
    assert kwargs["env"]["AGY_CLI_DISABLE_AUTO_UPDATE"] == "1"


def test_antigravity_user_skill_precedence_and_stray_root_file(
    monkeypatch, tmp_path
) -> None:
    # agy 1.5.9 prefers antigravity-cli/skills > config/skills > skills, and
    # ignores a stray SKILL.md placed directly inside a global skills root.
    real_home = tmp_path / "real"
    for relative_root, body in [
        ("skills", "from-legacy-skills"),
        ("config/skills", "from-config-skills"),
    ]:
        root = real_home / ".gemini" / relative_root
        (root / "same").mkdir(parents=True)
        (root / "same" / "SKILL.md").write_text(
            f"---\nname: same\ndescription: test\n---\n{body}"
        )
        (root / "SKILL.md").write_text("---\nname: stray\ndescription: test\n---\n")
    monkeypatch.setattr(Path, "home", lambda: real_home)
    _fake_agy(monkeypatch)

    attempt_home = tmp_path / "attempt"
    result = _run(attempt_home, user_customizations=True)

    installed = attempt_home / ".gemini" / "antigravity-cli" / "skills"
    assert (installed / "same" / "SKILL.md").read_text().endswith("from-config-skills")
    assert result.loaded_user_customizations == ["skill:same"]


@pytest.mark.skipif(os.name == "nt", reason="symlinks need privileges on Windows")
def test_antigravity_loads_direct_symlink_to_a_nested_pack_skill(
    monkeypatch, tmp_path
) -> None:
    real_home = tmp_path / "real"
    root = real_home / ".gemini" / "skills"
    nested = root / "anthropics" / "pdf"
    nested.mkdir(parents=True)
    (nested / "SKILL.md").write_text(
        "---\nname: pdf\ndescription: PDF helper\n---\nBody."
    )
    (root / "pdf").symlink_to(nested, target_is_directory=True)
    monkeypatch.setattr(Path, "home", lambda: real_home)
    _fake_agy(monkeypatch)

    attempt_home = tmp_path / "attempt"
    result = _run(attempt_home, user_customizations=True)

    assert result.loaded_user_customizations == ["skill:pdf"]


# --- tool time ---------------------------------------------------------------


def _agy_ev(idx: int, state: str, kind: str = "tool", **kw) -> dict:
    step = {"step_index": idx, "state": state, "step_type": kind, **kw}
    return {"event": "step_update", "step_update": step}


def _agy_tool(
    idx: int, state: str, name: str | None = None, dur: float | None = None, **info
) -> dict:
    kw: dict[str, object] = {} if dur is None else {"duration_seconds": dur}
    kw |= {"tool_name": name} if name else {}
    if info or (name and state != "ACTIVE"):
        kw["tool_info"] = {"name": name, "parameters": {}, **info}
    return _agy_ev(idx, state, **kw)


def _agy_res(status: str = "SUCCESS", response: str = "Done", **kw) -> dict:
    return {"event": "result", "result": {"status": status, "response": response, **kw}}


def test_antigravity_fixture_tool_durations(monkeypatch, tmp_path) -> None:
    _fake_agy(monkeypatch, stdout=_SKILL_AND_SHELL.read_text())
    res = _run(tmp_path)
    durs = [t.duration_seconds for t in res.transcript if t.role == "tool_use"]
    assert durs == [pytest.approx(0.219723), pytest.approx(1.841621)]
    assert res.tool_seconds == pytest.approx(0.219723 + 1.841621)


def test_antigravity_live_parallel_union_dedupe_and_active_fallback() -> None:
    # 2:[10,12] U 3:[11,12.5]=2.5; dup 3 skipped; fast 4:+0.015; fallback 5:+1.4, 6:+0.6.
    events = [
        (10.0, _agy_tool(2, "ACTIVE", "bash")),
        (11.0, _agy_tool(3, "ACTIVE", "read_file")),
        (12.0, _agy_tool(2, "DONE", "bash", 2.0, output="ok")),
        (12.5, _agy_tool(3, "DONE", "read_file", 1.5, output="ok")),
        (13.0, _agy_tool(3, "DONE", "read_file", 1.5, output="ok")),
        (15.0, _agy_tool(4, "DONE", "stat", 0.015, output="ok")),
        (16.0, _agy_tool(5, "ACTIVE", "grep")),
        (17.4, _agy_tool(5, "DONE", "grep", output="hit")),
        (18.0, _agy_tool(6, "ACTIVE", "bash")),
        (18.6, _agy_tool(6, "ERROR", "bash", error="boom")),
    ]
    rep = AntigravityHarness()._read(timed_proc(events))
    uses = [t for t in rep.transcript if t.role == "tool_use"]
    assert [t.tool_name for t in uses] == ["bash", "read_file", "stat", "grep", "bash"]
    want = [pytest.approx(x) for x in (2.0, 1.5, 0.015, 1.4, 0.6)]
    assert [t.duration_seconds for t in uses] == want
    assert rep.tool_seconds == pytest.approx(2.5 + 0.015 + 1.4 + 0.6)


def test_antigravity_errored_tools_and_dedupe(monkeypatch, tmp_path) -> None:
    events = [
        _agy_tool(1, "PENDING", "cmd"),
        _agy_tool(1, "ACTIVE", "cmd"),
        _agy_tool(1, "ERROR", "cmd", 0.85, error={"message": "failed"}),
        _agy_tool(1, "ERROR", "cmd", 0.85),
        _agy_tool(2, "ERROR", dur=0.4),
    ]
    _fake_agy(monkeypatch, stdout="\n".join(json.dumps(e) for e in events))
    res = _run(tmp_path)
    uses = [t for t in res.transcript if t.role == "tool_use"]
    outs = [t.tool_output for t in res.transcript if t.role == "tool_result"]
    assert [(t.tool_name, t.duration_seconds) for t in uses] == [
        ("cmd", pytest.approx(0.85))
    ]
    assert (outs, res.tool_seconds) == (["failed"], pytest.approx(1.25))


def test_antigravity_closes_hung_active_tools_on_timeout() -> None:
    read, approx = AntigravityHarness()._read, pytest.approx
    mcp = {"ServerName": "echo", "ToolName": "slow", "Arguments": {"x": 1}}
    events = [
        (1.0, _agy_tool(1, "ACTIVE", "read_file")),
        (2.5, _agy_tool(1, "DONE", "read_file", 1.5, output="ok")),
        (4.0, _agy_tool(2, "ACTIVE", "run_command")),
        (4.5, _agy_tool(2, "ACTIVE", "run_command", parameters={"cmd": "sleep 99"})),
        (5.0, _agy_ev(3, "ACTIVE", "subagent")),
        (6.0, _agy_tool(4, "ACTIVE", "call_mcp_tool", parameters=mcp)),
    ]
    rep = read(timed_proc(events, timed_out=True, end_monotonic=10.0))
    uses = [t for t in rep.transcript if t.role == "tool_use"]
    assert rep.tool_seconds == approx(7.5)
    assert [t.tool_name for t in uses] == ["read_file", "run_command", "mcp_echo_slow"]
    assert [t.duration_seconds for t in uses] == [approx(1.5), approx(6.0), approx(4.0)]
    assert (uses[1].tool_input, uses[2].tool_input) == ({"cmd": "sleep 99"}, {"x": 1})
    assert len([t for t in rep.transcript if t.role == "tool_result"]) == 1
    h_evs = [(3.0, _agy_tool(1, "ACTIVE", "bash"))]
    hung = read(timed_proc(h_evs, timed_out=True, end_monotonic=8.0))
    five = approx(5.0)
    assert (hung.tool_seconds, hung.transcript[0].duration_seconds) == (five, five)


def test_antigravity_subagent_and_zero_vs_untimed(monkeypatch, tmp_path) -> None:
    read = AntigravityHarness()._read
    sub = _agy_ev(1, "DONE", "subagent", duration_seconds=14.0)
    resp = _agy_ev(1, "DONE", "agent_response", text_delta="Hi")
    rv = _agy_res(duration_seconds=16.0)
    sub_tool = [_agy_ev(1, "ACTIVE", "subagent"), sub, _agy_tool(2, "DONE", "r", 1.2)]
    cases = [
        ([*sub_tool, rv], pytest.approx(1.2)),
        ([sub, rv], 0.0),
        ([resp, rv], 0.0),
        ([resp], None),
    ]
    for i, (evs, want) in enumerate(cases):
        _fake_agy(monkeypatch, stdout="\n".join(json.dumps(e) for e in evs))
        assert _run(tmp_path / f"c{i}").tool_seconds == want
    assert read(timed_proc([(1.0, resp)])).tool_seconds == 0.0
    failed = _agy_res("ERROR", "", error="oops", duration_seconds=0.5)
    assert read(ProcessResult(json.dumps(failed), "", 1, False)).tool_seconds is None
