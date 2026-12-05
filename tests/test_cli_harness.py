"""What every CLI-agent backend does the same way.

These are the chores :class:`CliHarness` owns — seeding the isolated home,
locating the CLI, building the environment, and reading the stream's tail. Each
claim is made once here and parameterized over every backend, so a new one
inherits the suite by existing rather than by copying assertions.

The adapters' own test files still carry claims of their own that overlap these
(hermes asserts its neutral seeding to pin docs/adr/0005, for one) — those are
kept deliberately: they test the *backend's* stance, not the shared chore, and
would need writing again the day the shared implementation grew an exception.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
from conftest import ScriptedHarness, run_context

from caliper.backends import BACKENDS
from caliper.harness import get_harness
from caliper.harness.antigravity import AntigravityHarness
from caliper.harness.base import (
    AgentReport,
    CliHarness,
    ConversationTurn,
    HarnessBackend,
    HarnessConfigurationError,
    ProcessResult,
)
from caliper.harness.claude_code import ClaudeCodeHarness
from caliper.harness.codex import CodexHarness
from caliper.harness.hermes import HermesHarness
from caliper.harness.opencode import OpenCodeHarness
from caliper.harness.pi import JUDGE_FLAGS, PiHarness
from caliper.harness.refusal import RefusalKind
from caliper.runner import run
from caliper.schema.results import Outcome
from caliper.schema.spec import EvalSpec, TaskSpec

ALL_BACKENDS = [
    ClaudeCodeHarness,
    CodexHarness,
    HermesHarness,
    PiHarness,
    OpenCodeHarness,
    AntigravityHarness,
]
SEED_INVENTORIES = [
    (
        ClaudeCodeHarness,
        {".claude.json": "claude config", ".claude/.credentials.json": "claude auth"},
    ),
    (CodexHarness, {".codex/auth.json": "codex auth"}),
    (
        HermesHarness,
        {
            ".hermes/auth.json": "hermes auth",
            ".hermes/.env": "hermes env",
        },
    ),
    (
        PiHarness,
        {
            ".pi/agent/auth.json": "pi auth",
            ".pi/agent/models.json": "pi models",
        },
    ),
    (OpenCodeHarness, {".local/share/opencode/auth.json": "opencode auth"}),
    (
        AntigravityHarness,
        {
            ".gemini/antigravity-cli/settings.json": "agy settings",
            (
                "AppData/Roaming/gcloud/application_default_credentials.json"
                if sys.platform == "win32"
                else ".config/gcloud/application_default_credentials.json"
            ): "gcloud auth",
        },
    ),
]

# Where each seed file comes from when the operator points the CLI at another
# config home: the CLI's own variable, and each file's path inside that home.
# claude-code keeps .claude.json beside ~/.claude by default, but inside
# CLAUDE_CONFIG_DIR when it is set. opencode keeps its logins in the XDG data
# home, under its own directory.
CONFIG_HOME_SOURCES = [
    (
        ClaudeCodeHarness,
        "CLAUDE_CONFIG_DIR",
        {
            ".claude.json": ".claude.json",
            ".claude/.credentials.json": ".credentials.json",
        },
    ),
    (CodexHarness, "CODEX_HOME", {".codex/auth.json": "auth.json"}),
    (
        HermesHarness,
        "HERMES_HOME",
        {".hermes/auth.json": "auth.json", ".hermes/.env": ".env"},
    ),
    (
        PiHarness,
        "PI_CODING_AGENT_DIR",
        {
            ".pi/agent/auth.json": "auth.json",
            ".pi/agent/models.json": "models.json",
        },
    ),
    (
        OpenCodeHarness,
        "XDG_DATA_HOME",
        {".local/share/opencode/auth.json": "opencode/auth.json"},
    ),
]

# The backends that spawn the binary ``cli_path`` finds. claude-code is
# absent on purpose: it spawns a bare ``claude`` and leaves the lookup to the
# attempt's PATH, so it resolves its binary there rather than through
# ``cli_path``.
DISCOVERING_BACKENDS = [
    CodexHarness,
    HermesHarness,
    PiHarness,
    OpenCodeHarness,
    AntigravityHarness,
]


def _prepared(harness: CliHarness, tmp_path: Path):
    """Stage the attempt's isolated home and return the context."""
    ctx = run_context(isolated_home=str(tmp_path / "home"))
    Path(ctx.isolated_home).mkdir(parents=True, exist_ok=True)
    harness.stage_home(ctx)
    return ctx


def _staged_files(harness: CliHarness, ctx) -> dict[str, str]:
    """Every file staging left in the home, but the ``cli_config`` it rewrites."""
    home = Path(ctx.isolated_home)
    rewritten = (
        harness.attempt_config_home(ctx) / harness.cli_config.path
        if harness.cli_config is not None
        else None
    )
    return {
        path.relative_to(home).as_posix(): path.read_text()
        for path in home.rglob("*")
        if path.is_file() and path != rewritten
    }


