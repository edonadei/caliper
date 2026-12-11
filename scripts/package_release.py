"""Package prebuilt Caliper release artifacts from maturin wheels.

Single source of truth for extracting binaries from maturin wheels into:
- GitHub Release archives (.tar.gz / .zip) + SHA256SUMS.txt
- Homebrew tap Formula/caliper.rb
- npm optionalDependencies packages (caliper-eval + @edonadei/caliper-*)

Usage:
    python3 scripts/package_release.py verify-version [--tag v0.27.2]
    python3 scripts/package_release.py extract-wheel --wheel-dir dist --target <triple> --out-dir release-assets
    python3 scripts/package_release.py checksums --assets-dir release-assets --out release-assets/SHA256SUMS.txt
    python3 scripts/package_release.py render-formula --version 0.27.2 --checksums release-assets/SHA256SUMS.txt --out Formula/caliper.rb
    python3 scripts/package_release.py stage-npm --version 0.27.2 --assets-dir release-assets --out-dir npm-dist
    python3 scripts/package_release.py stage-npm --bootstrap --out-dir /tmp/caliper-npm-bootstrap
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import shutil
import stat
import sys
import tarfile
import zipfile
from dataclasses import dataclass
from pathlib import Path

if sys.version_info >= (3, 11):
    import tomllib
else:  # pragma: no cover
    import tomli as tomllib

ROOT = Path(__file__).resolve().parent.parent
REPO_SLUG = "edonadei/caliper"
REPO_URL = f"https://github.com/{REPO_SLUG}"
NPM_ROOT_PACKAGE = "caliper-eval"
NPM_SCOPE = "@edonadei"
DESCRIPTION = "A lightweight evaluation harness for agent skills"
LICENSE = "MIT"


@dataclass(frozen=True)
class TargetSpec:
    triple: str
    wheel_os_tag: str
    wheel_arch_tag: str
    archive_ext: str
    binary_name: str
    npm_slug: str
    npm_os: str
    npm_cpu: str
    npm_libc: str | None

    @property
    def archive_name(self) -> str:
        return f"caliper-{self.triple}.{self.archive_ext}"

    @property
    def npm_package(self) -> str:
        return f"{NPM_SCOPE}/{self.npm_slug}"


TARGETS: tuple[TargetSpec, ...] = (
    TargetSpec(
        triple="x86_64-unknown-linux-gnu",
        wheel_os_tag="manylinux",
        wheel_arch_tag="x86_64",
        archive_ext="tar.gz",
        binary_name="caliper",
        npm_slug="caliper-linux-x64-gnu",
        npm_os="linux",
        npm_cpu="x64",
        npm_libc="glibc",
    ),
    TargetSpec(
        triple="aarch64-unknown-linux-gnu",
        wheel_os_tag="manylinux",
        wheel_arch_tag="aarch64",
        archive_ext="tar.gz",
        binary_name="caliper",
        npm_slug="caliper-linux-arm64-gnu",
        npm_os="linux",
        npm_cpu="arm64",
        npm_libc="glibc",
    ),
    TargetSpec(
        triple="aarch64-apple-darwin",
        wheel_os_tag="macosx",
        wheel_arch_tag="arm64",
        archive_ext="tar.gz",
        binary_name="caliper",
        npm_slug="caliper-darwin-arm64",
        npm_os="darwin",
        npm_cpu="arm64",
        npm_libc=None,
    ),
    TargetSpec(
        triple="x86_64-apple-darwin",
        wheel_os_tag="macosx",
        wheel_arch_tag="x86_64",
        archive_ext="tar.gz",
        binary_name="caliper",
        npm_slug="caliper-darwin-x64",
        npm_os="darwin",
        npm_cpu="x64",
        npm_libc=None,
    ),
    TargetSpec(
        triple="x86_64-pc-windows-msvc",
        wheel_os_tag="win_amd64",
        wheel_arch_tag="win_amd64",
        archive_ext="zip",
        binary_name="caliper.exe",
        npm_slug="caliper-win32-x64",
        npm_os="win32",
        npm_cpu="x64",
        npm_libc=None,
    ),
)

TARGETS_BY_TRIPLE: dict[str, TargetSpec] = {t.triple: t for t in TARGETS}


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def read_workspace_versions(root: Path = ROOT) -> tuple[str, str]:
    cargo = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    pyproject = tomllib.loads((root / "pyproject.toml").read_text(encoding="utf-8"))
    cargo_version = str(cargo["workspace"]["package"]["version"])
    py_version = str(pyproject["project"]["version"])
    return cargo_version, py_version


def verify_version(tag: str | None = None, root: Path = ROOT) -> str:
    cargo_ver, py_ver = read_workspace_versions(root)
    if cargo_ver != py_ver:
        raise SystemExit(
            f"Version mismatch: Cargo.toml has {cargo_ver!r}, pyproject.toml has {py_ver!r}"
        )
    if tag is not None:
        normalized = tag[1:] if tag.startswith("v") else tag
        if normalized != cargo_ver:
            raise SystemExit(
                f"Tag mismatch: tag {tag!r} does not match Cargo.toml/pyproject.toml version {cargo_ver!r}"
            )
    return cargo_ver


def find_matching_wheel(wheel_dir: Path, spec: TargetSpec) -> Path:
    matches = sorted(
        path
        for path in wheel_dir.glob("*.whl")
        if spec.wheel_os_tag in path.name and spec.wheel_arch_tag in path.name
    )
    if len(matches) != 1:
        found = [p.name for p in sorted(wheel_dir.glob("*.whl"))]
        raise SystemExit(
            f"Expected exactly 1 wheel for {spec.triple} in {wheel_dir}, found {len(matches)} (all wheels: {found})"
        )
    return matches[0]


def read_binary_from_wheel(wheel_path: Path, binary_name: str) -> bytes:
    suffix = f".data/scripts/{binary_name}"
    with zipfile.ZipFile(wheel_path, "r") as zf:
        entries = [name for name in zf.namelist() if name.endswith(suffix)]
        if len(entries) != 1:
            raise SystemExit(
                f"Expected 1 binary matching *{suffix} in {wheel_path.name}, found {entries}"
            )
        data = zf.read(entries[0])
    if not data:
        raise SystemExit(f"Extracted empty binary {entries[0]} from {wheel_path.name}")
    return data


def write_release_archive(data: bytes, spec: TargetSpec, out_dir: Path) -> Path:
    out_dir.mkdir(parents=True, exist_ok=True)
    archive_path = out_dir / spec.archive_name
    if spec.archive_ext == "tar.gz":
        with tarfile.open(archive_path, "w:gz", format=tarfile.PAX_FORMAT) as tf:
            info = tarfile.TarInfo(name=spec.binary_name)
            info.size = len(data)
            info.mode = 0o755
            info.mtime = 0
            info.uid = 0
            info.gid = 0
            info.uname = ""
            info.gname = ""
            tf.addfile(info, io.BytesIO(data))
    elif spec.archive_ext == "zip":
        with zipfile.ZipFile(archive_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            info = zipfile.ZipInfo(
                filename=spec.binary_name, date_time=(1980, 1, 1, 0, 0, 0)
            )
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = (stat.S_IFREG | 0o755) << 16
            zf.writestr(info, data)
    else:
        raise SystemExit(f"Unsupported archive_ext: {spec.archive_ext}")

    digest = sha256_file(archive_path)
    (out_dir / f"{spec.archive_name}.sha256").write_text(
        f"{digest}  {spec.archive_name}\n", encoding="utf-8"
    )
    return archive_path


def pack_binary(binary_path: Path, triple: str, out_dir: Path) -> Path:
    if triple not in TARGETS_BY_TRIPLE:
        raise SystemExit(
            f"Unknown target triple {triple!r}; expected one of {sorted(TARGETS_BY_TRIPLE)}"
        )
    spec = TARGETS_BY_TRIPLE[triple]
    data = binary_path.read_bytes()
    if not data:
        raise SystemExit(f"Binary {binary_path} is empty")
    return write_release_archive(data, spec, out_dir)


def extract_wheel(
    wheel_dir: Path,
    triple: str,
    out_dir: Path,
    bin_out: Path | None = None,
) -> Path:
    if triple not in TARGETS_BY_TRIPLE:
        raise SystemExit(
            f"Unknown target triple {triple!r}; expected one of {sorted(TARGETS_BY_TRIPLE)}"
        )
    spec = TARGETS_BY_TRIPLE[triple]
    wheel_path = find_matching_wheel(wheel_dir, spec)
    data = read_binary_from_wheel(wheel_path, spec.binary_name)
    if bin_out is not None:
        bin_out.parent.mkdir(parents=True, exist_ok=True)
        bin_out.write_bytes(data)
        if spec.archive_ext == "tar.gz":
            bin_out.chmod(0o755)
    return write_release_archive(data, spec, out_dir)


def read_binary_from_archive(archive_path: Path, spec: TargetSpec) -> bytes:
    if spec.archive_ext == "tar.gz":
        with tarfile.open(archive_path, "r:gz") as tf:
            member = tf.getmember(spec.binary_name)
            extracted = tf.extractfile(member)
            if extracted is None:
                raise SystemExit(f"Missing {spec.binary_name} in {archive_path}")
            return extracted.read()
    with zipfile.ZipFile(archive_path, "r") as zf:
        return zf.read(spec.binary_name)


def generate_checksums(assets_dir: Path, out_path: Path) -> dict[str, str]:
    candidates = sorted(
        p
        for p in assets_dir.iterdir()
        if p.is_file()
        and (
            p.name.endswith(".tar.gz")
            or p.name.endswith(".zip")
            or p.name in {"install.sh", "install.ps1"}
        )
    )
    if not candidates:
        raise SystemExit(f"No release assets found in {assets_dir}")
    checksums: dict[str, str] = {}
    lines: list[str] = []
    for path in candidates:
        digest = sha256_file(path)
        checksums[path.name] = digest
        lines.append(f"{digest}  {path.name}")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return checksums


def parse_checksums(path: Path) -> dict[str, str]:
    parsed: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            raise SystemExit(f"Malformed checksum line in {path}: {line!r}")
        digest, name = parts
        parsed[name.lstrip("*")] = digest
    return parsed


def render_formula(version: str, checksums_path: Path, out_path: Path) -> str:
    checksums = parse_checksums(checksums_path)
    required = (
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu",
    )
    shas: dict[str, str] = {}
    for triple in required:
        archive = TARGETS_BY_TRIPLE[triple].archive_name
        if archive not in checksums:
            raise SystemExit(f"Missing checksum for {archive} in {checksums_path}")
        shas[triple] = checksums[archive]

    base = f"{REPO_URL}/releases/download/v{version}"
    formula = f'''class Caliper < Formula
  desc "{DESCRIPTION}"
  homepage "{REPO_URL}"
  version "{version}"
  license "{LICENSE}"

  on_macos do
    on_arm do
      url "{base}/caliper-aarch64-apple-darwin.tar.gz"
      sha256 "{shas["aarch64-apple-darwin"]}"
    end

    on_intel do
      url "{base}/caliper-x86_64-apple-darwin.tar.gz"
      sha256 "{shas["x86_64-apple-darwin"]}"
    end
  end

  on_linux do
    on_arm do
      url "{base}/caliper-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "{shas["aarch64-unknown-linux-gnu"]}"
    end

    on_intel do
      url "{base}/caliper-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "{shas["x86_64-unknown-linux-gnu"]}"
    end
  end

  def install
    bin.install "caliper"
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/caliper --version")
  end
end
'''
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(formula, encoding="utf-8")
    return formula


NPM_LAUNCHER_JS = r"""#!/usr/bin/env node
"use strict";

