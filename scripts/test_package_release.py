"""Unit and smoke tests for scripts/package_release.py and scripts/install.sh."""

from __future__ import annotations

import json
import platform
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_release as pr


def _make_fake_wheel(
    wheel_dir: Path, spec: pr.TargetSpec, version: str, payload: bytes
) -> Path:
    if spec.triple == "x86_64-unknown-linux-gnu":
        tag = "manylinux2014_x86_64.manylinux_2_17_x86_64"
    elif spec.triple == "aarch64-unknown-linux-gnu":
        tag = "manylinux2014_aarch64.manylinux_2_17_aarch64"
    elif spec.triple == "aarch64-apple-darwin":
        tag = "macosx_11_0_arm64"
    elif spec.triple == "x86_64-apple-darwin":
        tag = "macosx_10_12_x86_64"
    else:
        tag = "win_amd64"

    wheel_path = wheel_dir / f"caliper_eval-{version}-py3-none-{tag}.whl"
    with zipfile.ZipFile(wheel_path, "w") as zf:
        zf.writestr(f"caliper_eval-{version}.data/scripts/{spec.binary_name}", payload)
        zf.writestr(f"caliper_eval-{version}.dist-info/WHEEL", "Wheel-Version: 1.0\n")
    return wheel_path


class PackageReleaseTests(unittest.TestCase):
    def test_verify_version_matches_repo_and_rejects_mismatched_tag(self) -> None:
        version = pr.verify_version()
        self.assertEqual(pr.verify_version(tag=f"v{version}"), version)
        with self.assertRaises(SystemExit):
            pr.verify_version(tag="v0.0.0-mismatch")

    def test_full_pipeline_extract_checksums_formula_and_npm_staging(self) -> None:
        version = "0.27.2"
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            wheels = tmp / "wheels"
            assets = tmp / "assets"
            wheels.mkdir()
            assets.mkdir()

            payloads: dict[str, bytes] = {}
            for spec in pr.TARGETS:
                payload = f"FAKE-BIN-{spec.triple}-{version}\n".encode()
                payloads[spec.triple] = payload
                _make_fake_wheel(wheels, spec, version, payload)
                archive = pr.extract_wheel(wheels, spec.triple, assets)
                self.assertTrue(archive.is_file())
                self.assertTrue((assets / f"{spec.archive_name}.sha256").is_file())
                self.assertEqual(pr.read_binary_from_archive(archive, spec), payload)
                if spec.archive_ext == "tar.gz":
                    with tarfile.open(archive, "r:gz") as tf:
                        member = tf.getmember("caliper")
                        self.assertEqual(member.mode, 0o755)

            shutil.copy2(pr.ROOT / "scripts" / "install.sh", assets / "install.sh")
            shutil.copy2(pr.ROOT / "scripts" / "install.ps1", assets / "install.ps1")

            sums_path = assets / "SHA256SUMS.txt"
            checksums = pr.generate_checksums(assets, sums_path)
            self.assertEqual(len(checksums), len(pr.TARGETS) + 2)
            self.assertEqual(pr.parse_checksums(sums_path), checksums)

            formula_path = tmp / "Formula" / "caliper.rb"
            formula = pr.render_formula(version, sums_path, formula_path)
            self.assertIn(f'version "{version}"', formula)
            for triple in (
                "aarch64-apple-darwin",
                "x86_64-apple-darwin",
                "aarch64-unknown-linux-gnu",
                "x86_64-unknown-linux-gnu",
            ):
                archive_name = pr.TARGETS_BY_TRIPLE[triple].archive_name
                self.assertIn(f"releases/download/v{version}/{archive_name}", formula)
                self.assertIn(checksums[archive_name], formula)

            ruby = shutil.which("ruby")
            if ruby:
                res = subprocess.run(
                    [ruby, "-c", str(formula_path)],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)

            npm_dir = tmp / "npm-dist"
            manifest = pr.stage_npm(version=version, out_dir=npm_dir, assets_dir=assets)
            pkgs = manifest["packages"]
            self.assertEqual(len(pkgs), len(pr.TARGETS) + 1)
            self.assertEqual(
                [p["role"] for p in pkgs[:-1]], ["platform"] * len(pr.TARGETS)
            )
            self.assertEqual(pkgs[-1]["role"], "root")
            self.assertEqual(pkgs[-1]["name"], "caliper-eval")

            root_pkg = json.loads(
                (npm_dir / "root" / "package.json").read_text(encoding="utf-8")
            )
            self.assertNotIn("scripts", root_pkg)
            self.assertEqual(root_pkg["bin"], {"caliper": "bin/caliper.js"})
            self.assertEqual(len(root_pkg["optionalDependencies"]), len(pr.TARGETS))

            for spec in pr.TARGETS:
                plat_dir = npm_dir / "platforms" / spec.npm_slug
                plat_pkg = json.loads(
                    (plat_dir / "package.json").read_text(encoding="utf-8")
                )
                self.assertNotIn("scripts", plat_pkg)
                self.assertEqual(plat_pkg["os"], [spec.npm_os])
                self.assertEqual(plat_pkg["cpu"], [spec.npm_cpu])
                if spec.npm_libc:
                    self.assertEqual(plat_pkg["libc"], [spec.npm_libc])
                else:
                    self.assertNotIn("libc", plat_pkg)
                bin_path = plat_dir / "bin" / spec.binary_name
                self.assertEqual(bin_path.read_bytes(), payloads[spec.triple])

    def test_bootstrap_npm_staging_requires_no_binaries(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            npm_dir = Path(tmp_str) / "bootstrap"
            manifest = pr.stage_npm(
                version="0.0.0-bootstrap", out_dir=npm_dir, bootstrap=True
            )
            self.assertTrue(manifest["bootstrap"])
            self.assertEqual(len(manifest["packages"]), len(pr.TARGETS) + 1)
            for spec in pr.TARGETS:
                plat_dir = npm_dir / "platforms" / spec.npm_slug
                self.assertTrue((plat_dir / "package.json").is_file())
                self.assertTrue((plat_dir / "README.md").is_file())
                self.assertFalse((plat_dir / "bin").exists())

    def test_npm_launcher_executes_platform_binary_and_forwards_exit_code(self) -> None:
        node = shutil.which("node")
        if not node:
            self.skipTest("node not installed")

        sys_name = platform.system().lower()
        machine = platform.machine().lower()
        if sys_name == "darwin" and machine in {"arm64", "aarch64"}:
            slug = "caliper-darwin-arm64"
        elif sys_name == "darwin" and machine in {"x86_64", "amd64"}:
            slug = "caliper-darwin-x64"
        elif sys_name == "linux" and machine in {"x86_64", "amd64"}:
            slug = "caliper-linux-x64-gnu"
        elif sys_name == "linux" and machine in {"arm64", "aarch64"}:
            slug = "caliper-linux-arm64-gnu"
        else:
            self.skipTest(f"no native JS launcher smoke test for {sys_name}/{machine}")

        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            npm_dir = tmp / "npm"
            pr.stage_npm(version="0.27.2", out_dir=npm_dir, bootstrap=True)
            plat_bin_dir = (
                npm_dir / "root" / "node_modules" / "@edonadei" / slug / "bin"
            )
            plat_bin_dir.mkdir(parents=True, exist_ok=True)
            fake_bin = plat_bin_dir / "caliper"
            fake_bin.write_text(
                '#!/bin/sh\necho "caliper-smoke:$*"\nexit 0\n', encoding="utf-8"
            )
            fake_bin.chmod(stat.S_IRWXU)

            res = subprocess.run(
                [node, str(npm_dir / "root" / "bin" / "caliper.js"), "--version"],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(res.stdout.strip(), "caliper-smoke:--version")

    def test_pack_binary_repacks_archive_and_updates_sha256(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp = Path(tmp_str)
            bin_path = tmp / "caliper"
            payload = b"SIGNED-MACHO-BINARY\n"
            bin_path.write_bytes(payload)
            out_dir = tmp / "out"
            archive = pr.pack_binary(bin_path, "x86_64-apple-darwin", out_dir)
            self.assertEqual(
                pr.read_binary_from_archive(
                    archive, pr.TARGETS_BY_TRIPLE["x86_64-apple-darwin"]
                ),
                payload,
            )
            sha_file = out_dir / "caliper-x86_64-apple-darwin.tar.gz.sha256"
            self.assertTrue(
                sha_file.read_text(encoding="utf-8").startswith(pr.sha256_file(archive))
            )

    def test_install_sh_passes_posix_syntax_check(self) -> None:
        if platform.system().lower() == "windows":
            self.skipTest("POSIX sh syntax check is Unix-only")
        res = subprocess.run(
            ["sh", "-n", str(pr.ROOT / "scripts" / "install.sh")],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res.returncode, 0, res.stderr)


if __name__ == "__main__":
    unittest.main()