@pytest.fixture(autouse=True)
def _no_keychain(monkeypatch):
    """No backend shells out to the macOS Keychain during these tests."""
    monkeypatch.setattr(CliHarness, "_capture_output", lambda *a, **k: None)


# --- seeding the isolated home ----------------------------------------------


def test_every_backend_has_a_seed_inventory() -> None:
    """The inventories are literal, so a new backend must add its own."""
    assert [backend for backend, _ in SEED_INVENTORIES] == ALL_BACKENDS
    assert set(ALL_BACKENDS) == {type(get_harness(name)) for name in BACKENDS}


@pytest.mark.parametrize(("backend", "inventory"), SEED_INVENTORIES)
def test_seeds_declared_files_verbatim(
    backend, inventory, monkeypatch, tmp_path
) -> None:
    """The backend's required auth/config inventory is copied verbatim (ADR-0012)."""
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")
    harness = backend()
    home = tmp_path / "home"
    ctx = run_context(isolated_home=str(home))
    for relative, contents in inventory.items():
        # Where the backend keeps the user's copy: not always under the real
        # home (hermes on Windows, docs/adr/0037).
        source = harness.user_path(home / relative, ctx)
        source.parent.mkdir(parents=True, exist_ok=True)
        source.write_text(contents)

    harness.stage_home(ctx)

    assert _staged_files(harness, ctx) == inventory


@pytest.mark.parametrize(("backend", "inventory"), SEED_INVENTORIES)
def test_seeding_skips_files_the_user_does_not_have(
    backend, inventory, monkeypatch, tmp_path
) -> None:
    """Missing real config files leave the isolated inventory empty."""
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "empty")
    harness = backend()
    home = tmp_path / "home"
    ctx = run_context(isolated_home=str(home))

    harness.stage_home(ctx)

    assert not any((home / relative).exists() for relative in inventory)
    assert _staged_files(harness, ctx) == {}


def test_every_configurable_backend_names_its_config_home_variable() -> None:
    # agy always uses ~/.gemini and has no config-home override.
    assert [backend for backend, _, _ in CONFIG_HOME_SOURCES] == [
        backend for backend in ALL_BACKENDS if backend is not AntigravityHarness
    ]


@pytest.mark.parametrize(("backend", "variable", "sources"), CONFIG_HOME_SOURCES)
def test_seeds_from_the_config_home_the_operator_points_the_cli_at(
    backend, variable, sources, monkeypatch, tmp_path
) -> None:
    """The judge runs in the operator's env, so attempts must log in the same way (#112)."""
    real = tmp_path / "real"
    monkeypatch.setattr(Path, "home", lambda: real)
    harness = backend()
    home = tmp_path / "home"
    ctx = run_context(isolated_home=str(home))
    selected = tmp_path / "selected"
    selected.mkdir()
    monkeypatch.setenv(variable, str(selected))
    for relative, inside in sources.items():
        (selected / inside).parent.mkdir(parents=True, exist_ok=True)
        (selected / inside).write_text(f"selected {inside}")
        # The default home holds another account, which must not be seeded.
        monkeypatch.delenv(variable)
        default = harness.user_path(home / relative, ctx)
        monkeypatch.setenv(variable, str(selected))
        default.parent.mkdir(parents=True, exist_ok=True)
        default.write_text("default account")

    harness.stage_home(ctx)

    assert {relative: (home / relative).read_text() for relative in sources} == {
        relative: f"selected {inside}" for relative, inside in sources.items()
    }


@pytest.mark.parametrize(("backend", "variable", "sources"), CONFIG_HOME_SOURCES)
def test_a_config_home_that_is_not_a_directory_stops_the_run(
    backend, variable, sources, monkeypatch, tmp_path
) -> None:
    """Seeding nothing would only surface later, as a login failure per attempt."""
    monkeypatch.setenv(variable, str(tmp_path / "missing"))

    with pytest.raises(HarnessConfigurationError) as raised:
        backend()._ensure_ready(run_context(isolated_home=str(tmp_path / "home")))

    assert variable in str(raised.value)
    assert str(tmp_path / "missing") in str(raised.value)


# The variable each attempt runs with: its own isolated config home, or unset
# where the CLI's default layout under the isolated HOME is the attempt's.
ATTEMPT_CONFIG_HOMES = [
    (ClaudeCodeHarness, "CLAUDE_CONFIG_DIR", None),
    (CodexHarness, "CODEX_HOME", ".codex"),
    (HermesHarness, "HERMES_HOME", ".hermes"),
    (PiHarness, "PI_CODING_AGENT_DIR", ".pi/agent"),
    (OpenCodeHarness, "XDG_CONFIG_HOME", None),
    (OpenCodeHarness, "XDG_DATA_HOME", None),
]


@pytest.mark.parametrize(("backend", "variable", "inside"), ATTEMPT_CONFIG_HOMES)
def test_an_attempt_runs_on_its_own_config_home_never_the_operators(
    backend, variable, inside, monkeypatch, tmp_path
) -> None:
    monkeypatch.setenv(variable, str(tmp_path / "selected"))
    if sys.platform == "win32" and backend is HermesHarness:
        pytest.skip("the Windows hermes home is a junction under the root (ADR 0037)")
    home = tmp_path / "home"

    env = backend()._environment(run_context(isolated_home=str(home)))

    assert env.get(variable) == (str(home / inside) if inside else None)


