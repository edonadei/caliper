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
from caliper.skillfetch import SkillFetcher, SkillFetchError

_EXCLUDE_DIRS = {".caliper", ".git", "__pycache__", "node_modules", ".venv"}
_MAX_FILE_BYTES = 5 * 1024 * 1024
_FRONTMATTER_RE = re.compile(r"\A---\r?\n(.*?)\r?\n---", re.DOTALL)
_NAME_LINE_RE = re.compile(r"^name:[ \t]*(\S.*?)(?:[ \t]+#.*)?[ \t]*$", re.MULTILINE)


class SkillResolutionError(ValueError):
    title: str | None = None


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
    return (text[m.end() :] if (m := _FRONTMATTER_RE.match(text)) else text).strip()


def frontmatter(text: str) -> dict:
    if block := _FRONTMATTER_RE.match(text):
        with suppress(yaml.YAMLError):
            if isinstance(data := yaml.safe_load(block.group(1)), dict):
                return data
    return {}


def frontmatter_name(text: str) -> str | None:
    if not (block := _FRONTMATTER_RE.match(text)):
        return None
    if data := frontmatter(text):
        return name.strip() if isinstance(name := data.get("name"), str) else None
    match = _NAME_LINE_RE.search(block.group(1))
    return match.group(1).strip("\"'") if match else None


def resolve_skills(
    entries: list[str | GitSkillSource],
    spec_dir: Path,
    *,
    fetcher: SkillFetcher | None = None,
    forbidden_files: list[str] | None = None,
) -> list[SkillRef]:
    fetcher = fetcher or SkillFetcher()
    sandbox = SpecSandbox(declared=list(forbidden_files or []))
    refs, seen = list[SkillRef](), dict[str, tuple[str, Path]]()

    for entry in entries:
        source_kind, git_repo, git_sha = "path", None, None
        if isinstance(entry, GitSkillSource):
            try:
                fetched = fetcher.materialize(entry)
            except SkillFetchError as exc:
                raise SkillResolutionError(str(exc)) from exc
            if fetched is None:
                continue
            path, raw = fetched.path, f"{entry.repo}:{entry.path}"
            if escaping := _links_escaping(path, fetched.checkout):
                msg = f"{raw}: symlinks point outside the repo: {', '.join(escaping)}"
                raise SkillResolutionError(msg)
            source_kind, git_repo, git_sha = "git", fetched.repo, fetched.sha
        else:
            raw, path = entry, (spec_dir / Path(entry).expanduser()).resolve()

        if path.name != "SKILL.md":
            raise SkillResolutionError(f"'{raw}' is not a SKILL.md (install SKILL.md).")
        if not path.exists():
            raise SkillResolutionError(f"skill '{raw}' does not exist: {path}")
        if not path.is_file():
            raise SkillResolutionError(f"skill '{raw}' is not a file: {path}")
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError as exc:
            raise SkillResolutionError(f"{path} is not UTF-8 ({exc.reason}).") from exc
        except OSError as exc:
            raise SkillResolutionError(f"cannot read {path}: {exc.strerror}") from exc

        if not (name := frontmatter_name(text)):
            raise SkillResolutionError(f"{path} has no frontmatter name:.")
        if not re.fullmatch(r"[A-Za-z0-9._-]+", name) or name in (".", ".."):
            raise SkillResolutionError(f"{path}: invalid frontmatter name {name!r}.")
        if not _copies(path.parent, Path(path.name), sandbox):
            raise SkillResolutionError(f"{path}: SKILL.md would not be installed.")
        if (key := name.lower()) in seen:
            prev, prev_path = seen[key]
            why = (
                f"both declare name: {name!r}" if prev == name else f"{prev!r}/{name!r}"
            )
            raise SkillResolutionError(f"two skills {why} ({prev_path}, {path}).")
        seen[key] = (name, path)
        refs.append(SkillRef(name, path, source_kind, git_repo, git_sha))
    return refs


@dataclass(frozen=True)
class Ablation:
    skill_refs: list[SkillRef]
    mcp_servers: dict[str, McpServer]
    names: list[str]
    skill_names: list[str]


