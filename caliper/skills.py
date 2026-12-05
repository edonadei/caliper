"""Resolving, ablating, and installing the skill neighbourhood (docs/adr/0013, 0015, 0017, 0025)."""

from __future__ import annotations

import re
import shutil
from contextlib import suppress
from dataclasses import dataclass
from pathlib import Path

import yaml

from caliper.sandbox import SpecSandbox
from caliper.schema.results import MCP_ABLATION_PREFIX
from caliper.schema.spec import GitSkillSource, McpServer, PlantedTurn
from caliper.skillfetch import SkillFetcher, SkillResolutionError

_EXCLUDE_DIRS = {".caliper", ".git", "__pycache__", "node_modules", ".venv"}
_MAX_FILE_BYTES = 5 * 1024 * 1024
_FRONTMATTER_RE = re.compile(r"\A---\r?\n(.*?)\r?\n---", re.DOTALL)
_NAME_RE = re.compile(r"^name:[ \t]*(\S.*?)(?:[ \t]+#.*)?[ \t]*$", re.MULTILINE)


class AblationError(SkillResolutionError):
    title = "Invalid ablation"


@dataclass(frozen=True)
class SkillRef:
    name: str
    path: Path
    source_kind: str = "path"
    git_repo: str | None = None
    git_sha: str | None = None

    @property
    def directory(self) -> Path:
        return self.path.parent


def skill_body(text: str) -> str:
    match = _FRONTMATTER_RE.match(text)
    return (text[match.end() :] if match else text).strip()


def frontmatter(text: str) -> dict:
    if block := _FRONTMATTER_RE.match(text):
        with suppress(yaml.YAMLError):
            if isinstance(data := yaml.safe_load(block.group(1)), dict):
                return data
    return {}


def frontmatter_name(text: str) -> str | None:
    if data := frontmatter(text):
        return name.strip() if isinstance(name := data.get("name"), str) else None
    block = _FRONTMATTER_RE.match(text)
    match = _NAME_RE.search(block.group(1)) if block else None
    return match.group(1).strip("\"'") if match else None


def resolve_skills(
    entries: list[str | GitSkillSource],
    spec_dir: Path,
    *,
    fetcher: SkillFetcher | None = None,
    forbidden_files: list[str] | None = None,
) -> list[SkillRef]:
    fetcher = fetcher or SkillFetcher()
    box = SpecSandbox(declared=list(forbidden_files or []))
    seen: dict[str, SkillRef] = {}
    for entry in entries:
        kind, repo, sha = "path", None, None
        if isinstance(entry, GitSkillSource):
            if (fetched := fetcher.materialize(entry)) is None:
                continue
            path, raw = fetched.path, f"{entry.repo}:{entry.path}"
            if bad := _links_escaping(path, fetched.checkout):
                msg = f"{raw}: symlinks point outside the repo: {', '.join(bad)}"
                raise SkillResolutionError(msg)
            kind, repo, sha = "git", fetched.repo, fetched.sha
        else:
            raw, path = entry, (spec_dir / Path(entry).expanduser()).resolve()
        if path.name != "SKILL.md":
            raise SkillResolutionError(f"'{raw}' is not a SKILL.md (install SKILL.md).")
        if not path.is_file():
            why = "is not a file" if path.exists() else "does not exist"
            raise SkillResolutionError(f"skill '{raw}' {why}: {path}")
        try:
            text = path.read_text("utf-8")
        except (UnicodeDecodeError, OSError) as exc:
            raise SkillResolutionError(f"cannot read UTF-8 {path}: {exc}") from exc
        name = frontmatter_name(text)
        if not name or not re.fullmatch(r"(?!\.\.?$)[A-Za-z0-9._-]+", name):
            raise SkillResolutionError(f"{path}: invalid frontmatter name {name!r}.")
        if not _copies(path.parent, Path(path.name), box):
            raise SkillResolutionError(f"{path}: SKILL.md would not be installed.")
        if prev := seen.get(key := name.lower()):
            msg = f"two skills both declare name: {prev.name!r}/{name!r} ({prev.path}, {path})."
            raise SkillResolutionError(msg)
        seen[key] = SkillRef(name, path, kind, repo, sha)
    return list(seen.values())