# Where each attempt's config home sits inside its isolated home: the same
# place the operator's sits inside theirs (docs/CONTEXT.md → Config home).
CONFIG_HOMES = [
    (ClaudeCodeHarness, ".claude"),
    (CodexHarness, ".codex"),
    (HermesHarness, ".hermes"),
    (PiHarness, ".pi/agent"),
    (OpenCodeHarness, ".config/opencode"),
    (AntigravityHarness, ".gemini"),
]


@pytest.mark.parametrize(("backend", "inside"), CONFIG_HOMES)
def test_the_attempts_config_home_holds_its_skills_root(
    backend, inside, tmp_path
) -> None:
    harness = backend()
    home = tmp_path / "home"
    ctx = run_context(isolated_home=str(home))

    assert harness.attempt_config_home(ctx) == home / inside
    skills = "antigravity-cli/skills" if backend is AntigravityHarness else "skills"
    assert harness.skills_root(ctx) == home / inside / skills


@pytest.mark.parametrize(("backend", "inside"), CONFIG_HOMES)
def test_the_attempts_config_home_exists_even_with_nothing_to_seed(
    backend, inside, monkeypatch, tmp_path
) -> None:
    """codex refuses a CODEX_HOME that does not exist, rather than creating it."""
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "empty")
    harness = backend()

    ctx = _prepared(harness, tmp_path)

    assert (Path(ctx.isolated_home) / inside).is_dir()


# --- locating the CLI --------------------------------------------------------


@pytest.mark.parametrize("backend", DISCOVERING_BACKENDS)
def test_cli_path_env_var_overrides_discovery(backend, monkeypatch, tmp_path) -> None:
    harness = backend()
    override = tmp_path / "custom-cli"
    override.write_text("")
    monkeypatch.setenv(harness.cli_path_env_var, str(override))
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "/usr/bin/x")

    assert harness.cli_path() == str(override)


@pytest.mark.parametrize("backend", DISCOVERING_BACKENDS)
def test_stale_cli_path_falls_through_to_discovery(
    backend, monkeypatch, tmp_path
) -> None:
    """A pointer at a binary that is gone must not fail the run by itself.

    The override names a path, not an intent to fail: an export left over from a
    reinstall should let discovery proceed rather than produce "CLI not found"
    while the CLI sits on PATH.
    """
    harness = backend()
    monkeypatch.setenv(harness.cli_path_env_var, str(tmp_path / "deleted"))
    monkeypatch.setattr(backend, "cli_candidates", lambda _self: ())
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "/usr/bin/x")

    assert harness.cli_path() == "/usr/bin/x"


@pytest.mark.parametrize("backend", DISCOVERING_BACKENDS)
def test_path_cli_beats_an_installed_candidate(backend, monkeypatch, tmp_path) -> None:
    """The CLI the user's shell runs wins over one bundled in an app.

    A bundle updates on the app's schedule: a stale one rejected models the
    shell's CLI accepted.
    """
    harness = backend()
    bundled = tmp_path / "bundled-cli"
    bundled.write_text("")
    monkeypatch.delenv(harness.cli_path_env_var, raising=False)
    monkeypatch.setattr(backend, "cli_candidates", lambda _self: (bundled,))
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "/usr/bin/x")

    assert harness.cli_path() == "/usr/bin/x"


@pytest.mark.parametrize("backend", DISCOVERING_BACKENDS)
def test_candidate_is_used_when_path_has_no_cli(backend, monkeypatch, tmp_path) -> None:
    harness = backend()
    bundled = tmp_path / "bundled-cli"
    bundled.write_text("")
    monkeypatch.delenv(harness.cli_path_env_var, raising=False)
    monkeypatch.setattr(backend, "cli_candidates", lambda _self: (bundled,))
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: None)

    assert harness.cli_path() == str(bundled)


@pytest.mark.parametrize("backend", DISCOVERING_BACKENDS)
def test_cli_path_is_none_when_nothing_is_installed(backend, monkeypatch) -> None:
    harness = backend()
    monkeypatch.delenv(harness.cli_path_env_var, raising=False)
    monkeypatch.setattr(backend, "cli_candidates", lambda _self: ())
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: None)

    assert harness.cli_path() is None


# --- the attempt's environment -----------------------------------------------


@pytest.mark.parametrize("backend", ALL_BACKENDS)
@pytest.mark.parametrize("platform", ["win32", "linux", "darwin"])
def test_windows_system_root_passthrough(backend, platform, monkeypatch) -> None:
    monkeypatch.setattr(sys, "platform", platform)
    monkeypatch.setenv("SystemRoot", r"C:\Windows")
    monkeypatch.setenv("USERPROFILE", r"C:\Users\operator")
    ctx = run_context()
    env = backend()._isolated_env(ctx)

    if platform == "win32":
        assert env["SystemRoot"] == r"C:\Windows"
        assert env["USERPROFILE"] == ctx.isolated_home
    else:
        assert "SystemRoot" not in env
        assert "USERPROFILE" not in env


