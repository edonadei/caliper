"""Engine resolution from ``--model`` / ``--judge-model`` (docs/adr/0004, docs/adr/0034)."""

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
    backend, m_name, effort = parse_target(model) if model else (None, None, None)
    backend = backend or DEFAULT_BACKEND
    if judge_model:
        j_back, j_mod, j_eff = parse_target(judge_model)
        j_back = j_back or DEFAULT_BACKEND
    else:
        j_back, j_mod, j_eff = backend, None, None
    for flag, chosen, chosen_m, chosen_e in (
        ("--model", backend, m_name, effort),
        ("--judge-model", j_back, j_mod, j_eff),
    ):
        if chosen not in VALID_BACKENDS:
            known = ", ".join(sorted(VALID_BACKENDS))
            msg = f"Unknown backend {chosen!r} in {flag}.\n\nKnown backends: {known}.\nPass {flag} <backend>[:<model>], e.g. {flag} codex:gpt-5-codex, or a bare model name for the default {DEFAULT_BACKEND} backend."
            raise CannotRun(msg, title="Unknown backend")
        if (levels := BACKENDS[chosen].effort_levels) is None:
            continue
        if chosen_e is not None and chosen_e not in levels:
            rank = {lv: i for i, lv in enumerate(_EFFORTS)}
            ordered = ", ".join(sorted(levels, key=lambda lv: (rank.get(lv, 99), lv)))
            msg = f"{chosen} has no effort level {chosen_e!r} (in {flag}).\n\n{chosen} accepts: {ordered}.\nPass {flag} {chosen}[:<model>]@<level>, or leave @<level> off for the CLI's default."
            raise CannotRun(msg, title="Unknown effort")
        if chosen == "pi" and chosen_m:
            head, _, suffix = chosen_m.rpartition(":")
            if head and suffix in levels:
                msg = f"{flag} pi:{chosen_m} names pi's thinking level as a model suffix, which the run would not record.\n\nPass {flag} pi:{head}@{suffix} instead."
                raise CannotRun(msg, title="Effort as a model suffix")
    named = judge_model is not None
    return Engine(backend, m_name, j_back, j_mod, named, effort, j_eff)


def check_judge_cli(engine: Engine, spec: EvalSpec) -> None:
    """Refuse an ``expect:`` spec before any attempt when its judge CLI is missing."""
    if not any(t.expect for t in spec.tasks):
        return
    if not get_harness(engine.judge_backend, engine.judge_model).prompt_cli_missing():
        return
    j = engine.judge_backend
    if not engine.judge_named:
        head = f"The {j} CLI isn't installed. It would run the agent (--model) and, with no --judge-model, grade the `expect:` checks too."
        way = "pick an installed one with --model"
    else:
        head = f"--judge-model {j} asks {j} to grade the `expect:` checks, but the {j} CLI isn't installed."
        way = f"remove --judge-model and {engine.backend} (your --model) will grade too"
        if j == engine.backend:
            way = "point --judge-model at an installed backend"
    msg = f"{head}\n\nInstall and sign in to the {j} CLI, or {way}."
    raise CannotRun(msg, title="No judge")
