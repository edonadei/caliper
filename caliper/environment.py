"""Run environment resolved once before any attempt (docs/adr/0028)."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Literal

from caliper import skillfetch, skills, workdir
from caliper.harness.base import HarnessBackend, HarnessConfigurationError, RunContext
from caliper.harness.mcp import resolve_declared_paths
from caliper.schema import spec as sp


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
    skill_refs: list[skills.SkillRef]
    ablated: list[str]
    ablated_skills: list[str]
    mcp_servers: dict[str, sp.McpServer] | None
    user_customizations: bool
    spec_skill_names: frozenset[str]
    spec_mcp_names: frozenset[str]
    extra_path: list[str]
    forbidden_files: list[str]
    timeout: int
    histories: dict[str, list[sp.PlantedTurn]]

    def context(
        self, task: sp.TaskSpec, attempt: int, workdir: workdir.AttemptWorkdir
    ) -> RunContext:
        return RunContext(
            task_id=task.id,
            attempt=attempt,
            prompt=task.prompt,
            skill_refs=self.skill_refs,
            model=None,
            timeout=self.timeout,
            isolated_home=workdir.home,
            workdir=workdir.path,
            extra_path=self.extra_path,
            mcp_servers=self.mcp_servers,
            user_customizations=self.user_customizations,
            spec_mcp_names=self.spec_mcp_names,
            spec_skill_names=self.spec_skill_names,
            forbidden_files=self.forbidden_files,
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
    spec_dir, tasks = spec_path.resolve().parent, spec.tasks
    refs = skills.resolve_skills(
        list(spec.skills),
        spec_path.parent,
        fetcher=fetcher,
        forbidden_files=spec.sandbox.forbidden_files,
    )
    skills.validate_activates(tasks, refs)
    histories = {
        t.id: h for t in tasks if (h := t.planted_history(spec_dir)) is not None
    }
    if on_warning and histories:
        planted = {t.name: histories[t.id] for t in tasks if t.id in histories}
        for msg in skills.undeclared_slash_commands(planted, refs):
            on_warning(msg)

    ablation = skills.apply_ablation(refs, list(ablate), mcp_servers=spec.mcp)
    if ablation.mcp_servers and not harness.supports_mcp:
        if hint := harness.mcp_unsupported_hint:
            msg = f"does not support MCP.\n\n{hint}"
        else:
            msg = "does not support MCP yet (only 'claude-code' in this release)."
        raise HarnessConfigurationError(f"Spec declares mcp:, '{harness.name}' {msg}")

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
    mcp = resolve_declared_paths(ablation.mcp_servers, spec_dir) if has_mcp else None
    return RunEnvironment(
        ablation.skill_refs,
        ablation.names,
        ablation.skill_names,
        mcp,
        custom.load,
        frozenset(ref.name for ref in refs),
        frozenset(spec.mcp),
        [str((spec_dir / p).resolve()) for p in spec.sandbox.extra_path],
        list(spec.sandbox.forbidden_files),
        timeout,
        histories,
    )