@pytest.mark.skipif(sys.platform != "win32", reason="Windows Node startup regression")
def test_node_starts_in_windows_attempt_environment(tmp_path) -> None:
    node = shutil.which("node")
    if node is None:
        pytest.skip("Node is not installed")
    ctx = run_context(isolated_home=str(tmp_path))
    proc = subprocess.run(
        [node, "-e", "console.log('NODE_OK')"],
        env=CodexHarness()._environment(ctx),
        cwd=tmp_path,
        capture_output=True,
        encoding="utf-8",
        timeout=15,
    )

    assert proc.returncode == 0, proc.stderr
    assert proc.stdout.strip() == "NODE_OK"


@pytest.mark.parametrize("backend", ALL_BACKENDS)
def test_home_points_at_the_isolated_home(backend, monkeypatch, tmp_path) -> None:
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")
    harness = backend()
    ctx = _prepared(harness, tmp_path)

    assert harness._environment(ctx)["HOME"] == ctx.isolated_home


@pytest.mark.parametrize("backend", ALL_BACKENDS)
def test_extra_path_wins_over_the_real_path(backend, monkeypatch, tmp_path) -> None:
    """The run's own staged binaries come first, and only once.

    ``extra_path`` is how a run puts a shim ahead of the real tool; an entry that
    is already on PATH has to move to the front rather than merely appear twice,
    or the shim never runs.
    """
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")
    monkeypatch.setenv("PATH", f"/usr/bin{os.pathsep}/staged{os.pathsep}/bin")

    harness = backend()
    ctx = _prepared(harness, tmp_path)
    ctx.extra_path = ["/staged"]

    parts = harness._environment(ctx)["PATH"].split(os.pathsep)
    assert parts[0] == "/staged"
    assert parts.count("/staged") == 1


@pytest.mark.parametrize("backend", ALL_BACKENDS)
def test_locale_and_scratch_space_are_forwarded(backend, monkeypatch, tmp_path) -> None:
    """Locale and TMPDIR ride along; nothing else is inherited by default."""
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "real")
    monkeypatch.setenv("LANG", "en_GB.UTF-8")
    monkeypatch.setenv("TMPDIR", "/scratch")
    monkeypatch.setenv("AWS_SECRET_ACCESS_KEY", "leaked")

    harness = backend()
    env = harness._environment(_prepared(harness, tmp_path))

    assert env["LANG"] == "en_GB.UTF-8"
    assert env["TMPDIR"] == "/scratch"
    assert "AWS_SECRET_ACCESS_KEY" not in env


# --- reading the stream ------------------------------------------------------


def test_stream_tail_recovers_the_last_assistant_turn() -> None:
    """A stream that ends on a tool call still has a final answer: the last thing said."""
    report = AgentReport(
        transcript=[
            ConversationTurn(role="assistant", content="first"),
            ConversationTurn(role="assistant", content="second"),
            ConversationTurn(role="tool_use", content="[tool: shell] ls"),
        ]
    )

    assert report.answer == "second"


def test_stream_tail_defers_to_an_explicit_final_answer() -> None:
    report = AgentReport(
        transcript=[ConversationTurn(role="assistant", content="chatter")],
        final_output="the answer",
    )

    assert report.answer == "the answer"


def test_stream_tail_ignores_empty_and_non_assistant_turns() -> None:
    report = AgentReport(
        transcript=[
            ConversationTurn(role="assistant", content="real"),
            ConversationTurn(role="assistant", content=""),
            ConversationTurn(role="user", content="a question"),
        ]
    )

    assert report.answer == "real"


def test_stream_tail_is_empty_when_the_agent_never_spoke() -> None:
    report = AgentReport(
        transcript=[ConversationTurn(role="tool_use", content="[tool: shell]")]
    )

    assert report.answer == ""