const { spawnSync } = require("node:child_process");

const TARGETS = {
  "darwin:arm64": { pkg: "@edonadei/caliper-darwin-arm64", bin: "bin/caliper" },
  "darwin:x64": { pkg: "@edonadei/caliper-darwin-x64", bin: "bin/caliper" },
  "linux:x64": { pkg: "@edonadei/caliper-linux-x64-gnu", bin: "bin/caliper" },
  "linux:arm64": { pkg: "@edonadei/caliper-linux-arm64-gnu", bin: "bin/caliper" },
  "win32:x64": { pkg: "@edonadei/caliper-win32-x64", bin: "bin/caliper.exe" },
};

function isLinuxMusl() {
  if (process.platform !== "linux") return false;
  try {
    const report = process.report && process.report.getReport();
    return !(report && report.header && report.header.glibcVersionRuntime);
  } catch {
    return false;
  }
}

function resolveBinary() {
  const key = `${process.platform}:${process.arch}`;
  const target = TARGETS[key];
  if (!target) {
    console.error(
      `caliper: unsupported platform ${process.platform}/${process.arch}.\n` +
        `Install from PyPI (uv tool install caliper-eval) or build from source at https://github.com/edonadei/caliper.`
    );
    process.exit(1);
  }
  if (isLinuxMusl()) {
    console.error(
      `caliper: prebuilt npm binaries require glibc on Linux (musl/Alpine is not yet packaged on npm).\n` +
        `Build from source or see https://github.com/edonadei/caliper.`
    );
    process.exit(1);
  }
  try {
    return require.resolve(`${target.pkg}/${target.bin}`);
  } catch {
    console.error(
      `caliper: missing optional platform package ${target.pkg}.\n` +
        `Reinstall without --omit=optional (or --no-optional), e.g. \`npm install -g caliper-eval\`.`
    );
    process.exit(1);
  }
}

