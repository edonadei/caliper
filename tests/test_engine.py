"""Which engine runs a skill and which grades it (docs/CONTEXT.md → Engine as
runtime axis, docs/adr/0034)."""

from __future__ import annotations

import pytest

from caliper.commands.diagnosis import CannotRun
from caliper.commands.engine import Engine, check_judge_cli, resolve_engine
from caliper.schema.spec import EvalSpec, load_spec


@pytest.mark.parametrize(
    ("model", "judge_model", "expected"),
    [
        (None, None, Engine("claude-code", None, "claude-code", None, False)),
        # The backend is followed, the skill's model is not.
        (
            "codex:gpt-5-codex",
            None,
            Engine("codex", "gpt-5-codex", "codex", None, False),
        ),
        ("codex", "pi:m", Engine("codex", None, "pi", "m", True)),
        # A bare --judge-model reads like a bare --model: a claude-code model.
        ("codex", "opus", Engine("codex", None, "claude-code", "opus", True)),
        ("opus", None, Engine("claude-code", "opus", "claude-code", None, False)),
        ("claude", None, Engine("claude-code", None, "claude-code", None, False)),
    ],
)
def test_the_judge_follows_the_skill_backend_unless_named(
    model, judge_model, expected
) -> None:
    assert resolve_engine(model, judge_model) == expected


@pytest.mark.parametrize(
    ("model", "judge_model", "flag"),
    [("foo:bar", None, "--model"), (None, "bogus:x", "--judge-model")],
)
def test_an_unknown_backend_names_the_flag_and_the_known_backends(
    model, judge_model, flag
) -> None:
    with pytest.raises(CannotRun) as raised:
        resolve_engine(model, judge_model)

    message = str(raised.value)
    assert f"in {flag}" in message
    assert (
        "Known backends: antigravity, claude-code, codex, hermes, opencode, pi."
        in message
    )


def test_each_engine_keeps_the_effort_it_names() -> None:
    engine = resolve_engine("codex:gpt-5.6-sol@high", "claude-code:sonnet@low")

    assert (engine.effort, engine.judge_effort) == ("high", "low")


def test_the_judge_follows_the_backend_but_not_its_effort() -> None:
    engine = resolve_engine("codex@high", None)

    assert (engine.judge_backend, engine.judge_effort) == ("codex", None)


@pytest.mark.parametrize(
    ("model", "judge_model", "flag", "backend"),
    [
        ("claude-code@ultra", None, "--model", "claude-code"),
        ("claude-code@turbo", None, "--model", "claude-code"),
        (None, "pi:sonnet@ultra", "--judge-model", "pi"),
        ("opencode@bogus", None, "--model", "opencode"),
        ("opencode:openai/gpt-5.6-terra-fast@ultra", None, "--model", "opencode"),
        (None, "opencode@bogus", "--judge-model", "opencode"),
        (None, "opencode:openai/gpt-5.6-terra-fast@ultra", "--judge-model", "opencode"),
    ],
)
def test_an_effort_the_backend_does_not_take_is_refused(
    model, judge_model, flag, backend
) -> None:
    with pytest.raises(CannotRun) as raised:
        resolve_engine(model, judge_model)

    message = str(raised.value)
    assert f"{backend} has no effort level" in message
    assert f"(in {flag})" in message
    assert f"Pass {flag} {backend}[:<model>]@<level>" in message


def test_hermes_takes_its_own_top_level() -> None:
    assert resolve_engine("hermes@ultra", None).effort == "ultra"


@pytest.mark.parametrize(
    "level", ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
)
def test_opencode_accepts_known_variant_effort_levels(level) -> None:
    assert resolve_engine(f"opencode@{level}", None).effort == level
    assert resolve_engine(f"opencode:openai/gpt-6-luna@{level}", None).effort == level


def test_a_backend_that_validates_its_own_effort_gets_any_word() -> None:
    assert resolve_engine("codex@turbo", None).effort == "turbo"


