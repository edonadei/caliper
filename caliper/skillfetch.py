"""Materializing git skill sources into a commit-addressed cache (docs/adr/0016, docs/adr/0017)."""

from __future__ import annotations

import hashlib
import os
import re
import shutil
import stat
import subprocess
import tempfile
from collections.abc import Callable, Generator
from contextlib import contextmanager, suppress
from dataclasses import dataclass, field
from pathlib import Path

from caliper.schema.spec import GitSkillSource

_SHA_RE = re.compile(r"^[0-9a-f]{7,40}$")
_SLUG_RE = re.compile(r"[^A-Za-z0-9._-]+")
_SHORTHAND_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*/[A-Za-z0-9][A-Za-z0-9._-]*$")
_RELATIVE_PREFIXES = tuple({f"{d}{sep}" for d in (".", "..") for sep in ("/", os.sep)})
_FILTER_CAPABILITY_RE = re.compile(r"< fetch=[^\n]*\bfilter\b")
_PROBE_ARGS = ("-c", "protocol.version=2", "ls-remote", "origin", "refs/caliper/none")
_GIT_TIMEOUT = 120


def _is_relative(repo: str) -> bool:
    return repo in (".", "..") or repo.startswith(_RELATIVE_PREFIXES)


def _is_checkout(path: Path) -> bool:
    return (path / ".git" / "HEAD").is_file()


def _rmtree(path: Path) -> None:
    def _clear_readonly(func, target, _exc) -> None:
        with suppress(OSError):
            Path(target).chmod(stat.S_IWRITE)
            func(target)

    shutil.rmtree(path, onerror=_clear_readonly)


class SkillFetchError(ValueError):
    pass


@dataclass(frozen=True)
class FetchedSkill:
    path: Path
    sha: str
    repo: str
    checkout: Path


def default_cache_dir() -> Path:
    if override := os.environ.get("CALIPER_CACHE_DIR"):
        return Path(override).expanduser()
    base = os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache"
    return Path(base).expanduser() / "caliper"