const binPath = resolveBinary();
const result = spawnSync(binPath, process.argv.slice(2), { stdio: "inherit" });
if (result.error) {
  console.error(`caliper: failed to launch ${binPath}: ${result.error.message}`);
  process.exit(1);
}
if (result.signal) {
  process.kill(process.pid, result.signal);
}
process.exit(result.status === null ? 1 : result.status);
"""


def _npm_common_meta() -> dict[str, object]:
    return {
        "license": LICENSE,
        "author": "Emrick Donadei",
        "homepage": f"{REPO_URL}#readme",
        "repository": {"type": "git", "url": f"git+{REPO_URL}.git"},
        "bugs": {"url": f"{REPO_URL}/issues"},
        "publishConfig": {"access": "public"},
    }


def stage_npm(
    version: str,
    out_dir: Path,
    assets_dir: Path | None = None,
    bootstrap: bool = False,
    root: Path = ROOT,
) -> dict[str, object]:
    if not bootstrap and assets_dir is None:
        raise SystemExit("stage-npm requires --assets-dir unless --bootstrap is set")
    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    license_src = root / "LICENSE"
    readme_src = root / "README.md"
    publish_order: list[dict[str, str]] = []

    for spec in TARGETS:
        pkg_dir = out_dir / "platforms" / spec.npm_slug
        pkg_dir.mkdir(parents=True, exist_ok=True)
        pkg_json: dict[str, object] = {
            "name": spec.npm_package,
            "version": version,
            "description": f"Prebuilt caliper binary for {spec.npm_os} {spec.npm_cpu}",
            "os": [spec.npm_os],
            "cpu": [spec.npm_cpu],
            "files": ["README.md", "LICENSE"] if bootstrap else ["bin/", "LICENSE"],
            **_npm_common_meta(),
        }
        if spec.npm_libc is not None:
            pkg_json["libc"] = [spec.npm_libc]

        if bootstrap:
            (pkg_dir / "README.md").write_text(
                f"# {spec.npm_package}\n\nBootstrap placeholder for npm OIDC Trusted Publishing setup for {REPO_URL}.\n",
                encoding="utf-8",
            )
        else:
            assert assets_dir is not None
            archive_path = assets_dir / spec.archive_name
            if not archive_path.is_file():
                raise SystemExit(f"Missing release archive {archive_path}")
            binary_bytes = read_binary_from_archive(archive_path, spec)
            bin_dir = pkg_dir / "bin"
            bin_dir.mkdir(parents=True, exist_ok=True)
            bin_file = bin_dir / spec.binary_name
            bin_file.write_bytes(binary_bytes)
            if spec.archive_ext == "tar.gz":
                bin_file.chmod(0o755)

        if license_src.is_file():
            shutil.copy2(license_src, pkg_dir / "LICENSE")
        (pkg_dir / "package.json").write_text(
            json.dumps(pkg_json, indent=2) + "\n", encoding="utf-8"
        )
        publish_order.append(
            {
                "name": spec.npm_package,
                "dir": pkg_dir.relative_to(out_dir).as_posix(),
                "role": "platform",
            }
        )

    root_dir = out_dir / "root"
    root_dir.mkdir(parents=True, exist_ok=True)
    bin_dir = root_dir / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    launcher_path = bin_dir / "caliper.js"
    launcher_path.write_text(NPM_LAUNCHER_JS, encoding="utf-8")
    launcher_path.chmod(0o755)

    root_pkg: dict[str, object] = {
        "name": NPM_ROOT_PACKAGE,
        "version": version,
        "description": DESCRIPTION,
        "keywords": [
            "ai",
            "agents",
            "evals",
            "skills",
            "claude-code",
            "codex",
            "caliper",
        ],
        "bin": {"caliper": "bin/caliper.js"},
        "files": ["bin/", "README.md", "LICENSE"],
        "engines": {"node": ">=18"},
        "optionalDependencies": {spec.npm_package: version for spec in TARGETS},
        **_npm_common_meta(),
    }
    if bootstrap:
        (root_dir / "README.md").write_text(
            f"# {NPM_ROOT_PACKAGE}\n\nBootstrap placeholder for npm OIDC Trusted Publishing setup for {REPO_URL}.\n",
            encoding="utf-8",
        )
    elif readme_src.is_file():
        shutil.copy2(readme_src, root_dir / "README.md")
    if license_src.is_file():
        shutil.copy2(license_src, root_dir / "LICENSE")
    (root_dir / "package.json").write_text(
        json.dumps(root_pkg, indent=2) + "\n", encoding="utf-8"
    )
    publish_order.append(
        {
            "name": NPM_ROOT_PACKAGE,
            "dir": root_dir.relative_to(out_dir).as_posix(),
            "role": "root",
        }
    )

    manifest = {"version": version, "bootstrap": bootstrap, "packages": publish_order}
    (out_dir / "manifest.json").write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )
    return manifest


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Package Caliper release binaries from maturin wheels."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_verify = sub.add_parser(
        "verify-version", help="Verify Cargo/pyproject/tag parity"
    )
    p_verify.add_argument("--tag", default=None, help="Git tag (e.g. v0.27.2)")

    p_extract = sub.add_parser(
        "extract-wheel", help="Extract binary from a maturin wheel"
    )
    p_extract.add_argument("--wheel-dir", type=Path, required=True)
    p_extract.add_argument("--target", required=True)
    p_extract.add_argument("--out-dir", type=Path, required=True)
    p_extract.add_argument("--bin-out", type=Path, default=None)

    p_pack = sub.add_parser(
        "pack-binary", help="Package a standalone binary into a release archive"
    )
    p_pack.add_argument("--binary", type=Path, required=True)
    p_pack.add_argument("--target", required=True)
    p_pack.add_argument("--out-dir", type=Path, required=True)

    p_sums = sub.add_parser("checksums", help="Generate SHA256SUMS.txt")
    p_sums.add_argument("--assets-dir", type=Path, required=True)
    p_sums.add_argument("--out", type=Path, required=True)

    p_formula = sub.add_parser(
        "render-formula", help="Render Homebrew Formula/caliper.rb"
    )
    p_formula.add_argument("--version", required=True)
    p_formula.add_argument("--checksums", type=Path, required=True)
    p_formula.add_argument("--out", type=Path, required=True)

    p_npm = sub.add_parser("stage-npm", help="Stage npm optionalDependencies packages")
    p_npm.add_argument("--version", default=None)
    p_npm.add_argument("--assets-dir", type=Path, default=None)
    p_npm.add_argument("--out-dir", type=Path, required=True)
    p_npm.add_argument("--bootstrap", action="store_true")

    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.command == "verify-version":
        version = verify_version(tag=args.tag)
        print(version)
        return 0
    if args.command == "extract-wheel":
        archive = extract_wheel(args.wheel_dir, args.target, args.out_dir, args.bin_out)
        print(archive)
        return 0
    if args.command == "pack-binary":
        archive = pack_binary(args.binary, args.target, args.out_dir)
        print(archive)
        return 0
    if args.command == "checksums":
        checksums = generate_checksums(args.assets_dir, args.out)
        print(f"Wrote {len(checksums)} checksums to {args.out}")
        return 0
    if args.command == "render-formula":
        render_formula(args.version, args.checksums, args.out)
        print(f"Wrote Homebrew formula to {args.out}")
        return 0
    if args.command == "stage-npm":
        version = args.version or (
            "0.0.0-bootstrap" if args.bootstrap else verify_version()
        )
        manifest = stage_npm(
            version=version,
            out_dir=args.out_dir,
            assets_dir=args.assets_dir,
            bootstrap=args.bootstrap,
        )
        print(
            f"Staged {len(manifest['packages'])} npm packages for {version} in {args.out_dir}"
        )
        return 0
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
