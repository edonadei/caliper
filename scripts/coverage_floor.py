"""Fail when any pure domain Rust module falls below the per-file coverage floor.

Reads `[tool.caliper.coverage]` in `pyproject.toml` (include globs, exclude
paths, and `fail_under`). Accepts either an LLVM coverage JSON export
(`llvm-cov export --format=text --summary-only` or `cargo llvm-cov --json`) or
`--run` to collect coverage directly using rustup's `llvm-tools-preview`.

Usage:
    python3 scripts/coverage_floor.py coverage.json
    python3 scripts/coverage_floor.py --run
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

if sys.version_info >= (3, 11):
    import tomllib
else:
    import tomli as tomllib

ROOT = Path(__file__).resolve().parent.parent


def _norm(path: str | Path, root: Path) -> str:
    p = Path(path)
    try:
        return p.resolve().relative_to(root.resolve()).as_posix()
    except ValueError:
        return p.as_posix()


def expected_modules(config: dict, root: Path) -> list[str]:
    excluded = {Path(p).as_posix() for p in config.get("exclude", [])}
    found: set[str] = set()
    for pattern in config["include"]:
        for match in root.glob(pattern):
            if match.is_file():
                rel = match.relative_to(root).as_posix()
                if rel not in excluded:
                    found.add(rel)
    return sorted(found)


def collect_llvm_coverage(root: Path) -> dict:
    """Run workspace tests with `-C instrument-coverage` and export LLVM JSON."""
    sysroot = subprocess.run(
        ["rustc", "--print", "sysroot"],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    vv = subprocess.run(
        ["rustc", "-vV"], cwd=root, check=True, capture_output=True, text=True
    ).stdout
    host = next(
        line.split(":", 1)[1].strip()
        for line in vv.splitlines()
        if line.startswith("host:")
    )
    llvm_bin = Path(sysroot) / "lib" / "rustlib" / host / "bin"
    ext = ".exe" if os.name == "nt" else ""
    llvm_profdata = llvm_bin / f"llvm-profdata{ext}"
    llvm_cov = llvm_bin / f"llvm-cov{ext}"
    if not llvm_profdata.is_file() or not llvm_cov.is_file():
        raise RuntimeError(
            f"llvm-tools-preview missing under {llvm_bin}; install with "
            "`rustup component add llvm-tools-preview`"
        )

    cov_dir = root / "target" / "cov-floor"
    if cov_dir.exists():
        for prof in cov_dir.glob("*.profraw"):
            prof.unlink()
        merged = cov_dir / "merged.profdata"
        if merged.exists():
            merged.unlink()
    cov_dir.mkdir(parents=True, exist_ok=True)

    env = {
        **os.environ,
        "RUSTFLAGS": "-C instrument-coverage",
        "LLVM_PROFILE_FILE": str(cov_dir / "caliper-%p-%m.profraw"),
    }
    subprocess.run(
        [
            "cargo",
            "test",
            "--workspace",
            "--target-dir",
            str(cov_dir),
            "--quiet",
        ],
        cwd=root,
        env=env,
        check=True,
    )
    profraws = sorted(str(p) for p in cov_dir.glob("*.profraw"))
    if not profraws:
        raise RuntimeError(f"no .profraw files produced under {cov_dir}")

    merged = cov_dir / "merged.profdata"
    subprocess.run(
        [str(llvm_profdata), "merge", "-sparse", *profraws, "-o", str(merged)],
        cwd=root,
        check=True,
    )

    build_msgs = subprocess.run(
        [
            "cargo",
            "test",
            "--workspace",
            "--no-run",
            "--target-dir",
            str(cov_dir),
            "--message-format=json",
        ],
        cwd=root,
        env=env,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    objects: list[str] = []
    seen: set[str] = set()
    for line in build_msgs.splitlines():
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        exe = msg.get("executable")
        if msg.get("reason") == "compiler-artifact" and exe and exe not in seen:
            if Path(exe).is_file():
                seen.add(exe)
                objects.append(exe)
    if not objects:
        raise RuntimeError("no instrumented test executables found")

    cmd = [
        str(llvm_cov),
        "export",
        "--format=text",
        "--summary-only",
        f"--instr-profile={merged}",
    ]
    for obj in objects:
        cmd.extend(["-object", obj])
    exported = subprocess.run(
        cmd, cwd=root, check=True, capture_output=True, text=True
    ).stdout
    return json.loads(exported)


def evaluate(
    report: dict, config: dict, root: Path = ROOT
) -> tuple[list[str], list[str]]:
    """Return `(summary_lines, failure_lines)` for every expected pure module."""
    floor = float(config["fail_under"])
    expected = expected_modules(config, root)
    by_rel: dict[str, dict] = {}
    for entry in report.get("data", [{}])[0].get("files", []):
        rel = _norm(entry["filename"], root)
        by_rel[rel] = entry["summary"]

    summaries: list[str] = []
    failures: list[str] = []
    for rel in expected:
        summary = by_rel.get(rel)
        if summary is None:
            failures.append(
                f"{rel}: not in coverage report; run the full workspace suite"
            )
            continue
        lines_pct = float(summary["lines"]["percent"])
        regions_pct = float(summary["regions"]["percent"])
        summaries.append(
            f"{rel:50s} lines={lines_pct:5.1f}%  regions={regions_pct:5.1f}%"
        )
        if lines_pct < floor or regions_pct < floor:
            failures.append(
                f"{rel}: lines {lines_pct:.1f}%, regions {regions_pct:.1f}% "
                f"(floor {floor:g}%)"
            )
    return summaries, failures


def main(argv: list[str], root: Path = ROOT) -> int:
    with (root / "pyproject.toml").open("rb") as f:
        config = tomllib.load(f)["tool"]["caliper"]["coverage"]

    if argv == ["--run"]:
        report = collect_llvm_coverage(root)
    elif len(argv) == 1:
        report = json.loads(Path(argv[0]).read_text(encoding="utf-8"))
    else:
        print(
            "usage: python3 scripts/coverage_floor.py [--run | coverage.json]",
            file=sys.stderr,
        )
        return 2

    summaries, failures = evaluate(report, config, root)
    for line in summaries:
        print(line)
    if failures:
        print("", file=sys.stderr)
        for line in failures:
            print(f"FAIL: {line}", file=sys.stderr)
        print(
            "Each pure domain module is held to the floor on its own: add tests "
            "for the files above.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    _ = shutil
    sys.exit(main(sys.argv[1:]))
