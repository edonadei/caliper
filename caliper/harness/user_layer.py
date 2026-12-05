"""Stage and inventory the machine's user layer for an attempt (docs/adr/0028, 0020)."""

from __future__ import annotations

import os
import shutil
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING

from caliper.harness.base import HarnessConfigurationError
from caliper.skills import SkillRef, frontmatter_name, install_skills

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
        pfx = self.synced_skill_prefix
        return {n for n in report.exposed_skills or () if pfx and n.startswith(pfx)}

    def user_skill_names(self, report: AgentReport) -> list[str]:
        extra = self.synced(report) if self.loads_user_layer else ()
        return sorted({*self.skill_names, *extra})

    def loaded(self, report: AgentReport) -> list[str] | None:
        if not self.loads_user_layer:
            return None
        staged = {*self.files, *(f"skill:{n}" for n in self.user_skill_names(report))}
        srv, spec = report.mcp_servers, self.spec_mcp_names
        mcps = {UNLISTED_MCP} if srv is None else {f"mcp:{n}" for n in set(srv) - spec}
        return sorted(staged | mcps)

    def builtin(self, report: AgentReport) -> list[str] | None:
        if report.exposed_skills is None:
            return None
        known = self.spec_skill_names | set(self.skill_names) | self.synced(report)
        return sorted(set(report.exposed_skills) - known)


def stage(harness: CliHarness, ctx: RunContext) -> StagedUserLayer:
    """Copy the user layer into the attempt's isolated home before the agent runs."""
    pfx = harness.synced_skill_prefix
    layer = StagedUserLayer(False, ctx.spec_skill_names, ctx.spec_mcp_names)
    layer.synced_skill_prefix = pfx
    if not (ctx.user_customizations and harness.supports_mcp):
        return layer
    target = harness.attempt_config_home(ctx)
    source = harness.user_path(target, ctx)
    files: list[str] = []
    for name in harness.user_rules:
        if (source / name).is_file():
            (target / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source / name, target / name)
            files.append(f"rules:{name}")
    sfiles = harness.user_settings_files
    files += [f"settings:{s}" for s in sfiles if (source / s).is_file()]
    plugins, layer.plugin_skill_paths = harness.stage_plugins(ctx)
    layer.loads_user_layer, layer.files = True, (*files, *plugins)
    refs, seen, visited = [], set(), set()
    rec, manifest = harness.recursive_user_skills, harness.bundled_manifest
    from_dir = harness.skill_name_from_dir
    for src in harness.user_skill_sources(ctx):
        if not src.is_dir():
            continue
        bundled = set()
        if manifest and (mf := src / manifest).is_file():
            lines = mf.read_text(encoding="utf-8").splitlines()
            bundled = {ln.split(":", 1)[0].strip() for ln in lines if ln.strip()}
        skip = ctx.spec_skill_names | bundled
        for root, dirs, names in os.walk(src, followlinks=True):
            cur = Path(root)
            is_root, resolved = cur == src, cur.resolve()
            if resolved in visited:
                dirs.clear()
                continue
            visited.add(resolved)
            keep = sorted(d for d in dirs if not d.startswith("."))
            dirs[:] = keep if is_root or rec else []
            if "SKILL.md" not in names or (is_root and not rec):
                continue
            dirs.clear()
            md = cur / "SKILL.md"
            name = (
                cur.name
                if from_dir
                else frontmatter_name(md.read_text(encoding="utf-8"))
            )
            if not name or name in skip | seen:
                continue
            if name in {".", ".."} or "/" in name or "\\" in name:
                raise HarnessConfigurationError(f"Invalid user skill name: {name!r}")
            seen.add(name)
            refs.append(SkillRef(name, md))
    install_skills(refs, harness.skills_root(ctx), ctx.forbidden_files)
    layer.skills = tuple(sorted(seen))
    return layer


def copy_user_tree(source: Path, copy: Path) -> None:
    """Copy a user directory, repointing relative symlinks that escape ``source``."""
    shutil.copytree(source, copy, symlinks=True, dirs_exist_ok=True)
    for directory, dirnames, filenames in os.walk(copy):
        for name in (*dirnames, *filenames):
            link = Path(directory, name)
            if not link.is_symlink() or (target := link.readlink()).is_absolute():
                continue
            rel = link.parent.relative_to(copy)
            resolved = Path(os.path.normpath(source / rel / target))
            if not resolved.is_relative_to(source):
                link.unlink()
                link.symlink_to(resolved)
