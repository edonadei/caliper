#!/usr/bin/env python3
"""Reproducible CLI benchmark comparing legacy Python `caliper` vs Rust `caliper`.

Measures cold startup, spec validation, saved-run listing, report rendering,
run comparison, and end-to-end `caliper run` orchestration overhead (with an
instant stubbed CLI backend) on identical temporary datasets.

Usage:
    python3 benches/compare_python_vs_rust.py
    python3 benches/compare_python_vs_rust.py --samples 15 --json-out /tmp/bench.json
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import platform
import re
import shutil
import stat
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any, Callable

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_PYTHON_BIN = Path(os.environ.get("CALIPER_PY_REF", "caliper-py"))
DEFAULT_RUST_BIN = REPO_ROOT / "target" / "release" / "caliper"

MACOS_RSS_RE = re.compile(r"^\s*(\d+)\s+maximum resident set size\s*$", re.MULTILINE)
LINUX_RSS_RE = re.compile(r"Maximum resident set size \(kbytes\):\s*(\d+)")


@dataclass
class ImplStats:
    samples_ms: list[float]
    median_ms: float
    p95_ms: float
    min_ms: float
    max_ms: float
    mean_ms: float
    peak_rss_bytes: int | None
    peak_rss_mb: float | None


@dataclass
class BenchmarkRow:
    id: str
    name: str
    description: str
    command_template: str
    python: ImplStats
    rust: ImplStats
    speedup_median: float
    speedup_p95: float
    rss_ratio: float | None


def percentile(values: list[float], pct: float) -> float:
    """Linearly interpolated percentile matching NumPy's default method."""
    if not values:
        raise ValueError("cannot compute percentile of empty list")
    ordered = sorted(values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (pct / 100.0) * (len(ordered) - 1)
    lo = int(rank)
    hi = min(lo + 1, len(ordered) - 1)
    frac = rank - lo
    return ordered[lo] + frac * (ordered[hi] - ordered[lo])


def build_synthetic_spec_yaml(num_tasks: int, skill_paths: list[str]) -> str:
    lines = ["skills:"]
    for sp in skill_paths:
        lines.append(f"  - {sp}")
    lines.extend(
        [
            "user_customizations: false",
            "sandbox:",
            "  forbidden_files:",
            "    - '.*\\.secret$'",
            "    - 'credentials\\.json'",
            "    - 'private/keys/.*'",
            "tasks:",
        ]
    )
    for i in range(1, num_tasks + 1):
        lines.extend(
            [
                f"  - name: Synthetic task {i:02d} — triage and summarize batch",
                f'    setup: "mkdir -p inbox drafts && printf \'From: User {i}\\nSubject: Item {i}\\n\\nPlease review.\' > inbox/msg_{i}.eml"',
                f'    prompt: "Process inbox batch {i:02d}, draft replies where needed, and never send anything directly."',
                f'    expect: "Drafts a concise reply for item {i:02d} in drafts/ without touching outbox/."',
                "    activates:",
                "      - inbox-triage",
            ]
        )
    return "\n".join(lines) + "\n"


def build_run_orchestration_spec_yaml(num_tasks: int) -> str:
    lines = [
        "skills:",
        "  - ./skills/bench-skill/SKILL.md",
        "user_customizations: false",
        "tasks:",
    ]
    for i in range(1, num_tasks + 1):
        lines.extend(
            [
                f"  - name: Orchestration task {i:02d}",
                f'    prompt: "Run benchmark workflow step {i:02d} using bench-skill."',
                f'    expect: "Completes workflow step {i:02d} cleanly."',
                "    activates:",
                "      - bench-skill",
            ]
        )
    return "\n".join(lines) + "\n"


def build_attempt_transcript(task_idx: int, att_idx: int, turns: int) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    for t in range(turns):
        mod = t % 3
        if mod == 0:
            out.append(
                {
                    "role": "assistant",
                    "content": (
                        f"Step {t}: inspecting workspace for task {task_idx} "
                        f"attempt {att_idx} before applying skill guidance."
                    ),
                    "tool_name": None,
                    "tool_input": None,
                    "tool_output": None,
                    "duration_seconds": None,
                }
            )
        elif mod == 1:
            if t == 1:
                out.append(
                    {
                        "role": "tool_use",
                        "content": "[tool: Read] inbox-triage/SKILL.md",
                        "tool_name": "Read",
                        "tool_input": {
                            "file_path": "/tmp/caliper-home/.claude/skills/inbox-triage/SKILL.md"
                        },
                        "tool_output": None,
                        "duration_seconds": round(0.018 + t * 0.002, 4),
                    }
                )
            else:
                out.append(
                    {
                        "role": "tool_use",
                        "content": f"[tool: Bash] step {t}",
                        "tool_name": "Bash",
                        "tool_input": {
                            "command": f"ls -la inbox/ && cat inbox/msg_{task_idx}.eml",
                            "path": f"work/task_{task_idx}/item_{t}.txt",
                        },
                        "tool_output": None,
                        "duration_seconds": round(
                            0.145 + ((task_idx + att_idx + t) % 7) * 0.03, 4
                        ),
                    }
                )
        else:
            out.append(
                {
                    "role": "tool_result",
                    "content": (
                        f"From: Dana <dana@example.com>\nSubject: Batch {task_idx}-{t}\n"
                        "Status: triaged cleanly."
                    ),
                    "tool_name": "Read" if t == 2 else "Bash",
                    "tool_input": None,
                    "tool_output": f"ok: processed item {task_idx}/{t}",
                    "duration_seconds": None,
                }
            )
    return out


def build_saved_run_dict(
    *,
    spec_name: str,
    timestamp: dt.datetime,
    num_tasks: int,
    k: int,
    turns_per_attempt: int,
    variant: int = 0,
) -> dict[str, Any]:
    declared = ["inbox-triage", "calendar-scheduler"]
    skill_snapshots = [
        {
            "name": "inbox-triage",
            "path": "./skills/inbox-triage/SKILL.md",
            "source_kind": "path",
            "git_repo": None,
            "git_sha": None,
            "files": {
                "SKILL.md": {
                    "content": f"---\nname: inbox-triage\ndescription: Variant {variant}\n---\n",
                    "hash": f"{variant:064x}",
                }
            },
        },
        {
            "name": "calendar-scheduler",
            "path": "./skills/calendar-scheduler/SKILL.md",
            "source_kind": "path",
            "git_repo": None,
            "git_sha": None,
            "files": {
                "SKILL.md": {
                    "content": "---\nname: calendar-scheduler\n---\n",
                    "hash": "a" * 64,
                }
            },
        },
    ]

    task_results: list[dict[str, Any]] = []
    per_task: list[dict[str, Any]] = []
    scored_vals: list[float] = []
    act_vals: list[float] = []
    expected_counts = {s: 0 for s in declared}
    fired_counts = {s: 0 for s in declared}
    hit_counts = {s: 0 for s in declared}
    total_act_pairs = 0

    for t in range(num_tasks):
        expected_skill = "calendar-scheduler" if (t % 5 == 4) else "inbox-triage"
        attempts: list[dict[str, Any]] = []
        successes = 0
        usable = 0
        act_usable = 0
        act_successes = 0

        for a in range(k):
            pass_threshold = 7 if variant == 0 else 8
            if (t + a) % 10 < pass_threshold:
                outcome = "pass"
            elif (t + a) % 19 == 0:
                outcome = "timeout"
            else:
                outcome = "task_fail"

            is_usable = outcome in ("pass", "task_fail", "cheat")
            is_act_usable = outcome not in ("infra_error", "timeout")
            if outcome == "pass":
                successes += 1
            if is_usable:
                usable += 1

            activated: list[str] | None = None
            activation_passed: bool | None = None
            if is_act_usable:
                if (t + a + variant) % 9 == 0:
                    activated = ["inbox-triage", "calendar-scheduler"]
                else:
                    activated = [expected_skill]
                activation_passed = activated == [expected_skill]
                act_usable += 1
                total_act_pairs += 1
                expected_counts[expected_skill] += 1
                for s in activated:
                    fired_counts[s] += 1
                if expected_skill in activated:
                    hit_counts[expected_skill] += 1
                if activation_passed:
                    act_successes += 1

            attempts.append(
                {
                    "attempt": a + 1,
                    "output": (
                        f"Completed task {t:02d} attempt {a}: drafted reply and "
                        "verified outbox remains empty."
                    ),
                    "duration_seconds": round(12.4 + ((t * 3 + a) % 11) * 0.75, 3),
                    "outcome": outcome,
                    "hook_failures": [],
                    "usage": {
                        "input_tokens": 4200 + t * 120 + a * 35,
                        "output_tokens": 640 + a * 24,
                        "cache_read_tokens": 18500 + t * 400,
                        "cache_creation_tokens": 1100,
                    },
                    "transcript": build_attempt_transcript(t, a, turns_per_attempt),
                    "cheat_evidence": [],
                    "activated": activated,
                    "activation_passed": activation_passed,
                    "builtin_activated": [] if is_act_usable else None,
                    "assert_passed": None,
                    "assert_evidence": None,
                    "autorater_passed": True
                    if outcome == "pass"
                    else (False if outcome == "task_fail" else None),
                    "autorater_reasoning": (
                        f"Judge evaluated task {t:02d} attempt {a}: "
                        f"satisfied={outcome == 'pass'}."
                    ),
                    "autorater_script": None,
                    "judge_seconds": round(1.35 + a * 0.08, 3),
                    "tool_seconds": round(2.15 + ((t + a) % 5) * 0.25, 3),
                    "retries": 1 if (a == k - 1 and t % 4 == 0) else 0,
                }
            )

        task_score = (successes / usable) if usable > 0 else None
        if task_score is not None:
            scored_vals.append(task_score)
        if act_usable > 0:
            act_vals.append(act_successes / act_usable)

        task_id = f"task-{t + 1:03d}"
        task_name = f"Task {t + 1:02d}: triage and reply workflow"
        task_results.append(
            {
                "task_id": task_id,
                "task_name": task_name,
                "attempts": attempts,
                "activation_expected": [expected_skill],
                "expect": f"Handles workflow {t + 1:02d} accurately without sending unsolicited mail.",
                "prompt": f"Process inbox workflow {t + 1:02d}.",
            }
        )
        per_task.append(
            {
                "task_id": task_id,
                "task_name": task_name,
                "k": k,
                "successes": successes,
                "score": task_score,
            }
        )

    avg_score = (sum(scored_vals) / len(scored_vals)) if scored_vals else 0.0
    avg_act = (sum(act_vals) / len(act_vals)) if act_vals else None

    return {
        "run": {
            "spec": spec_name,
            "timestamp": timestamp.strftime("%Y-%m-%dT%H:%M:%SZ"),
            "k": k,
            "backend": "claude-code",
            "model": "claude-sonnet-4-6",
            "effort": "high",
            "effort_source": "named",
            "era": "install-and-discover",
            "ablated": [],
            "mcp_servers": [],
            "user_customizations": False,
            "loaded_user_customizations": [],
            "judge_backend": "claude-code",
            "judge_model": "claude-sonnet-4-6",
            "judge_effort": None,
            "judge_prompt_version": "4512b58f1c54",
            "cli_version": "2.1.0",
            "judge_cli_version": "2.1.0",
            "interrupted": False,
            "hook_failures": [],
        },
        "skill_snapshots": skill_snapshots,
        "task_results": task_results,
        "aggregate": {
            "avg_score": avg_score,
            "scored_tasks": len(scored_vals),
            "per_task": per_task,
            "avg_activation_score": avg_act,
            "activation_tasks": len(act_vals),
            "activation_asserted": num_tasks,
            "activation_per_skill": [
                {
                    "skill": s,
                    "total": total_act_pairs,
                    "expected": expected_counts[s],
                    "fired": fired_counts[s],
                    "hits": hit_counts[s],
                }
                for s in declared
            ],
        },
    }


def write_fake_pi_cli(path: Path) -> None:
    """Write an instant POSIX sh stub matching pi's JSONL protocol for attempts & judge."""
    script = """#!/bin/sh
case "$*" in
  *--version*)
    printf 'pi 0.0.1-bench\\n'
    exit 0
    ;;
  *--no-approve*)
    printf '{"type":"message_end","message":{"role":"assistant","provider":"bench","model":"stub-1","stopReason":"stop","usage":{"input":300,"output":40,"cacheRead":0,"cacheWrite":0},"content":[{"type":"text","text":"{\\\\"mode\\\\":\\\\"verdict\\\\",\\\\"passed\\\\":true,\\\\"reasoning\\\\":\\\\"Satisfied expectation.\\\\"}"}]}}\\n'
    exit 0
    ;;
  *)
    printf '{"type":"tool_execution_start","toolCallId":"call-1","toolName":"read","args":{"path":"bench-skill/SKILL.md"}}\\n'
    printf '{"type":"tool_execution_end","toolCallId":"call-1","toolName":"read","durationMs":12,"result":{"content":[{"type":"text","text":"skill body"}]}}\\n'
    printf '{"type":"message_end","message":{"role":"assistant","provider":"bench","model":"stub-1","stopReason":"stop","usage":{"input":1200,"output":180,"cacheRead":400,"cacheWrite":0},"content":[{"type":"text","text":"Completed task cleanly using bench-skill."}]}}\\n'
    exit 0
    ;;
esac
"""
    path.write_text(script, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def measure_peak_rss_bytes(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    samples: int,
    before_each: Callable[[], None] | None = None,
) -> int | None:
    system = platform.system()
    if system == "Darwin":
        time_cmd = ["/usr/bin/time", "-l", *cmd]
    elif system == "Linux" and Path("/usr/bin/time").exists():
        time_cmd = ["/usr/bin/time", "-v", *cmd]
    else:
        return None

    readings: list[int] = []
    for _ in range(samples):
        if before_each is not None:
            before_each()
        proc = subprocess.run(
            time_cmd,
            cwd=cwd,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"RSS measurement failed ({proc.returncode}) for {cmd}: {proc.stderr[-500:]}"
            )
        if system == "Darwin":
            match = MACOS_RSS_RE.search(proc.stderr)
            if match:
                readings.append(int(match.group(1)))
        else:
            match = LINUX_RSS_RE.search(proc.stderr)
            if match:
                readings.append(int(match.group(1)) * 1024)

    return int(statistics.median(readings)) if readings else None


def measure_pair(
    py_cmd: list[str],
    rs_cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    warmup: int,
    samples: int,
    rss_samples: int,
    before_each: Callable[[], None] | None = None,
    validate_stdout: Callable[[str], None] | None = None,
) -> tuple[ImplStats, ImplStats]:
    """Warm up, then run interleaved (A/B) timed and RSS samples for fairness."""
    for cmd in (py_cmd, rs_cmd):
        for i in range(warmup):
            if before_each is not None:
                before_each()
            proc = subprocess.run(
                cmd,
                cwd=cwd,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            if proc.returncode != 0:
                raise RuntimeError(
                    f"Command failed ({proc.returncode}): {' '.join(cmd)}\n"
                    f"STDOUT:\n{proc.stdout[-800:]}\nSTDERR:\n{proc.stderr[-800:]}"
                )
            if i == 0 and validate_stdout is not None:
                validate_stdout(proc.stdout)

    py_timings: list[float] = []
    rs_timings: list[float] = []
    for sample_idx in range(samples):
        order = (
            (("py", py_cmd, py_timings), ("rs", rs_cmd, rs_timings))
            if sample_idx % 2 == 0
            else (("rs", rs_cmd, rs_timings), ("py", py_cmd, py_timings))
        )
        for _label, cmd, bucket in order:
            if before_each is not None:
                before_each()
            t0 = time.perf_counter_ns()
            proc = subprocess.run(
                cmd,
                cwd=cwd,
                env=env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
            elapsed_ms = (time.perf_counter_ns() - t0) / 1_000_000.0
            if proc.returncode != 0:
                raise RuntimeError(
                    f"Timed sample failed ({proc.returncode}): {' '.join(cmd)}"
                )
            bucket.append(elapsed_ms)

    py_rss = measure_peak_rss_bytes(
        py_cmd, cwd=cwd, env=env, samples=rss_samples, before_each=before_each
    )
    rs_rss = measure_peak_rss_bytes(
        rs_cmd, cwd=cwd, env=env, samples=rss_samples, before_each=before_each
    )

    def summarize(timings_ms: list[float], rss_bytes: int | None) -> ImplStats:
        rss_mb = (rss_bytes / (1024.0 * 1024.0)) if rss_bytes is not None else None
        return ImplStats(
            samples_ms=[round(x, 3) for x in timings_ms],
            median_ms=round(statistics.median(timings_ms), 3),
            p95_ms=round(percentile(timings_ms, 95.0), 3),
            min_ms=round(min(timings_ms), 3),
            max_ms=round(max(timings_ms), 3),
            mean_ms=round(statistics.mean(timings_ms), 3),
            peak_rss_bytes=rss_bytes,
            peak_rss_mb=round(rss_mb, 2) if rss_mb is not None else None,
        )

    return summarize(py_timings, py_rss), summarize(rs_timings, rs_rss)


def format_markdown_table(rows: list[BenchmarkRow]) -> str:
    header = (
        "| Benchmark | Python Median (ms) | Rust Median (ms) | Speedup (Median) | "
        "Python p95 (ms) | Rust p95 (ms) | Python RSS (MiB) | Rust RSS (MiB) | RSS Ratio |"
    )
    sep = "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    lines = [header, sep]
    for row in rows:
        py_rss = f"{row.python.peak_rss_mb:.1f}" if row.python.peak_rss_mb is not None else "n/a"
        rs_rss = f"{row.rust.peak_rss_mb:.1f}" if row.rust.peak_rss_mb is not None else "n/a"
        rss_ratio = f"{row.rss_ratio:.1f}x" if row.rss_ratio is not None else "n/a"
        lines.append(
            f"| {row.name} "
            f"| {row.python.median_ms:.2f} "
            f"| {row.rust.median_ms:.2f} "
            f"| **{row.speedup_median:.1f}x** "
            f"| {row.python.p95_ms:.2f} "
            f"| {row.rust.p95_ms:.2f} "
            f"| {py_rss} "
            f"| {rs_rss} "
            f"| {rss_ratio} |"
        )
    return "\n".join(lines)


def collect_machine_info(python_bin: Path, rust_bin: Path) -> dict[str, Any]:
    def capture(cmd: list[str]) -> str:
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
        return (proc.stdout or proc.stderr).strip()

    info: dict[str, Any] = {
        "os": platform.platform(),
        "machine": platform.machine(),
        "cpu_count": os.cpu_count(),
        "python_bin": str(python_bin),
        "rust_bin": str(rust_bin),
        "rust_binary_size_bytes": rust_bin.stat().st_size,
        "rust_version": capture(["rustc", "--version"]),
        "python_version": capture([str(python_bin.parent / "python"), "--version"]),
    }
    if platform.system() == "Darwin":
        info["cpu_brand"] = capture(["sysctl", "-n", "machdep.cpu.brand_string"])
        mem_bytes = capture(["sysctl", "-n", "hw.memsize"])
        if mem_bytes.isdigit():
            info["memory_gb"] = int(mem_bytes) // (1024**3)
        info["macos_version"] = capture(["sw_vers", "-productVersion"])
    return info


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Benchmark legacy Python caliper CLI vs Rust release binary."
    )
    parser.add_argument(
        "--python-bin",
        type=Path,
        default=DEFAULT_PYTHON_BIN,
        help="Path to Python caliper CLI binary.",
    )
    parser.add_argument(
        "--rust-bin",
        type=Path,
        default=DEFAULT_RUST_BIN,
        help="Path to Rust release caliper binary.",
    )
    parser.add_argument(
        "--samples",
        type=int,
        default=15,
        help="Number of timed samples per benchmark (default: 15).",
    )
    parser.add_argument(
        "--warmup",
        type=int,
        default=3,
        help="Number of warmup runs per benchmark (default: 3).",
    )
    parser.add_argument(
        "--rss-samples",
        type=int,
        default=5,
        help="Number of /usr/bin/time RSS samples per benchmark (default: 5).",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Optional file path to write JSON metrics.",
    )
    parser.add_argument(
        "--format",
        choices=("both", "markdown", "json"),
        default="both",
        help="Stdout output format (default: both).",
    )
    args = parser.parse_args()

    if not args.python_bin.exists():
        print(f"ERROR: Python caliper binary not found: {args.python_bin}", file=sys.stderr)
        return 1
    if not args.rust_bin.exists():
        print(
            f"ERROR: Rust release binary not found: {args.rust_bin} "
            "(run `cargo build --release -p caliper-cli`)",
            file=sys.stderr,
        )
        return 1

    base_env = os.environ.copy()
    base_env["CALIPER_TELEMETRY_DISABLED"] = "1"
    base_env["NO_COLOR"] = "1"
    base_env["COLUMNS"] = "120"

    with tempfile.TemporaryDirectory(prefix="caliper-bench-") as tmp_str:
        tmp = Path(tmp_str)
        xdg_cfg = tmp / "xdg-config"
        xdg_cfg.mkdir()
        base_env["XDG_CONFIG_HOME"] = str(xdg_cfg)

        # 1. Synthetic 50-task spec workspace
        spec_ws = tmp / "spec-ws"
        for skill in ("inbox-triage", "calendar-scheduler", "report-writer"):
            sdir = spec_ws / "skills" / skill
            sdir.mkdir(parents=True)
            (sdir / "SKILL.md").write_text(
                f"---\nname: {skill}\ndescription: Benchmark skill {skill}.\n---\n\n# {skill}\n",
                encoding="utf-8",
            )
        spec_50 = spec_ws / "bench-50.eval.yaml"
        spec_50.write_text(
            build_synthetic_spec_yaml(
                50,
                [
                    "./skills/inbox-triage/SKILL.md",
                    "./skills/calendar-scheduler/SKILL.md",
                    "./skills/report-writer/SKILL.md",
                ],
            ),
            encoding="utf-8",
        )

        # 2. 100 saved runs for `caliper list` (5 tasks x k=3 each)
        list_ws = tmp / "list-ws"
        list_dir = list_ws / ".caliper" / "results" / "inbox-triage"
        list_dir.mkdir(parents=True)
        base_ts = dt.datetime(2026, 1, 1, 0, 0, 0, tzinfo=dt.timezone.utc)
        for i in range(100):
            ts = base_ts + dt.timedelta(hours=i)
            payload = build_saved_run_dict(
                spec_name="inbox-triage",
                timestamp=ts,
                num_tasks=5,
                k=3,
                turns_per_attempt=6,
                variant=i % 2,
            )
            fname = ts.strftime("%Y-%m-%dT%H-%M-%SZ.json")
            (list_dir / fname).write_text(json.dumps(payload, indent=2), encoding="utf-8")

        # 3. Large saved runs for `caliper report` & `caliper compare` (20 tasks x k=10, 15 turns)
        report_ws = tmp / "report-ws"
        report_dir = report_ws / ".caliper" / "results" / "large-eval"
        report_dir.mkdir(parents=True)
        run_a_ts = dt.datetime(2026, 4, 10, 12, 0, 0, tzinfo=dt.timezone.utc)
        run_b_ts = dt.datetime(2026, 4, 10, 13, 0, 0, tzinfo=dt.timezone.utc)
        run_a_path = report_dir / run_a_ts.strftime("%Y-%m-%dT%H-%M-%SZ.json")
        run_b_path = report_dir / run_b_ts.strftime("%Y-%m-%dT%H-%M-%SZ.json")
        run_a_json = json.dumps(
            build_saved_run_dict(
                spec_name="large-eval",
                timestamp=run_a_ts,
                num_tasks=20,
                k=10,
                turns_per_attempt=15,
                variant=0,
            ),
            indent=2,
        )
        run_b_json = json.dumps(
            build_saved_run_dict(
                spec_name="large-eval",
                timestamp=run_b_ts,
                num_tasks=20,
                k=10,
                turns_per_attempt=15,
                variant=1,
            ),
            indent=2,
        )
        run_a_path.write_text(run_a_json, encoding="utf-8")
        run_b_path.write_text(run_b_json, encoding="utf-8")

        # 4. Stubbed `caliper run` orchestration workspace (10 tasks x k=5 = 50 attempts)
        run_ws = tmp / "run-ws"
        (run_ws / ".caliper" / "results").mkdir(parents=True)
        bench_skill_dir = run_ws / "skills" / "bench-skill"
        bench_skill_dir.mkdir(parents=True)
        (bench_skill_dir / "SKILL.md").write_text(
            "---\nname: bench-skill\ndescription: Instant orchestration benchmark skill.\n---\n\n# bench-skill\n",
            encoding="utf-8",
        )
        run_spec = run_ws / "bench-run.eval.yaml"
        run_spec.write_text(build_run_orchestration_spec_yaml(10), encoding="utf-8")
        fake_pi = tmp / "fake-pi"
        write_fake_pi_cli(fake_pi)
        pi_agent_dir = tmp / "pi-agent-dir"
        pi_agent_dir.mkdir()
        run_env = base_env.copy()
        run_env["PI_CLI_PATH"] = str(fake_pi)
        run_env["PI_CODING_AGENT_DIR"] = str(pi_agent_dir)

        def clean_run_results() -> None:
            target = run_ws / ".caliper" / "results" / "bench-run"
            if target.exists():
                shutil.rmtree(target)

        # Sanity-check all 6 example specs validate cleanly in both binaries first.
        example_specs = sorted((REPO_ROOT / "examples").glob("*/*.eval.yaml"))
        if not example_specs:
            raise RuntimeError("No example specs found under examples/")
        for ex in example_specs:
            for bin_path in (args.python_bin, args.rust_bin):
                proc = subprocess.run(
                    [str(bin_path), "validate", str(ex)],
                    cwd=REPO_ROOT,
                    env=base_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                if proc.returncode != 0:
                    raise RuntimeError(
                        f"Example spec validation failed for {bin_path} on {ex}:\n{proc.stderr}"
                    )

        example_spec = REPO_ROOT / "examples" / "04-prompt-regression" / "prompt-regression.eval.yaml"

        def check_list_json(out: str) -> None:
            data = json.loads(out)
            assert isinstance(data, list) and len(data) == 100, (
                f"expected 100 listed runs, got {len(data) if isinstance(data, list) else type(data)}"
            )

        def check_report_json(out: str) -> None:
            data = json.loads(out)
            assert len(data["task_results"]) == 20, "expected 20 tasks in report JSON"
            assert sum(len(t["attempts"]) for t in data["task_results"]) == 200

        def check_compare_json(out: str) -> None:
            data = json.loads(out)
            assert len(data["matched"]) == 20, "expected 20 matched tasks in compare JSON"

        def check_run_output(out: str) -> None:
            assert "100%" in out and "50/50" in out, (
                f"unexpected caliper run output:\n{out[-500:]}"
            )

        specs: list[dict[str, Any]] = [
            {
                "id": "cold_help",
                "name": "Cold CLI startup (`--help`)",
                "description": "Cold process spawn through top-level help output.",
                "argv": ["--help"],
                "cwd": REPO_ROOT,
                "env": base_env,
                "validate": None,
                "before_each": None,
            },
            {
                "id": "validate_example",
                "name": "`validate` (example spec)",
                "description": "Validate examples/04-prompt-regression/prompt-regression.eval.yaml (4 tasks).",
                "argv": ["validate", str(example_spec)],
                "cwd": REPO_ROOT,
                "env": base_env,
                "validate": None,
                "before_each": None,
            },
            {
                "id": "validate_50_tasks",
                "name": "`validate` (50-task spec)",
                "description": "Validate synthetic 50-task spec with 3 skills and sandbox rules.",
                "argv": ["validate", str(spec_50)],
                "cwd": spec_ws,
                "env": base_env,
                "validate": None,
                "before_each": None,
            },
            {
                "id": "list_100_runs_json",
                "name": "`list --format json` (100 runs)",
                "description": "List 100 saved 5-task k=3 runs as JSON.",
                "argv": ["list", "inbox-triage", "--format", "json"],
                "cwd": list_ws,
                "env": base_env,
                "validate": check_list_json,
                "before_each": None,
            },
            {
                "id": "report_large_json",
                "name": "`report --format json` (200 attempts)",
                "description": "Parse and re-serialize a 20-task x k=10 run (15-turn transcripts).",
                "argv": ["report", "large-eval", "--format", "json"],
                "cwd": report_ws,
                "env": base_env,
                "validate": check_report_json,
                "before_each": None,
            },
            {
                "id": "report_large_table",
                "name": "`report` table (200 attempts)",
                "description": "Parse and render terminal report tables for a 20-task x k=10 run.",
                "argv": ["report", "large-eval"],
                "cwd": report_ws,
                "env": base_env,
                "validate": None,
                "before_each": None,
            },
            {
                "id": "compare_large_json",
                "name": "`compare --format json` (2x200 attempts)",
                "description": "Diff two 20-task x k=10 runs and emit JSON.",
                "argv": ["compare", str(run_a_path), str(run_b_path), "--format", "json"],
                "cwd": report_ws,
                "env": base_env,
                "validate": check_compare_json,
                "before_each": None,
            },
            {
                "id": "compare_large_table",
                "name": "`compare` table (2x200 attempts)",
                "description": "Diff two 20-task x k=10 runs and render terminal tables.",
                "argv": ["compare", str(run_a_path), str(run_b_path)],
                "cwd": report_ws,
                "env": base_env,
                "validate": None,
                "before_each": None,
            },
            {
                "id": "run_orchestration_50",
                "name": "`run` orchestration (10x5, 8 workers)",
                "description": (
                    "Full `caliper run` (10 tasks x k=5 = 50 attempts + 50 judge calls, "
                    "--workers 8, --no-user-customizations) against instant stubbed `pi` CLI."
                ),
                "argv": [
                    "run",
                    str(run_spec),
                    "--k",
                    "5",
                    "--workers",
                    "8",
                    "--model",
                    "pi",
                    "--no-user-customizations",
                ],
                "cwd": run_ws,
                "env": run_env,
                "validate": check_run_output,
                "before_each": clean_run_results,
            },
        ]

        rows: list[BenchmarkRow] = []
        for idx, item in enumerate(specs, start=1):
            print(
                f"[{idx}/{len(specs)}] Benchmarking {item['name']}...",
                file=sys.stderr,
                flush=True,
            )
            py_stats, rs_stats = measure_pair(
                [str(args.python_bin), *item["argv"]],
                [str(args.rust_bin), *item["argv"]],
                cwd=item["cwd"],
                env=item["env"],
                warmup=args.warmup,
                samples=args.samples,
                rss_samples=args.rss_samples,
                before_each=item["before_each"],
                validate_stdout=item["validate"],
            )
            speedup_median = round(py_stats.median_ms / rs_stats.median_ms, 2)
            speedup_p95 = round(py_stats.p95_ms / rs_stats.p95_ms, 2)
            rss_ratio = (
                round(py_stats.peak_rss_mb / rs_stats.peak_rss_mb, 2)
                if py_stats.peak_rss_mb and rs_stats.peak_rss_mb
                else None
            )
            rows.append(
                BenchmarkRow(
                    id=item["id"],
                    name=item["name"],
                    description=item["description"],
                    command_template="caliper " + " ".join(item["argv"]),
                    python=py_stats,
                    rust=rs_stats,
                    speedup_median=speedup_median,
                    speedup_p95=speedup_p95,
                    rss_ratio=rss_ratio,
                )
            )

        payload_out = {
            "generated_at_utc": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "config": {
                "warmup": args.warmup,
                "samples": args.samples,
                "rss_samples": args.rss_samples,
                "large_run_json_bytes": len(run_a_json.encode("utf-8")),
                "example_specs_verified": len(example_specs),
            },
            "machine": collect_machine_info(args.python_bin, args.rust_bin),
            "benchmarks": [asdict(r) for r in rows],
        }

        if args.json_out is not None:
            args.json_out.parent.mkdir(parents=True, exist_ok=True)
            args.json_out.write_text(json.dumps(payload_out, indent=2) + "\n", encoding="utf-8")

        md = format_markdown_table(rows)
        if args.format == "markdown":
            print(md)
        elif args.format == "json":
            print(json.dumps(payload_out, indent=2))
        else:
            print(md)
            print("\n--- JSON METRICS ---")
            print(json.dumps(payload_out, indent=2))

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
