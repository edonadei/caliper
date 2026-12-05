"""Materializing git skill sources into a commit-addressed cache (docs/adr/0016, docs/adr/0017)."""

from __future__ import annotations

import hashlib
import os
import re
import shutil
import stat
import subprocess
import tempfile
from collections.abc import Callable
from contextlib import contextmanager, suppress
from dataclasses import dataclass, field
from pathlib import Path

from caliper.schema.spec import GitSkillSource

_REL_RE = re.compile(r"^\.\.?($|[/\\])")


def _is_checkout(path: Path) -> bool:
    return (path / ".git" / "HEAD").is_file()


def _rmtree(path: Path) -> None:
    def _clear_readonly(func, target, _exc) -> None:
        with suppress(OSError):
            Path(target).chmod(stat.S_IWRITE)
            func(target)

    shutil.rmtree(path, onerror=_clear_readonly)


class SkillResolutionError(ValueError):
    title: str | None = None


class SkillFetchError(SkillResolutionError): ...


@dataclass(frozen=True)
class FetchedSkill:
    path: Path
    sha: str
    repo: str
    checkout: Path


@dataclass
class SkillFetcher:
    cache_dir: Path | None = None
    offline: bool = False
    on_warning: Callable[[str], None] | None = None
    warnings: list[str] = field(default_factory=list)
    unresolved: list[str] = field(default_factory=list)

    def __post_init__(self) -> None:
        base = os.environ.get("CALIPER_CACHE_DIR") or (
            Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "caliper"
        )
        self.root = Path(self.cache_dir or Path(base).expanduser() / "skills")

    def materialize(self, src: GitSkillSource) -> FetchedSkill | None:
        label, repo_dir = self._label(src), self._repo_dir(src.repo)
        sha, stale = self._resolve(src, label, repo_dir)
        if sha is None:
            self.unresolved.append(label)
            return None
        checkout = repo_dir / sha
        if not _is_checkout(checkout):
            with self._scratch_repo(checkout.parent, f".{sha[:12]}-", src.repo) as tmp:
                self._git("fetch", "-q", "--depth", "1", "origin", sha, cwd=tmp)
                self._git("checkout", "-q", "FETCH_HEAD", cwd=tmp)
                if checkout.exists() and not _is_checkout(checkout):
                    _rmtree(checkout)
                with suppress(OSError):
                    tmp.rename(checkout)
                if not _is_checkout(checkout):
                    tmp.rename(checkout)
        skill_md = checkout / src.path
        if not Path(os.path.abspath(skill_md)).is_relative_to(checkout.absolute()):  # noqa: PTH100 - lexical check; symlinks diagnosed in resolve_skills (docs/adr/0027)
            raise SkillFetchError(f"{label}: '{src.path}' not inside the repo.")
        if not skill_md.is_file():
            raise SkillFetchError(f"{label} does not contain '{src.path}'.")
        if stale:
            msg = f"{label}: remote unreachable; using cached {sha[:7]}"
            self.warnings.append(msg)
            if self.on_warning:
                self.on_warning(msg)
        return FetchedSkill(skill_md, sha, src.repo, checkout)

    def _resolve(self, src: GitSkillSource, label: str, repo_dir: Path):
        ref, key = src.ref, src.ref or "HEAD"
        oid = ref if ref and re.fullmatch(r"[0-9a-f]{7,40}", ref) else None
        memo_path, memo = repo_dir / "refs.txt", {}
        with suppress(OSError, UnicodeDecodeError):
            for line in memo_path.read_text(encoding="utf-8").splitlines():
                ref_k, _, sha_v = line.partition("\t")
                if ref_k and sha_v:
                    memo[ref_k] = sha_v
        cached = memo.get(key)
        remembered = cached if cached and _is_checkout(repo_dir / cached) else None
        prefix: str | None = None
        if oid:
            hit = oid if len(oid) == 40 and _is_checkout(repo_dir / oid) else remembered
            if hit and hit.startswith(oid):
                return hit, False
            dirs = sorted(repo_dir.iterdir()) if repo_dir.is_dir() else ()
            hits = (c.name for c in dirs if c.name.startswith(oid) and _is_checkout(c))
            prefix = next(hits, None)
        fallback = remembered or prefix
        if self.offline:
            return fallback, fallback is not None
        try:
            out = self._git("ls-remote", self._remote(src.repo), key, f"{key}^{{}}")
        except SkillFetchError as exc:
            if fallback:
                return fallback, True
            raise SkillFetchError(f"{label} could not be fetched: {exc}") from exc
        pairs = (ln.strip().partition("\t") for ln in out.splitlines())
        shas = {n: s for s, _, n in pairs}
        names = (key, f"refs/heads/{key}", f"refs/tags/{key}^{{}}", f"refs/tags/{key}")
        sha = next((shas[n] for n in names if n in shas), None)
        if sha is None and oid:
            sha = prefix or (oid if len(oid) == 40 else self._expand(src, label))
        if sha is None:
            raise SkillFetchError(f"{label}: remote has no ref '{key}'.")
        memo[key] = sha
        with suppress(OSError):
            memo_path.parent.mkdir(parents=True, exist_ok=True)
            lines = "".join(f"{k}\t{v}\n" for k, v in sorted(memo.items()))
            memo_path.write_text(lines, encoding="utf-8")
        return sha, False

    @contextmanager
    def _scratch_repo(self, parent: Path, prefix: str, repo: str, bare: bool = False):
        parent.mkdir(parents=True, exist_ok=True)
        scratch = Path(tempfile.mkdtemp(prefix=prefix, dir=parent))
        try:
            self._git("init", "-q", *(["--bare"] if bare else []), cwd=scratch)
            self._git("remote", "add", "origin", self._remote(repo), cwd=scratch)
            yield scratch
        finally:
            if scratch.exists():
                _rmtree(scratch)

    def _expand(self, src: GitSkillSource, label: str) -> str:
        hint = "full 40-character commit"
        with self._scratch_repo(self.root, ".expand-", src.repo, bare=True) as tmp:
            trace = tmp / "trace.pkt"
            env = {
                "GIT_TRACE_PACKET": str(trace),
                "GIT_CONFIG_COUNT": "1",
                "GIT_CONFIG_KEY_0": "protocol.version",
                "GIT_CONFIG_VALUE_0": "2",
            }
            self._git("ls-remote", "origin", "refs/caliper/none", cwd=tmp, env=env)
            pkt = ""
            with suppress(OSError):
                pkt = trace.read_text(encoding="utf-8", errors="replace")
            if not re.search(r"< fetch=[^\n]*\bfilter\b", pkt):
                msg = f"{label}: does not support partial fetches ({hint})"
                raise SkillFetchError(msg)
            try:
                self._git("fetch", "-q", "--filter=tree:0", "--tags", "origin", cwd=tmp)
                rev = f"{src.ref}^{{commit}}"
                return self._git("rev-parse", "--verify", rev, cwd=tmp).strip()
            except SkillFetchError as exc:
                msg = f"{label}: cannot expand '{src.ref}' ({exc}); {hint}"
                raise SkillFetchError(msg) from exc

    @staticmethod
    def clone_url(repo: str) -> str:
        pat = r"[A-Za-z0-9][A-Za-z0-9._-]*/[A-Za-z0-9][A-Za-z0-9._-]*"
        return f"https://github.com/{repo}" if re.fullmatch(pat, repo) else repo

    @classmethod
    def _remote(cls, repo: str) -> str:
        remote = cls.clone_url(repo)
        return str(Path(remote).resolve()) if _REL_RE.match(remote) else remote

    def _repo_dir(self, repo: str) -> Path:
        key = self._remote(repo) if _REL_RE.match(repo) else repo
        digest = hashlib.sha256(key.encode()).hexdigest()[:12]
        slug = re.sub(r"[^A-Za-z0-9._-]+", "-", key).strip("-")[-40:] or "repo"
        return self.root / f"{slug}-{digest}"

    @staticmethod
    def _label(src: GitSkillSource) -> str:
        return f"{src.repo}@{src.ref}" if src.ref else src.repo

    @staticmethod
    def _git(*args: str, cwd: Path | None = None, env: dict[str, str] | None = None):
        try:
            proc = subprocess.run(
                ["git", "-c", "core.longpaths=true", *args],
                cwd=cwd,
                env={**os.environ, **env} if env else None,
                capture_output=True,
                text=True,
                timeout=120,
            )
        except FileNotFoundError:
            raise SkillFetchError("git is not installed.") from None
        except subprocess.TimeoutExpired:
            raise SkillFetchError(f"git {args[0]} timed out after 120s") from None
        if proc.returncode:
            detail = (proc.stderr or proc.stdout).strip().splitlines()
            raise SkillFetchError(f"git {args[0]} failed: {(detail or ['error'])[0]}")
        return proc.stdout
