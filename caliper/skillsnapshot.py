"""Snapshotting installed skill files and provenance for skill drift (docs/adr/0017)."""

from __future__ import annotations

import hashlib
from contextlib import suppress
from pathlib import Path

from caliper import sandbox, skillfetch, skills
from caliper.schema.results import FileSnapshot, SkillSnapshot


def snapshot_skill(
    ref: skills.SkillRef, forbidden_files: list[str] | None = None
) -> SkillSnapshot:
    path = Path(ref.path).expanduser().resolve()
    files: dict[str, FileSnapshot] = {}
    git_repo = git_sha = None
    if path.exists():
        box = sandbox.SpecSandbox(declared=list(forbidden_files or []))
        for rel in skills.installed_files(ref.directory, box):
            data = (ref.directory / rel).read_bytes()
            content = None
            with suppress(UnicodeDecodeError):
                content = data.decode("utf-8")
            digest = f"sha256:{hashlib.sha256(data).hexdigest()}"
            files[rel.as_posix()] = FileSnapshot(content=content, hash=digest)
        if ref.source_kind == "git":
            git_repo, git_sha = ref.git_repo, ref.git_sha
        else:
            with suppress(skillfetch.SkillFetchError):
                out = skillfetch.SkillFetcher._git(
                    "rev-parse", "--show-toplevel", "HEAD", cwd=path.parent
                ).splitlines()
                if len(out) == 2:
                    git_repo, git_sha = out[0].strip(), out[1].strip()
    return SkillSnapshot(
        name=ref.name,
        path=str(path),
        source_kind=ref.source_kind,
        git_repo=git_repo,
        git_sha=git_sha,
        files=files,
    )