def apply_ablation(refs: list[SkillRef], ablate: list[str], mcp: dict[str, McpServer]):
    s_names, m_names = {r.name for r in refs}, set(mcp)
    rm_s, rm_m, unknown, ambig = set[str](), set[str](), list[str](), list[str]()
    for entry in ablate:
        kind, sep, rest = entry.partition(":")
        kind, rest = (kind, rest) if sep and kind in ("skill", "mcp") else ("", entry)
        hits = (kind != "mcp" and rest in s_names, kind != "skill" and rest in m_names)
        if all(hits):
            ambig.append(rest)
        elif any(hits):
            (rm_s if hits[0] else rm_m).add(rest)
        else:
            unknown.append(entry)
    if unknown:
        raise AblationError(f"--ablate unknown: {', '.join(unknown)}")
    if ambig:
        qual = ", ".join(f"skill:{n}/mcp:{n}" for n in ambig)
        raise AblationError(f"--ablate ambiguous ({qual})")
    markers = sorted([*rm_s, *(f"{MCP_ABLATION_PREFIX}{n}" for n in rm_m)])
    kept_refs = [r for r in refs if r.name not in rm_s]
    kept_mcp = {k: v for k, v in mcp.items() if k not in rm_m}
    return kept_refs, kept_mcp, markers, bool(rm_s)


def validate_activates(tasks, refs: list[SkillRef], *, closed: bool = True) -> None:
    declared = {r.name for r in refs}
    for task in tasks if closed else ():
        if unknown := [n for n in (task.activates or []) if n not in declared]:
            listed = ", ".join(sorted(declared)) or "(none)"
            msg = f"Task '{task.name}': {', '.join(unknown)} not declared ({listed})."
            raise SkillResolutionError(msg)


def declared_slash_command(turn: PlantedTurn, refs: list[SkillRef]):
    cmd = turn.slash_command
    return cmd if cmd and cmd[0] in {r.name for r in refs} else None


def undeclared_slash_commands(histories: dict, refs: list[SkillRef]) -> list[str]:
    declared = {r.name for r in refs}
    return [
        f"Task '{t}' plants /{cmd[0]}, undeclared in skills:."
        for t, turns in histories.items()
        for turn in turns
        if (cmd := turn.slash_command) and cmd[0] not in declared
    ]


def install_skills(refs: list[SkillRef], root: Path, forbidden: list[str]) -> None:
    for ref in refs:
        for rel in installed_files(ref.directory, forbidden):
            target = root / ref.name / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ref.directory / rel, target)


def installed_files(directory: Path, forbidden: list[str] | None = None) -> list[Path]:
    box = SpecSandbox(declared=list(forbidden or []))
    return [
        rel
        for p in sorted(directory.rglob("*"))
        if p.is_file() and _copies(directory, rel := p.relative_to(directory), box)
    ]


def _copies(directory: Path, rel: Path, box: SpecSandbox) -> bool:
    item, paths = directory / rel, [rel]
    if item.is_symlink():
        dest, root = item.resolve(), directory.resolve()
        paths.append(dest.relative_to(root) if dest.is_relative_to(root) else dest)
    with suppress(OSError):
        ok = all(_permitted(p, box) for p in paths)
        return ok and item.stat().st_size <= _MAX_FILE_BYTES
    return False


def _permitted(path: Path, box: SpecSandbox) -> bool:
    ok = _EXCLUDE_DIRS.isdisjoint(path.parts) and not path.name.endswith(".eval.yaml")
    return ok and box.permits_install(path.as_posix())


def _links_escaping(skill_md: Path, checkout: Path) -> list[str]:
    root, parts = checkout.resolve(), skill_md.relative_to(checkout).parts

    def bad(path: Path) -> bool:
        return path.is_symlink() and not path.resolve().is_relative_to(root)

    selected = [checkout.joinpath(*parts[:i]) for i in range(1, len(parts) + 1)]
    if found := [str(p.relative_to(checkout)) for p in selected if bad(p)]:
        return found
    sdir, empty = skill_md.parent, SpecSandbox()
    return [
        str(p.relative_to(checkout))
        for p in sorted(sdir.rglob("*"))
        if bad(p) and not p.is_dir() and _permitted(p.relative_to(sdir), empty)
    ]