def test_timeout_keeps_the_agents_partial_transcript_and_activation(tmp_path) -> None:
    """A CLI that loads a skill before hanging still leaves that evidence behind."""

    class HangingCodex(CodexHarness):
        def _ensure_ready(self, ctx):
            pass

        def seed_files(self, ctx):
            return []

        def _prepare(self, ctx):
            pass

        def _command(self, ctx, planted):
            script = (
                "import json, time; "
                "print(json.dumps({'type': 'item.completed', 'item': "
                "{'type': 'command_execution', "
                "'command': 'cat /tmp/slowpoke/SKILL.md'}}), flush=True); "
                "print(json.dumps({'item': {'type': 'agent_message', "
                "'text': 'The model is not available yet; investigate docs.'}}), "
                "flush=True); "
                "time.sleep(30)"
            )
            return [sys.executable, "-u", "-c", script], None, None

    class UnusedJudge:
        backend = "test"
        model = None
        effort = None
        prompt_version = None

        def evaluate(self, **kwargs):
            raise AssertionError("a timed-out attempt must not reach the judge")

    skill_dir = tmp_path / "slowpoke"
    skill_dir.mkdir()
    (skill_dir / "SKILL.md").write_text(
        "---\nname: slowpoke\ndescription: Waits forever\n---\nbody"
    )
    spec_path = tmp_path / "slowpoke.eval.yaml"
    spec_path.write_text("tasks: []\n")

    results = run(
        spec=EvalSpec(
            skills=[str(skill_dir / "SKILL.md")],
            tasks=[
                TaskSpec(
                    id="task-001",
                    name="hang",
                    prompt="Load slowpoke",
                    activates=["slowpoke"],
                )
            ],
        ),
        spec_path=spec_path,
        harness=HangingCodex(),
        judge=UnusedJudge(),
        k=1,
        workers=1,
        timeout=1,
    )

    attempt = results.task_results[0].attempts[0]
    assert attempt.outcome is Outcome.TIMEOUT
    assert attempt.activated == ["slowpoke"]
    assert attempt.activation_passed is None
    assert attempt.output == "The model is not available yet; investigate docs."
    assert attempt.transcript is not None
    assert [turn.role for turn in attempt.transcript] == [
        "tool_use",
        "tool_result",
        "assistant",
    ]


@pytest.mark.parametrize("line_ending", ["\r\n", "\r"])
def test_timeout_keeps_each_output_stream_once_with_universal_newlines(
    tmp_path, line_ending
) -> None:
    stdout = f"stdout one{line_ending}stdout two{line_ending}".encode()
    stderr = f"stderr one{line_ending}stderr two{line_ending}".encode()
    script = (
        "import os, time; "
        f"os.write(1, {stdout!r}); "
        f"os.write(2, {stderr!r}); "
        "time.sleep(30)"
    )

    result = CodexHarness()._execute(
        [sys.executable, "-u", "-c", script],
        env=dict(os.environ),
        cwd=str(tmp_path),
        timeout=1,
        stdin=None,
    )

    assert result.timed_out is True
    assert result.stdout == "stdout one\nstdout two"
    assert result.stderr == "stderr one\nstderr two"


# --- CLI refusals -------------------------------------------------------------

# An agent answering a task about auth and API errors, in every word a CLI
# would use to refuse (docs/adr/0030).
_ANSWER = (
    "Done. When the user is not logged in the API returns 401 Unauthorized, "
    "so I added a login prompt, and the client now backs off on a 429 rate "
    "limit and stops when the quota is exceeded."
)


def _answer_stream(backend: type[CliHarness]) -> str:
    """The agent's answer in the backend's own stream format."""
    if backend is ClaudeCodeHarness:
        events = [
            {
                "type": "assistant",
                "message": {"content": [{"type": "text", "text": _ANSWER}]},
            },
            {"type": "result", "is_error": False, "result": _ANSWER},
        ]
    elif backend is CodexHarness:
        events = [
            {
                "type": "item.completed",
                "item": {"type": "agent_message", "text": _ANSWER},
            }
        ]
    elif backend is PiHarness:
        events = [
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": _ANSWER}],
                    "stopReason": "stop",
                },
            }
        ]
    elif backend is OpenCodeHarness:
        events = [{"type": "text", "part": {"type": "text", "text": _ANSWER}}]
    elif backend is AntigravityHarness:
        events = [
            {
                "event": "step_update",
                "step_update": {
                    "step_index": 0,
                    "step_type": "agent_response",
                    "state": "DONE",
                    "text_delta": _ANSWER,
                },
            },
            {"event": "result", "result": {"status": "SUCCESS", "response": _ANSWER}},
        ]
    else:
        return json.dumps(
            {
                "messages": [
                    {"role": "user", "content": "Add auth handling."},
                    {"role": "assistant", "content": _ANSWER},
                ]
            }
        )
    return "\n".join(json.dumps(event) for event in events)


@pytest.mark.parametrize("backend", ALL_BACKENDS)
def test_a_backend_reads_its_output_in_one_pass(backend, monkeypatch) -> None:
    """Every fact about a finished attempt comes out of one walk of its stream."""
    module = sys.modules[backend.__module__]
    walks = []
    real = module.stream_events

    def counting(stdout):
        walks.append(stdout)
        return real(stdout)

    monkeypatch.setattr(module, "stream_events", counting)
    proc = ProcessResult(
        stdout=_answer_stream(backend), stderr="", returncode=0, timed_out=False
    )

    report = backend()._read(proc, run_context())

    assert report.answer == _ANSWER
    assert len(walks) <= 1


def test_a_raising_provenance_reader_reads_as_unavailable() -> None:
    """The report guards every optional fact, so no backend can forget to."""

    def boom():
        raise ValueError("malformed payload")

    report = AgentReport(read_usage=boom, read_mcp_servers=boom)

    assert report.usage is None
    assert report.mcp_servers is None


