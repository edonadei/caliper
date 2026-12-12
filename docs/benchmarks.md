# Benchmarks

This report compares the release Rust `caliper` binary against the
original Python `caliper` CLI (v0.26.0, archived at `legacy/python-v0.26.0`) on
identical workloads, and records Criterion microbenchmarks for Caliper's core
hot paths.

## Test environment

| Component | Details |
| --- | --- |
| Machine | Apple M1 Pro (8 cores, `arm64`), 16 GB RAM |
| OS | macOS 26.5.1 (`Build 25F80`) |
| Rust toolchain | `rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1` |
| Rust build profile | `--release` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`) |
| Rust binary size | 7.44 MiB (`7,798,464` bytes) |
| Python runtime | Python 3.12.11 (legacy Python Caliper v0.26.0) |

## Methodology

### CLI comparison harness (`benches/compare_python_vs_rust.py`)

- **Isolation:** Every invocation sets `CALIPER_TELEMETRY_DISABLED=1` (needed
  for legacy Python `v0.26.0`, which had opt-out telemetry; Rust telemetry is
  off by default per [ADR 0053](adr/0053-usage-telemetry-is-opt-in.md)),
  `NO_COLOR=1`, `COLUMNS=120`, and an isolated `XDG_CONFIG_HOME` inside a fresh
  temporary workspace so neither binary reads host preferences or emits
  telemetry.
- **Identical datasets:** Both binaries operate on the exact same generated
  files (100 saved 5-task `k=3` runs for `list`; two 1.24 MB, 20-task `k=10`
  runs with 15-turn transcripts per attempt for `report` and `compare`; a
  synthetic 50-task spec and `examples/04-prompt-regression/prompt-regression.eval.yaml`
  for `validate`). Before timing, all 6 specs under `examples/` are validated
  with both binaries and JSON outputs are checked for structural parity.
- **Interleaved latency sampling:** Each benchmark runs 3 warmup invocations
  per binary followed by `N = 15` timed samples using `time.perf_counter_ns()`,
  alternating execution order (`Python -> Rust`, `Rust -> Python`) across
  samples so transient OS scheduling noise affects both binaries symmetrically.
  `p95` uses linear interpolation (`rank = 0.95 * (N - 1)`).
- **Peak RSS measurement:** Measured separately across 5 invocations per binary
  via `/usr/bin/time -l` on macOS (`maximum resident set size` in bytes,
  reported in MiB as `bytes / 1024²`) so wrapper fork overhead never inflates
  single-digit-millisecond Rust latencies.
- **`caliper run` orchestration benchmark:** Executes 10 tasks × `k=5` (50
  attempts plus 50 direct-verdict judge calls = 100 child processes) with
  `--workers 8 --no-user-customizations`. Because `claude-code` does not define
  a `*_CLI_PATH` environment override in either implementation (and prepends
  `/opt/homebrew/bin` on macOS), the harness uses `--model pi` with
  `PI_CLI_PATH` pointing to an instant POSIX `/bin/sh` stub and an isolated
  `PI_CODING_AGENT_DIR`. Both Python and Rust execute identical workdir
  creation, skill installation, parallel subprocess streaming, activation
  detection, sandbox checking, judge verdict parsing, JSON persistence, and
  terminal table rendering with zero network or keychain access.

### Criterion microbenchmarks (`crates/caliper-cli/benches/core_benchmarks.rs`)

Executed in release-optimized `bench` profile with:

```bash
cargo bench -p caliper-cli --bench core_benchmarks -- --warm-up-time 1 --measurement-time 2 --sample-size 50
```

## CLI comparison: Python vs Rust

| Benchmark | Python Median (ms) | Rust Median (ms) | Speedup (Median) | Python p95 (ms) | Rust p95 (ms) | Python RSS (MiB) | Rust RSS (MiB) | RSS Ratio |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Cold CLI startup (`--help`) | 223.67 | 7.18 | **31.2x** | 233.24 | 23.12 | 50.6 | 9.3 | 5.5x |
| `validate` (example spec) | 212.09 | 8.46 | **25.1x** | 242.80 | 9.69 | 48.3 | 11.2 | 4.3x |
| `validate` (50-task spec) | 210.65 | 9.06 | **23.2x** | 237.44 | 9.65 | 48.5 | 12.2 | 4.0x |
| `list --format json` (100 runs) | 410.64 | 23.53 | **17.4x** | 1041.92 | 66.77 | 51.1 | 10.8 | 4.7x |
| `report --format json` (200 attempts) | 1695.92 | 19.10 | **88.8x** | 2210.77 | 26.77 | 167.4 | 18.8 | 8.9x |
| `report` table (200 attempts) | 243.57 | 10.19 | **23.9x** | 248.53 | 10.50 | 58.7 | 14.0 | 4.2x |
| `compare --format json` (2×200 attempts) | 219.63 | 11.11 | **19.8x** | 221.92 | 11.32 | 61.3 | 15.3 | 4.0x |
| `compare` table (2×200 attempts) | 213.52 | 11.30 | **18.9x** | 242.91 | 11.62 | 61.4 | 15.5 | 4.0x |
| `run` orchestration (10×5, 8 workers) | 1495.49 | 608.43 | **2.5x** | 1783.53 | 699.15 | 50.9 | 27.4 | 1.9x |

### Min / max spread (15 interleaved samples)

| Benchmark | Python Min–Max (ms) | Rust Min–Max (ms) |
| --- | ---: | ---: |
| Cold CLI startup (`--help`) | 214.46 – 238.47 | 6.73 – 40.70 |
| `validate` (example spec) | 195.66 – 292.18 | 7.35 – 11.51 |
| `validate` (50-task spec) | 205.38 – 251.00 | 8.29 – 9.91 |
| `list --format json` (100 runs) | 231.79 – 1199.95 | 16.77 – 78.31 |
| `report --format json` (200 attempts) | 1254.45 – 2555.49 | 15.09 – 29.02 |
| `report` table (200 attempts) | 238.12 – 253.99 | 9.82 – 10.65 |
| `compare --format json` (2×200 attempts) | 216.77 – 222.69 | 10.64 – 11.40 |
| `compare` table (2×200 attempts) | 209.92 – 254.91 | 11.00 – 11.76 |
| `run` orchestration (10×5, 8 workers) | 1098.76 – 1989.30 | 569.69 – 746.80 |

### Analysis

- **Cold startup and validation (23x–31x faster, 4.0x–5.5x less RAM):** Python
  pays ~195–225 ms and ~48–51 MiB RSS on every command to initialize the
  interpreter, Typer, Pydantic, PyYAML, and Rich. The compiled Rust binary
  completes `--help` in 7.2 ms (9.3 MiB RSS) and validates a 50-task spec in
  9.1 ms (12.2 MiB RSS).
- **Large JSON reports (88.8x faster, 8.9x less RAM):** On a 1.24 MB saved run
  (20 tasks × 10 attempts × 15 transcript turns), Python's `caliper report --format json`
  materializes the entire Pydantic tree via `model_dump(mode="json")` and passes
  it through `rich.console.Console.print_json()`, allocating 167.4 MiB RSS and
  taking ~1.7 s. Rust deserializes with `serde_json` and writes pretty-printed
  JSON directly in 19.1 ms (18.8 MiB RSS).
- **Bulk history listing and run comparison (17x–20x faster, ~4x–4.7x less RAM):**
  Scanning 100 saved runs drops from 410.6 ms to 23.5 ms, and diffing two
  200-attempt runs drops from ~214–220 ms to ~11 ms in both JSON and table modes.
- **Parallel orchestration (`caliper run`, 2.5x faster, 1.9x less RAM):** Even
  when wall-clock time is dominated by OS `fork`/`exec` of 100 `/bin/sh` child
  processes and temporary directory setup/teardown across 8 workers, Rust cuts
  total wall time from 1.50 s to 0.61 s and nearly halves peak RSS (50.9 MiB →
  27.4 MiB).

## Criterion microbenchmarks (Rust core hot paths)

| Benchmark | Workload | Median (95% CI) | Throughput |
| --- | --- | ---: | ---: |
| `spec_parsing/parse_spec_str_50_tasks` | Parse & validate 50-task YAML string in memory | `1.49 ms` (`[1.47, 1.51] ms`) | `12.84 MiB/s` |
| `spec_parsing/load_spec_50_tasks` | Read from disk + parse + resolve 3 local skills | `1.26 ms` (`[1.25, 1.27] ms`) | `15.18 MiB/s` |
| `results_serde/deserialize_run_results/20x10_15turns` | Deserialize 1.24 MB `RunResults` JSON (200 attempts) | `1.64 ms` (`[1.63, 1.65] ms`) | `737.93 MiB/s` |
| `results_serde/serialize_run_results_pretty/20x10_15turns` | Pretty-serialize 200-attempt `RunResults` | `1.29 ms` (`[1.28, 1.32] ms`) | `933.52 MiB/s` |
| `results_serde/serialize_run_results_compact/20x10_15turns` | Compact-serialize 200-attempt `RunResults` | `671.8 µs` (`[667.6, 677.7] µs`) | `1.76 GiB/s` |
| `diff_runs_20x10` | `diff_runs` across two 200-attempt `RunResults` | `16.37 µs` (`[15.84, 17.30] µs`) | — |
| `transcript_scanners/activation_detector_detect_120_turns` | `ActivationDetector::detect` with user + plugin paths (120 turns) | `2.43 ms` (`[2.35, 2.53] ms`) | `49.40 Kelem/s` |
| `transcript_scanners/spec_sandbox_violations_120_turns` | `SpecSandbox::violations` with 4 regex + auto rules (120 turns) | `163.3 µs` (`[161.6, 165.2] µs`) | `734.97 Kelem/s` |
| `merge_intervals_100` | `merge_intervals` on 100 unsorted overlapping intervals | `1.74 µs` (`[1.73, 1.75] µs`) | — |
| `reporter_rendering/format_results_20x10_table` | Render summary + activation tables (200 attempts) | `708.3 µs` (`[691.8, 746.2] µs`) | — |
| `reporter_rendering/format_results_20x10_verbose` | Render verbose report with judge reasoning (200 attempts) | `1.10 ms` (`[1.10, 1.10] ms`) | — |
| `reporter_rendering/format_comparison_20x10_table` | Render side-by-side comparison tables (2×200 attempts) | `167.5 µs` (`[167.3, 167.7] µs`) | — |

## Reproducing these benchmarks

1. Build the release Rust binary:

   ```bash
   cargo build --release -p caliper-cli
   ```

2. Run the Python-vs-Rust CLI benchmark harness (point `--python-bin` at your
   Python `caliper` executable if installed elsewhere):

   ```bash
   python3 benches/compare_python_vs_rust.py \
     --python-bin /path/to/legacy-python-caliper \
     --rust-bin target/release/caliper \
     --samples 15 \
     --warmup 3 \
     --rss-samples 5
   ```

   Pass `--json-out benchmarks.json` to save raw per-sample timings, RSS bytes,
   and machine metadata alongside the Markdown table.

3. Run the Criterion microbenchmark suite:

   ```bash
   cargo bench -p caliper-cli --bench core_benchmarks
   ```

   For a fast local sweep matching the timings above:

   ```bash
   cargo bench -p caliper-cli --bench core_benchmarks -- \
     --warm-up-time 1 --measurement-time 2 --sample-size 50
   ```
