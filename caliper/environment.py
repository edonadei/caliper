"""Run environment resolved once before any attempt (docs/adr/0028)."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Literal

from caliper import skillfetch, skills
from caliper.harness.base import HarnessBackend, HarnessConfigurationError, RunContext
from caliper.harness.mcp import resolve_declared_paths
from caliper.schema import spec as sp
from caliper.workdir import AttemptWorkdir


@dataclass(frozen=True)
class UserCustomizations:
    load: bool
    source: Literal["flag", "spec", "default"]
    ignored: bool = False

    @property
    def explicit(self) -> bool:
        return self.source != "default"


def choose_user_customizations(
    flag: bool | None, spec: sp.EvalSpec, harness: HarnessBackend
) -> UserCustomizations:
    if flag is not None:
        wanted, source = flag, "flag"
    elif spec.user_customizations is not None:
        wanted, source = spec.user_customizations, "spec"
    else:
        wanted, source = sp.DEFAULT_USER_CUSTOMIZATIONS, "default"
    ignored = wanted and not harness.supports_mcp
    return UserCustomizations(not ignored and wanted, source, ignored)


@dataclass(frozen=True)
class RunEnvironment:
    base: RunContext
    ablated: list[str]
    ablated_skills: bool
    histories: dict[str, list[sp.PlantedTurn]]

    @property
    def user_customizations(self) -> bool:
        return self.base.user_customizations

    def context(self, task: sp.TaskSpec, attempt: int, wd: AttemptWorkdir):
        return replace(
            self.base,
            task_id=task.id,
            attempt=attempt,
            prompt=task.prompt,
            isolated_home=wd.home,
            workdir=wd.path,
            history=self.histories.get(task.id),
        )

    def expected_activation(self, task: sp.TaskSpec) -> list[str] | None:
        return None if self.ablated_skills else task.activates


def resolve_environment(
    spec: sp.EvalSpec,
    spec_path: Path,
    *,
    harness: HarnessBackend,
    ablate: list[str],
    user_customizations: bool | None,
    timeout: int,
    fetcher: skillfetch.SkillFetcher | None = None,
    on_warning: Callable[[str], None] | None = None,
) -> RunEnvironment:
    sdir, forbid = spec_path.resolve().parent, spec.sandbox.forbidden_files
    refs = skills.resolve_skills(
        spec.skills, spec_path.parent, fetcher=fetcher, forbidden_files=forbid
    )
    skills.validate_activates(spec.tasks, refs)
    raw_hist = {t.id: t.planted_history(sdir) for t in spec.tasks}
    histories = {k: v for k, v in raw_hist.items() if v is not None}
    if on_warning and histories:
        planted = {t.name: histories[t.id] for t in spec.tasks if t.id in histories}
        for msg in skills.undeclared_slash_commands(planted, refs):
            on_warning(msg)

    kept, mcp_kept, ablated, cut_skills = skills.apply_ablation(refs, ablate, spec.mcp)
    if mcp_kept and not harness.supports_mcp:
        hint = harness.mcp_unsupported_hint
        why = f".\n\n{hint}" if hint else " yet (only 'claude-code' in this release)."
        raise HarnessConfigurationError(f"'{harness.name}' does not support MCP{why}")
    if histories and not harness.supports_history:
        hint = harness.history_unsupported_hint or (
            "Use 'claude-code', 'codex', 'pi', or 'opencode' "
            "(--model claude-code, --model codex, --model pi, --model opencode)."
        )
        raise HarnessConfigurationError(f"'{harness.name}' lacks history:.\n\n{hint}")

    custom = choose_user_customizations(user_customizations, spec, harness)
    if custom.ignored and custom.explicit and on_warning:
        on_warning(f"User customizations have no effect on '{harness.name}'.")

    has_mcp = "mcp" in spec.model_fields_set
    mcp = resolve_declared_paths(mcp_kept, sdir) if has_mcp else None
    base = RunContext(
        task_id="",
        attempt=0,
        prompt="",
        skill_refs=kept,
        model=None,
        timeout=timeout,
        isolated_home="",
        workdir="",
        extra_path=[str((sdir / p).resolve()) for p in spec.sandbox.extra_path],
        forbidden_files=forbid,
        mcp_servers=mcp,
        user_customizations=custom.load,
        spec_mcp_names=frozenset(spec.mcp),
        spec_skill_names=frozenset(ref.name for ref in refs),
    )
    return RunEnvironment(base, ablated, cut_skills, histories)