@pytest.mark.parametrize(
    ("backend", "usage_event"),
    [
        (
            ClaudeCodeHarness,
            {"type": "result", "result": _ANSWER, "usage": {"input_tokens": "oops"}},
        ),
        (CodexHarness, {"type": "turn.completed", "usage": {"input_tokens": "oops"}}),
    ],
)
def test_a_malformed_usage_payload_costs_only_the_usage(backend, usage_event) -> None:
    """Usage is optional: a schema change there must not take the transcript too."""
    proc = ProcessResult(
        stdout=_answer_stream(backend) + "\n" + json.dumps(usage_event),
        stderr="",
        returncode=0,
        timed_out=False,
    )

    report = backend()._read(proc, run_context())

    assert report.usage is None
    assert report.answer == _ANSWER


@pytest.mark.parametrize("backend", ALL_BACKENDS)
@pytest.mark.parametrize("returncode", [0, 1])
def test_an_answer_about_auth_and_limits_is_not_a_refusal(backend, returncode) -> None:
    # hermes also prints its reply on stderr after a clean exit.
    stderr = _ANSWER if backend is HermesHarness and returncode == 0 else ""
    proc = ProcessResult(
        stdout=_answer_stream(backend),
        stderr=stderr,
        returncode=returncode,
        timed_out=False,
    )
    harness = backend()
    report = harness._read(proc, run_context())

    assert report.answer == _ANSWER
    assert harness._refusal(proc, report) is None


@pytest.mark.parametrize("backend", ALL_BACKENDS)
def test_a_failing_cli_that_says_not_logged_in_is_a_config_refusal(backend) -> None:
    proc = ProcessResult(
        stdout="", stderr="Error: not logged in", returncode=1, timed_out=False
    )
    harness = backend()
    report = harness._read(proc, run_context())

    refusal = harness._refusal(proc, report)

    assert refusal is not None
    assert refusal.kind is RefusalKind.CONFIG
    assert "Error: not logged in" in refusal.message


@pytest.mark.parametrize("backend", ALL_BACKENDS)
def test_a_quota_is_a_spending_cap_on_every_backend(backend) -> None:
    proc = ProcessResult(
        stdout="",
        stderr="Error: quota exceeded for this key",
        returncode=1,
        timed_out=False,
    )
    harness = backend()
    report = harness._read(proc, run_context())

    refusal = harness._refusal(proc, report)

    assert refusal is not None
    assert refusal.kind is RefusalKind.SPENDING_CAP


def test_pi_reads_its_error_event_not_the_prompt_it_echoes() -> None:
    # A stream that never produced an answer still echoes the prompt; a task
    # about usage limits must not turn a lapsed login into a spending cap.
    prompt = {
        "type": "message_end",
        "message": {"role": "user", "content": "Handle the usage limit error."},
    }
    failed = {
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "errorMessage": "401 Unauthorized: please run /login",
        },
    }
    proc = ProcessResult(
        stdout="\n".join(json.dumps(event) for event in (prompt, failed)),
        stderr="",
        returncode=0,
        timed_out=False,
    )
    harness = PiHarness()
    report = harness._read(proc, run_context())

    refusal = harness._refusal(proc, report)

    assert refusal is not None
    assert refusal.kind is RefusalKind.CONFIG


def test_claude_reads_a_throttle_from_its_status_alone() -> None:
    event = {
        "type": "result",
        "is_error": True,
        "api_error_status": 429,
        "result": "Request failed, try again later",
    }
    proc = ProcessResult(
        stdout=json.dumps(event), stderr="", returncode=1, timed_out=False
    )
    harness = ClaudeCodeHarness()
    report = harness._read(proc, run_context())

    refusal = harness._refusal(proc, report)

    assert refusal is not None
    assert refusal.kind is RefusalKind.THROTTLE


def test_hermes_answer_on_stderr_is_not_a_refusal_after_a_failed_exit() -> None:
    # hermes prints its reply on stderr and keeps the oneshot's exit code.
    proc = ProcessResult(
        stdout=_answer_stream(HermesHarness),
        stderr=_ANSWER,
        returncode=1,
        timed_out=False,
    )
    harness = HermesHarness()
    report = harness._read(proc, run_context())

    assert harness._refusal(proc, report) is None


@pytest.mark.parametrize("backend", DISCOVERING_BACKENDS)
def test_cli_version_is_the_first_line_the_spawned_cli_reports(
    backend, monkeypatch
) -> None:
    harness = backend()
    monkeypatch.delenv(harness.cli_path_env_var, raising=False)
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "/bin/agent")
    probes: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        probes.append(cmd)
        return subprocess.CompletedProcess(
            cmd, 0, stdout="agent-cli 1.2.3\nbuilt yesterday\n", stderr=""
        )

    monkeypatch.setattr("caliper.harness.base.subprocess.run", fake_run)

    assert harness.cli_version() == "agent-cli 1.2.3"
    assert harness.cli_version(prompt=True) == "agent-cli 1.2.3"
    assert probes == [["/bin/agent", "--version"]] * 2


@pytest.mark.parametrize("backend", DISCOVERING_BACKENDS)
def test_cli_version_is_unknown_when_the_probe_fails(backend, monkeypatch) -> None:
    harness = backend()
    monkeypatch.delenv(harness.cli_path_env_var, raising=False)
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "/bin/agent")
    _probe_exits(monkeypatch, 1)

    assert harness.cli_version() is None