def apply_ablation(
    refs: list[SkillRef],
    ablate: list[str],
    mcp_servers: dict[str, McpServer] | None = None,
) -> Ablation:
    servers = dict(mcp_servers or {})
    skill_set, mcp_set = {ref.name for ref in refs}, set(servers)
    rm_skills, rm_servers = set[str](), set[str]()
    unknown, ambiguous = list[str](), list[str]()
    for entry in ablate:
        is_skill = entry.startswith("skill:")
        is_mcp = entry.startswith(MCP_ABLATION_PREFIX)
        name = entry.split(":", 1)[1] if (is_skill or is_mcp) else entry
        in_skills = not is_mcp and name in skill_set
        in_mcp = not is_skill and name in mcp_set
        if in_skills and in_mcp:
            ambiguous.append(name)
        elif in_skills:
            rm_skills.add(name)
        elif in_mcp:
            rm_servers.add(name)
        else:
            unknown.append(entry)
    if unknown:
        raise AblationError(f"--ablate unknown: {', '.join(unknown)}")
    if ambiguous:
        qual = ", ".join(f"skill:{n}/mcp:{n}" for n in ambiguous)
        raise AblationError(f"--ablate ambiguous ({qual})")
    kept_refs = [ref for ref in refs if ref.name not in rm_skills]
    kept_mcp = {k: v for k, v in servers.items() if k not in rm_servers}
    markers = sorted([*rm_skills, *(f"{MCP_ABLATION_PREFIX}{n}" for n in rm_servers)])
    return Ablation(kept_refs, kept_mcp, markers, sorted(rm_skills))


def validate_activates(
    tasks: list, refs: list[SkillRef], *, spec_label: str = "spec", closed: bool = True
) -> None:
    if not closed:
        return
    declared = {ref.name for ref in refs}
    for task in tasks:
        if unknown := [n for n in (task.activates or []) if n not in declared]:
            listed = ", ".join(sorted(declared)) or "(none)"
            msg = f"Task '{task.name}': {', '.join(unknown)} not declared ({listed})."
            raise SkillResolutionError(msg)


def declared_slash_command(
    turn: PlantedTurn, refs: list[SkillRef]
) -> tuple[str, str] | None:
    cmd = turn.slash_command
    return cmd if cmd and cmd[0] in {ref.name for ref in refs} else None


def undeclared_slash_commands(
    histories: dict[str, list], refs: list[SkillRef]
) -> list[str]:
    declared = {r.name for r in refs}
    return [
        f"Task '{t}' plants /{c[0]}, undeclared in skills:."
        for t, turns in histories.items()
        for turn in turns
        if (c := turn.slash_command) and c[0] not in declared
    ]


def install_skills(
    refs: list[SkillRef], skills_root: Path, forbidden_files: list[str]
) -> None:
    sandbox = SpecSandbox(declared=list(forbidden_files))
    for ref in refs:
        for rel in installed_files(ref.directory, sandbox):
            target = skills_root / ref.name / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ref.directory / rel, target)


def installed_files(directory: Path, sandbox: SpecSandbox) -> list[Path]:
    return [
        r
        for p in sorted(directory.rglob("*"))
        if p.is_file() and _copies(directory, r := p.relative_to(directory), sandbox)
    ]


def _copies(directory: Path, rel: Path, sandbox: SpecSandbox) -> bool:
    item, paths = directory / rel, [rel]
    if item.is_symlink():
        target, root = item.resolve(), directory.resolve()
        rel_t = target.relative_to(root) if target.is_relative_to(root) else target
        paths.append(rel_t)
    with suppress(OSError):
        ok = all(_permitted(p, sandbox) for p in paths)
        return ok and item.stat().st_size <= _MAX_FILE_BYTES
    return False


def _permitted(path: Path, sandbox: SpecSandbox) -> bool:
    return (
        _EXCLUDE_DIRS.isdisjoint(path.parts)
        and not path.name.endswith(".eval.yaml")
        and sandbox.permits_install(path.as_posix())
    )


def _links_escaping(skill_md: Path, checkout: Path) -> list[str]:
    root, parts = checkout.resolve(), skill_md.relative_to(checkout).parts

    def bad(p: Path) -> bool:
        return p.is_symlink() and not p.resolve().is_relative_to(root)

    selected = [checkout.joinpath(*parts[:i]) for i in range(1, len(parts) + 1)]
    if found := [str(p.relative_to(checkout)) for p in selected if bad(p)]:
        return found
    skill_dir, empty = skill_md.parent, SpecSandbox()
    return [
        str(p.relative_to(checkout))
        for p in sorted(skill_dir.rglob("*"))
        if bad(p) and not p.is_dir() and _permitted(p.relative_to(skill_dir), empty)
    ]