@dataclass
class SkillFetcher:
    cache_dir: Path | None = None
    offline: bool = False
    on_warning: Callable[[str], None] | None = None
    warnings: list[str] = field(default_factory=list)
    unresolved: list[str] = field(default_factory=list)
    root: Path = field(init=False)

    def __post_init__(self) -> None:
        self.root = Path(self.cache_dir or default_cache_dir() / "skills")

    def materialize(self, src: GitSkillSource) -> FetchedSkill | None:
        label = self._label(src)
        sha, stale = self._resolve(src)
        if sha is None:
            self.unresolved.append(label)
            return None

        checkout = self._repo_dir(src.repo) / sha
        if not _is_checkout(checkout):
            with self._scratch_repo(checkout.parent, f".{sha[:12]}-", src.repo) as tmp:
                self._git("fetch", "-q", "--depth", "1", "origin", sha, cwd=tmp)
                self._git("checkout", "-q", "FETCH_HEAD", cwd=tmp)
                if checkout.exists() and not _is_checkout(checkout):
                    _rmtree(checkout)
                try:
                    tmp.rename(checkout)
                except OSError:
                    if not _is_checkout(checkout):
                        raise

        skill_md = checkout / src.path
        if not Path(os.path.abspath(skill_md)).is_relative_to(checkout.absolute()):  # noqa: PTH100 - lexical check; symlinks are diagnosed in resolve_skills (docs/adr/0027)
            raise SkillFetchError(f"{label}: '{src.path}' not inside the repo.")
        if not skill_md.is_file():
            raise SkillFetchError(f"{label} does not contain '{src.path}'.")
        if stale:
            msg = f"{label}: remote unreachable; using cached {sha[:7]}"
            self.warnings.append(msg)
            if self.on_warning:
                self.on_warning(msg)
        return FetchedSkill(skill_md, sha, src.repo, checkout)

    def _resolve(self, src: GitSkillSource) -> tuple[str | None, bool]:
        label, ref, repo_dir = self._label(src), src.ref, self._repo_dir(src.repo)
        is_sha = bool(ref and _SHA_RE.match(ref))
        memo_path, memo = repo_dir / "refs.txt", {}
        with suppress(OSError):
            lines = memo_path.read_text(encoding="utf-8").splitlines()
            memo = {k: v for k, _, v in (ln.partition("\t") for ln in lines) if k and v}
        key = ref or "HEAD"
        cached = memo.get(key)
        remembered = cached if cached and _is_checkout(repo_dir / cached) else None
        prefix: str | None = None
        if is_sha and ref:
            if len(ref) == 40 and _is_checkout(repo_dir / ref):
                return ref, False
            if remembered and remembered.startswith(ref):
                return remembered, False
            for c in sorted(repo_dir.iterdir()) if repo_dir.is_dir() else ():
                if c.name.startswith(ref) and _is_checkout(c):
                    prefix = c.name
                    break
        fallback = remembered or prefix
        if self.offline:
            return fallback, fallback is not None
        try:
            out = self._git("ls-remote", self._remote(src.repo), key, f"{key}^{{}}")
        except SkillFetchError as exc:
            if fallback:
                return fallback, True
            raise SkillFetchError(f"{label} could not be fetched: {exc}") from exc
        pairs = (ln.partition("\t") for ln in out.splitlines())
        shas = {n.strip(): s.strip() for s, _, n in pairs}
        names = (key, f"refs/heads/{key}", f"refs/tags/{key}^{{}}", f"refs/tags/{key}")
        sha = next((shas[n] for n in names if n in shas), None)
        if sha is None and is_sha and ref:
            sha = prefix or (ref if len(ref) == 40 else self._expand(src))
        if sha is None:
            msg = f"{label}: remote has no ref '{ref}'." if ref else f"{label}: no HEAD"
            raise SkillFetchError(msg)
        memo[key] = sha
        with suppress(OSError):
            memo_path.parent.mkdir(parents=True, exist_ok=True)
            body = "".join(f"{k}\t{v}\n" for k, v in sorted(memo.items()))
            memo_path.write_text(body, encoding="utf-8")
        return sha, False

    @contextmanager
    def _scratch_repo(
        self, parent: Path, prefix: str, repo: str, *, bare: bool = False
    ) -> Generator[Path, None, None]:
        parent.mkdir(parents=True, exist_ok=True)
        scratch = Path(tempfile.mkdtemp(prefix=prefix, dir=parent))
        try:
            self._git("init", "-q", *(["--bare"] if bare else []), cwd=scratch)
            self._git("remote", "add", "origin", self._remote(repo), cwd=scratch)
            yield scratch
        finally:
            if scratch.exists():
                _rmtree(scratch)

    def _expand(self, src: GitSkillSource) -> str:
        label = self._label(src)
        with self._scratch_repo(self.root, ".expand-", src.repo, bare=True) as tmp:
            trace = tmp / "trace.pkt"
            self._git(*_PROBE_ARGS, cwd=tmp, env={"GIT_TRACE_PACKET": str(trace)})
            text = trace.read_text(errors="replace") if trace.is_file() else ""
            if not _FILTER_CAPABILITY_RE.search(text):
                msg = f"{label}: does not support partial fetches (full 40-character commit)."
                raise SkillFetchError(msg)
            try:
                self._git("fetch", "-q", "--filter=tree:0", "--tags", "origin", cwd=tmp)
                rev = f"{src.ref}^{{commit}}"
                return self._git("rev-parse", "--verify", rev, cwd=tmp).strip()
            except SkillFetchError as exc:
                msg = f"{label}: cannot expand '{src.ref}' ({exc}); full 40-character commit."
                raise SkillFetchError(msg) from exc

    @staticmethod
    def clone_url(repo: str) -> str:
        return f"https://github.com/{repo}" if _SHORTHAND_RE.match(repo) else repo

    @classmethod
    def _remote(cls, repo: str) -> str:
        remote = cls.clone_url(repo)
        return str(Path(remote).resolve()) if _is_relative(remote) else remote

    def _repo_dir(self, repo: str) -> Path:
        key = self._remote(repo) if _is_relative(repo) else repo
        digest = hashlib.sha256(key.encode()).hexdigest()[:12]
        slug = _SLUG_RE.sub("-", key).strip("-")[-40:] or "repo"
        return self.root / f"{slug}-{digest}"

    @staticmethod
    def _label(src: GitSkillSource) -> str:
        return f"{src.repo}@{src.ref}" if src.ref else src.repo

    @staticmethod
    def _git(
        *args: str, cwd: Path | None = None, env: dict[str, str] | None = None
    ) -> str:
        cmd = args[0]
        try:
            proc = subprocess.run(
                ["git", "-c", "core.longpaths=true", *args],
                cwd=cwd,
                env={**os.environ, **env} if env else None,
                capture_output=True,
                text=True,
                timeout=_GIT_TIMEOUT,
            )
        except FileNotFoundError:
            raise SkillFetchError("git is not installed.") from None
        except subprocess.TimeoutExpired:
            msg = f"git {cmd} timed out after {_GIT_TIMEOUT}s"
            raise SkillFetchError(msg) from None
        if proc.returncode != 0:
            detail = (proc.stderr or proc.stdout).strip().splitlines()
            err = detail[0] if detail else "unknown error"
            raise SkillFetchError(f"git {cmd} failed: {err}")
        return proc.stdout