@pytest.mark.parametrize("backend", DISCOVERING_BACKENDS)
def test_cli_version_is_unknown_when_nothing_is_installed(backend, monkeypatch) -> None:
    harness = backend()
    monkeypatch.delenv(harness.cli_path_env_var, raising=False)
    monkeypatch.setattr(backend, "cli_candidates", lambda _self: ())
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: None)

    assert harness.cli_version() is None


# --- readiness: declared by the backend, checked by the base -----------------


class _ReadyHarness(CliHarness):
    """Declares a CLI and its unavailable message; stops right after readiness."""

    name = "stub"
    cli_name = "stub-cli"
    cli_path_env_var = "STUB_CLI_PATH"
    cli_unavailable_message = "stub-cli is missing. Install it, then rerun caliper."

    config_home = ".stub"

    def stage_home(self, ctx):
        raise _PastReadiness

    def _command(self, ctx, planted):  # pragma: no cover - unused here
        raise NotImplementedError

    def _environment(self, ctx):  # pragma: no cover - unused here
        raise NotImplementedError

    def _read(self, proc, ctx):  # pragma: no cover - unused here
        raise NotImplementedError


class _PastReadiness(Exception):
    pass


def _probe_exits(monkeypatch, code: int) -> list[list[str]]:
    probes: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        probes.append(cmd)
        return subprocess.CompletedProcess(cmd, code, stdout="", stderr="")

    monkeypatch.setattr("caliper.harness.base.subprocess.run", fake_run)
    return probes


def test_a_missing_cli_stops_the_run_with_the_backends_message(monkeypatch, tmp_path):
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: None)
    monkeypatch.delenv("STUB_CLI_PATH", raising=False)

    with pytest.raises(HarnessConfigurationError) as raised:
        _ReadyHarness().run(run_context(isolated_home=str(tmp_path)))

    assert str(raised.value) == "stub-cli is missing. Install it, then rerun caliper."


def test_a_cli_whose_version_probe_fails_is_not_ready(monkeypatch, tmp_path):
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "/bin/stub")
    probes = _probe_exits(monkeypatch, 1)

    with pytest.raises(HarnessConfigurationError, match="stub-cli is missing") as exc:
        _ReadyHarness().run(run_context(isolated_home=str(tmp_path)))

    assert probes == [["/bin/stub", "--version"]]
    # Found but not runnable: name the binary, which may not be the one expected.
    assert "Caliper ran /bin/stub." in str(exc.value)


def test_a_runnable_cli_is_ready(monkeypatch, tmp_path):
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: "/bin/stub")
    _probe_exits(monkeypatch, 0)

    with pytest.raises(_PastReadiness):
        _ReadyHarness().run(run_context(isolated_home=str(tmp_path)))


def test_a_backend_with_no_unavailable_message_skips_the_readiness_check(
    monkeypatch, tmp_path
):
    class Undeclared(_ReadyHarness):
        cli_unavailable_message = None

    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda _n: None)

    with pytest.raises(_PastReadiness):
        Undeclared().run(run_context(isolated_home=str(tmp_path)))


# --- effort ------------------------------------------------------------------

# How each CLI takes the effort named after ``@`` in --model (docs/adr/0045).
EFFORT_ARGS = [
    (ClaudeCodeHarness, ["--effort", "high"]),
    (CodexHarness, ["-c", 'model_reasoning_effort="high"']),
    (PiHarness, ["--thinking", "high"]),
    (AntigravityHarness, ["--effort", "high"]),
    (OpenCodeHarness, ["--variant", "high"]),
]


def _has_run(argv: list[str], run: list[str]) -> bool:
    return any(argv[i : i + len(run)] == run for i in range(len(argv)))


def _prompt_argv(harness: CliHarness, monkeypatch) -> list[str]:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda name: name)
    call = harness._prompt_command("Grade this", None)
    if call.cleanup is not None:
        call.cleanup()
    return call.argv


@pytest.mark.parametrize(("backend", "args"), EFFORT_ARGS)
def test_a_named_effort_reaches_the_agent_and_the_judge(
    backend, args, monkeypatch, tmp_path
) -> None:
    harness = backend(effort="high")
    argv, _, _ = harness._command(_prepared(harness, tmp_path), None)

    assert _has_run(argv, args)
    assert _has_run(_prompt_argv(harness, monkeypatch), args)


@pytest.mark.parametrize(("backend", "args"), EFFORT_ARGS)
def test_no_named_effort_leaves_the_cli_its_own(
    backend, args, monkeypatch, tmp_path
) -> None:
    harness = backend()
    argv, _, _ = harness._command(_prepared(harness, tmp_path), None)

    assert not _has_run(argv, args)
    assert not _has_run(_prompt_argv(harness, monkeypatch), args)


