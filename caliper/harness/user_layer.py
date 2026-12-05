"""Stage and inventory the machine's user layer for an attempt (docs/adr/0028, 0020)."""

from __future__ import annotations

import os
import shutil
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING

from caliper.harness.base import HarnessConfigurationError
from caliper.skills import SkillRef, install_skills

if TYPE_CHECKING:
    from caliper.harness.base import AgentReport, CliHarness, RunContext

UNLISTED_MCP = "mcp:(not listed)"


@dataclass
class StagedUserLayer:
    loads_user_layer: bool = False
    spec_skill_names: frozenset[str] = frozenset()
    spec_mcp_names: frozenset[str] = frozenset()
    files: tuple[str, ...] = ()
    skills: tuple[str, ...] = ()
    plugin_skill_paths: dict[str, str] = field(default_factory=dict)
    synced_skill_prefix: str | None = None

    @property
    def skill_names(self) -> list[str]:
        return sorted({*self.skills, *self.plugin_skill_paths})

    def synced(self, report: AgentReport) -> set[str]:
        prefix = self.synced_skill_prefix
        return {
            name
            for name in report.exposed_skills or ()
            if prefix and name.startswith(prefix)
        }

    def user_skill_names(self, report: AgentReport) -> list[str]:
        extra = self.synced(report) if self.loads_user_layer else ()
        return sorted({*self.skill_names, *extra})

    def loaded(self, report: AgentReport) -> list[str] | None:
        if not self.loads_user_layer:
            return None
        staged = {*self.files, *(f"skill:{n}" for n in self.user_skill_names(report))}
        mcps = (
            {UNLISTED_MCP}
            if report.mcp_servers is None
            else {f"mcp:{n}" for n in set(report.mcp_servers) - self.spec_mcp_names}
        )
        return sorted(staged | mcps)

    def builtin(self, report: AgentReport) -> list[str] | None:
        if report.exposed_skills is None:
            return None
        known = self.spec_skill_names | set(self.skill_names) | self.synced(report)
        return sorted(set(report.exposed_skills) - known)


def stage(harness: CliHarness, ctx: RunContext) -> StagedUserLayer:
    """Copy the user layer into the attempt's isolated home before the agent runs."""
    layer = StagedUserLayer(
        spec_skill_names=ctx.spec_skill_names,
        spec_mcp_names=ctx.spec_mcp_names,
        synced_skill_prefix=harness.synced_skill_prefix,
    )
    if not (ctx.user_customizations and harness.supports_mcp):
        return layer
    target = harness.attempt_config_home(ctx)
    source = harness.user_path(target, ctx)
    rules: list[str] = []
    for name in harness.user_rules:
        if (source / name).is_file():
            (target / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source / name, target / name)
            rules.append(f"rules:{name}")
    settings = harness.user_settings_files or (
        (harness.user_settings_file,) if harness.user_settings_file else ()
    )
    rules += [f"settings:{s}" for s in settings if (source / s).is_file()]
    plugin_files, layer.plugin_skill_paths = harness.stage_plugins(ctx)
    layer.loads_user_layer = True
    layer.files = (*rules, *plugin_files)
    layer.skills = tuple(_install_skills(harness, ctx))
    return layer


def _install_skills(harness: CliHarness, ctx: RunContext) -> list[str]:
    refs: list[SkillRef] = []
    seen: set[str] = set()
    visited: set[Path] = set()
    rec = harness.recursive_user_skills
    for source in harness.user_skill_sources(ctx):
        if not source.is_dir():
            continue
        bundled = harness.bundled_skill_names(source)
        for root, dirs, files in os.walk(source, followlinks=True):
            cur = Path(root)
            is_root, resolved = cur == source, cur.resolve()
            if resolved in visited:
                dirs.clear()
                continue
            visited.add(resolved)
            dirs[:] = (
                sorted(d for d in dirs if not d.startswith("."))
                if is_root or rec
                else []
            )
            if "SKILL.md" not in files or (is_root and not rec):
                continue
            dirs.clear()
            name = harness.user_skill_name(cur / "SKILL.md")
            if not name or name in ctx.spec_skill_names | bundled | seen:
                continue
            if name in {".", ".."} or "/" in name or "\\" in name:
                raise HarnessConfigurationError(f"Invalid user skill name: {name!r}")
            seen.add(name)
            refs.append(SkillRef(name, cur / "SKILL.md"))
    install_skills(refs, harness.skills_root(ctx), ctx.forbidden_files)
    return sorted(seen)


def copy_user_tree(source: Path, copy: Path) -> None:
    """Copy a user directory, repointing relative symlinks that escape ``source``."""
    shutil.copytree(source, copy, symlinks=True, dirs_exist_ok=True)
    for directory, dirnames, filenames in os.walk(copy):
        for name in (*dirnames, *filenames):
            link = Path(directory) / name
            if not link.is_symlink() or (target := link.readlink()).is_absolute():
                continue
            resolved = Path(
                os.path.normpath(source / link.parent.relative_to(copy) / target)
            )
            if not resolved.is_relative_to(source):
                link.unlink()
                link.symlink_to(resolved)