@pytest.mark.parametrize(
    ("model", "judge_model", "flag"),
    [
        ("pi:sonnet:high", None, "--model"),
        ("codex", "pi:anthropic/x:low", "--judge-model"),
    ],
)
def test_pi_effort_as_a_model_suffix_is_refused_for_the_at_form(
    model, judge_model, flag
) -> None:
    with pytest.raises(CannotRun) as raised:
        resolve_engine(model, judge_model)

    assert "@" in str(raised.value)
    assert flag in str(raised.value)


def test_a_pi_model_with_a_colon_that_is_no_level_is_kept() -> None:
    assert resolve_engine("pi:openrouter/x:free", None).model == "openrouter/x:free"


@pytest.fixture
def no_pi(monkeypatch, tmp_path):
    """No pi CLI anywhere caliper looks: no override, nothing on PATH."""
    monkeypatch.delenv("PI_CLI_PATH", raising=False)
    monkeypatch.setenv("PATH", str(tmp_path / "empty"))


def _spec(tmp_path, check: str) -> EvalSpec:
    path = tmp_path / "s.eval.yaml"
    path.write_text(f"tasks:\n  - {{name: t, prompt: p, {check}}}\n")
    return load_spec(path)


_EXPECT = "expect: it worked"
_ASSERT = "assert: 'assert True'"


def test_a_missing_named_judge_points_back_to_the_model_backend(
    tmp_path, no_pi
) -> None:
    with pytest.raises(CannotRun) as raised:
        check_judge_cli(resolve_engine("codex", "pi"), _spec(tmp_path, _EXPECT))

    assert str(raised.value) == (
        "--judge-model pi asks pi to grade the `expect:` checks, but the pi CLI "
        "isn't installed.\n\n"
        "Install and sign in to the pi CLI, or remove --judge-model and codex "
        "(your --model) will grade too."
    )


def test_a_missing_named_judge_on_the_model_backend_offers_another_backend(
    tmp_path, no_pi
) -> None:
    # --judge-model named the same missing CLI as --model: neither removing the
    # flag nor changing --model alone would help.
    with pytest.raises(CannotRun) as raised:
        check_judge_cli(resolve_engine("pi", "pi"), _spec(tmp_path, _EXPECT))

    assert str(raised.value) == (
        "--judge-model pi asks pi to grade the `expect:` checks, but the pi CLI "
        "isn't installed.\n\n"
        "Install and sign in to the pi CLI, or point --judge-model at an "
        "installed backend."
    )


def test_a_missing_default_judge_points_at_the_model_flag(tmp_path, no_pi) -> None:
    with pytest.raises(CannotRun) as raised:
        check_judge_cli(resolve_engine("pi", None), _spec(tmp_path, _EXPECT))

    assert str(raised.value) == (
        "The pi CLI isn't installed. It would run the agent (--model) and, "
        "with no --judge-model, grade the `expect:` checks too.\n\n"
        "Install and sign in to the pi CLI, or pick an installed one with "
        "--model."
    )


def test_a_spec_without_expect_never_needs_the_judge_cli(tmp_path, no_pi) -> None:
    assert (
        check_judge_cli(resolve_engine("codex", "pi"), _spec(tmp_path, _ASSERT)) is None
    )


def test_an_installed_judge_cli_passes(monkeypatch, tmp_path, no_pi) -> None:
    pi = tmp_path / "pi"
    pi.write_text("")
    monkeypatch.setenv("PI_CLI_PATH", str(pi))

    assert (
        check_judge_cli(resolve_engine("codex", "pi"), _spec(tmp_path, _EXPECT)) is None
    )


def test_the_engine_builds_the_backends_it_names() -> None:
    engine = resolve_engine("codex:gpt-5-codex", "pi:m")

    assert (engine.harness().name, engine.harness().model) == ("codex", "gpt-5-codex")
    assert (engine.judge().backend, engine.judge().model) == ("pi", "m")


def test_the_engine_builds_the_efforts_it_names() -> None:
    engine = resolve_engine("codex@high", "pi:m@low")

    assert engine.harness().effort == "high"
    assert engine.judge().effort == "low"