def test_hermes_takes_the_effort_through_the_environment(monkeypatch, tmp_path) -> None:
    harness = HermesHarness(effort="ultra")
    ctx = _prepared(harness, tmp_path)
    (_, _, script), _, _ = harness._command(ctx, None)

    assert '--reasoning "$CALIPER_EFFORT"' in script
    assert harness._environment(ctx)["CALIPER_EFFORT"] == "ultra"
    argv = _prompt_argv(harness, monkeypatch)
    assert argv[argv.index("-z") + 1] == "Grade this"
    assert _has_run(argv, ["--reasoning", "ultra"])


def test_hermes_without_an_effort_names_none(monkeypatch, tmp_path) -> None:
    harness = HermesHarness()
    ctx = _prepared(harness, tmp_path)
    (_, _, script), _, _ = harness._command(ctx, None)

    assert "--reasoning" not in script
    assert "CALIPER_EFFORT" not in harness._environment(ctx)
    assert "--reasoning" not in _prompt_argv(harness, monkeypatch)


def test_pi_prompt_command_keeps_lockdown_model_and_effort_before_terminator(
    monkeypatch,
) -> None:
    monkeypatch.setattr("caliper.harness.base.shutil.which", lambda name: name)
    call = PiHarness(effort="low")._prompt_command("--grade", "openai-codex/gpt-6-luna")
    sep = call.argv.index("--")
    options = call.argv[:sep]

    assert "--approve" not in options
    assert "--no-session" in options
    for flag in JUDGE_FLAGS:
        assert flag in options
    assert _has_run(options, ["--model", "openai-codex/gpt-6-luna"])
    assert _has_run(options, ["--thinking", "low"])
    assert call.argv[sep:] == ["--", "--grade"]


def _proc(stdout: str = "") -> ProcessResult:
    return ProcessResult(stdout=stdout, stderr="", returncode=0, timed_out=False)


def test_pi_reports_the_thinking_level_on_its_answer() -> None:
    stdout = json.dumps(
        {
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "OK"}],
                "thinkingLevel": "low",
            },
        }
    )

    assert PiHarness()._read(_proc(stdout), run_context()).resolved_effort == "low"


def test_hermes_reports_the_effort_in_its_session_config() -> None:
    record = {
        "model": "m",
        "model_config": json.dumps(
            {"reasoning_config": {"enabled": True, "effort": "low"}}
        ),
        "messages": [{"role": "assistant", "content": "OK"}],
    }
    proc = _proc(json.dumps(record))

    assert HermesHarness()._read(proc, run_context()).resolved_effort == "low"


def test_codex_reports_the_effort_in_its_rollout(tmp_path) -> None:
    harness = CodexHarness()
    ctx = run_context(isolated_home=str(tmp_path))
    day = harness.attempt_config_home(ctx) / "sessions" / "2026" / "11" / "15"
    day.mkdir(parents=True)
    (day / "rollout-x.jsonl").write_text(
        json.dumps({"type": "session_meta", "payload": {}})
        + "\n"
        + json.dumps({"type": "turn_context", "payload": {"effort": "low"}})
        + "\n"
    )

    assert harness._read(_proc(), ctx).resolved_effort == "low"


@pytest.mark.parametrize(
    ("effort", "db_variant"),
    [(None, "low"), ("low", "low"), ("bogus", "bogus")],
)
def test_opencode_does_not_report_unvalidated_db_variant(
    tmp_path, effort, db_variant
) -> None:
    import sqlite3

    harness = OpenCodeHarness(effort=effort)
    ctx = run_context(isolated_home=str(tmp_path))
    data = tmp_path / ".local" / "share" / "opencode"
    data.mkdir(parents=True)
    with sqlite3.connect(data / "opencode.db") as db:
        db.execute(
            "CREATE TABLE message (id text, session_id text, time_created integer,"
            " time_updated integer, data text)"
        )
        for i, info in enumerate(
            [{"role": "user"}, {"role": "assistant", "variant": db_variant}]
        ):
            db.execute(
                "INSERT INTO message VALUES (?, 's', ?, ?, ?)",
                (f"m{i}", i, i, json.dumps(info)),
            )
    db.close()

    assert harness._read(_proc(), ctx).resolved_effort is None


@pytest.mark.parametrize("backend", [CodexHarness, OpenCodeHarness])
def test_no_session_store_reports_no_effort(backend, tmp_path) -> None:
    ctx = run_context(isolated_home=str(tmp_path))

    assert backend()._read(_proc(), ctx).resolved_effort is None


def test_harness_backend_property_contract() -> None:
    class MinimalHarness(HarnessBackend):
        @property
        def name(self) -> str:
            return "minimal"

        def cli_version(self, *, prompt: bool = False) -> str | None:
            return None

        def run(self, ctx):
            raise NotImplementedError

    harness = MinimalHarness()
    assert harness.supports_history is False
    assert not hasattr(harness, "config_signals")
    assert _ReadyHarness().config_signals == ()

    scripted_default = ScriptedHarness()
    assert scripted_default.supports_history is False
    scripted_custom = ScriptedHarness(supports_history=True)
    assert scripted_custom.supports_history is True
