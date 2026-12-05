"""Snapshotting installed skill files and provenance for skill drift (docs/adr/0017)."""

from __future__ import annotations

import hashlib
from contextlib import suppress
from pathlib import Path

from caliper.schema.results import FileSnapshot, SkillSnapshot
from caliper.skillfetch import SkillFetcher, SkillFetchError
from caliper.skills import SkillRef, installed_files


def snapshot_skill(ref: SkillRef, forbidden: list[str] | None = None) -> SkillSnapshot:
    path = Path(ref.path).expanduser().resolve()
    files: dict[str, FileSnapshot] = {}
    git_repo, git_sha = ref.git_repo, ref.git_sha
    if path.exists():
        for rel in installed_files(ref.directory, forbidden):
            data = (ref.directory / rel).read_bytes()
            text: str | None = None
            with suppress(UnicodeDecodeError):
                text = data.decode("utf-8")
            digest = f"sha256:{hashlib.sha256(data).hexdigest()}"
            files[rel.as_posix()] = FileSnapshot(content=text, hash=digest)
        if ref.source_kind != "git":
            with suppress(SkillFetchError):
                git = SkillFetcher._git
                out = git("rev-parse", "--show-toplevel", "HEAD", cwd=path.parent)
                if len(lines := out.strip().splitlines()) == 2:
                    git_repo, git_sha = lines
    return SkillSnapshot(
        name=ref.name,
        path=str(path),
        source_kind=ref.source_kind,
        git_repo=git_repo,
        git_sha=git_sha,
        files=files,
    )
