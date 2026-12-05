"""Engine resolution from ``--model`` / ``--judge-model`` (docs/adr/0004, docs/adr/0034)."""

from __future__ import annotations

from dataclasses import dataclass

from caliper.backends import BACKENDS, DEFAULT_BACKEND, VALID_BACKENDS
from caliper.commands.diagnosis import CannotRun
from caliper.harness import get_harness
from caliper.harness.base import HarnessBackend
from caliper.judge import EvalJudge
from caliper.schema.spec import EvalSpec, parse_target

_EFFORTS = ("off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra")


@dataclass(frozen=True)
class Engine:
    backend: str
    model: str | None
    judge_backend: str
    judge_model: str | None
    judge_named: bool
    effort: str | None = None
    judge_effort: str | None = None

    def harness(self) -> HarnessBackend:
        return get_harness(self.backend, self.model, self.effort)

    def judge(self) -> EvalJudge:
        return EvalJudge(self.judge_backend, self.judge_model, self.judge_effort)


def resolve_engine(model: str | None, judge_model: str | None) -> Engine:
    """Parse ``--model`` and ``--judge-model``, rejecting unknown backends or efforts."""
    backend, model_name, effort = parse_target(model) if model else (None, None, None)
    backend = backend or DEFAULT_BACKEND
    if judge_model:
        j_backend, j_model, j_effort = parse_target(judge_model)
        j_backend = j_backend or DEFAULT_BACKEND
    else:
        j_backend, j_model, j_effort = backend, None, None
    for flag, chosen, chosen_model, chosen_effort in (
        ("--model", backend, model_name, effort),
        ("--judge-model", j_backend, j_model, j_effort),
    ):
        if chosen not in VALID_BACKENDS:
            known = ", ".join(sorted(VALID_BACKENDS))
            msg = (
                f"Unknown backend {chosen!r} in {flag}.\n\nKnown backends: {known}.\n"
                f"Pass {flag} <backend>[:<model>], e.g. {flag} codex:gpt-5-codex, "
                f"or a bare model name for the default {DEFAULT_BACKEND} backend."
            )
            raise CannotRun(msg, title="Unknown backend")
        _check_effort(flag, chosen, chosen_model, chosen_effort)
    return Engine(
        backend,
        model_name,
        j_backend,
        j_model,
        judge_model is not None,
        effort,
        j_effort,
    )


def _check_effort(
    flag: str, backend: str, model: str | None, effort: str | None
) -> None:
    """Validate effort levels and reject pi's unrecorded ``<model>:<level>`` suffix."""
    levels = BACKENDS[backend].effort_levels
    if levels is None:
        return
    if effort is not None and effort not in levels:
        ordered = ", ".join(
            sorted(
                levels,
                key=lambda level: (
                    _EFFORTS.index(level) if level in _EFFORTS else 99,
                    level,
                ),
            )
        )
        msg = (
            f"{backend} has no effort level {effort!r} (in {flag}).\n\n"
            f"{backend} accepts: {ordered}.\n"
            f"Pass {flag} {backend}[:<model>]@<level>, or leave @<level> off for the CLI's default."
        )
        raise CannotRun(msg, title="Unknown effort")
    if backend == "pi" and model:
        head, _, suffix = model.rpartition(":")
        if head and suffix in levels:
            msg = (
                f"{flag} pi:{model} names pi's thinking level as a model suffix, "
                f"which the run would not record.\n\nPass {flag} pi:{head}@{suffix} instead."
            )
            raise CannotRun(msg, title="Effort as a model suffix")


def check_judge_cli(engine: Engine, spec: EvalSpec) -> None:
    """Refuse an ``expect:`` spec before any attempt when its judge CLI is missing."""
    if not any(task.expect for task in spec.tasks):
        return
    if not get_harness(engine.judge_backend, engine.judge_model).prompt_cli_missing():
        return
    judge = engine.judge_backend
    if not engine.judge_named:
        head = (
            f"The {judge} CLI isn't installed. It would run the agent (--model) and, "
            "with no --judge-model, grade the `expect:` checks too."
        )
        way = "pick an installed one with --model"
    else:
        head = (
            f"--judge-model {judge} asks {judge} to grade the `expect:` checks, "
            f"but the {judge} CLI isn't installed."
        )
        way = (
            "point --judge-model at an installed backend"
            if judge == engine.backend
            else f"remove --judge-model and {engine.backend} (your --model) will grade too"
        )
    msg = f"{head}\n\nInstall and sign in to the {judge} CLI, or {way}."
    raise CannotRun(msg, title="No judge")
