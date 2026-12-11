# Rust implementation and maturin binary distribution

Caliper's original Python implementation (`v0.26.0`, archived at branch
`legacy/python-v0.26.0`) paid ~250–350 ms of interpreter import startup on every
command and relied on runtime AST tests to police internal module boundaries.
We replace the Python implementation with a 5-crate Rust workspace while keeping
the exact CLI surface, `.eval.yaml` spec format, results JSON schema, terminal
rendering, and PyPI package name (`caliper-eval`).

## Architecture

The five crates enforce [ADR 0044](0044-module-boundaries-are-enforced-on-a-flat-package.md)
at compile time through the Cargo dependency DAG:

```text
caliper-core  (schemas, backend registry, config, tool-time, shared types; #![forbid(unsafe_code)])
     ▲
caliper-domain (activation, attempt assembly, compare, refusal, retry, sandbox, state machines; #![forbid(unsafe_code)])
     ▲
caliper-runtime (runstore, cancel, workdir, git skillfetch, skills/ablation/snapshot, chatgpt OAuth)
     ▲
caliper-harness (get_harness seam, private backends/*, runner, judge, mcp, history, user_layer)
     ▲
caliper-cli     (clap commands, terminal reporter, SVG sample renderer, telemetry, `caliper` binary)
```

Every backend (`claude-code`, `codex`, `hermes`, `pi`, `opencode`,
`antigravity`) stays private inside `caliper-harness::backends` behind
`get_harness`. Pure crates (`caliper-core` and `caliper-domain`) are additionally
checked by Kani bounded model-checking proofs (`docs/formal-verification.md`)
and a per-file LLVM coverage floor (`scripts/coverage_floor.py`).

> **Extended by [ADR 0052](0052-multi-channel-binary-distribution-from-maturin-wheels.md):**
> the binaries built inside those `maturin` wheels are now also repackaged into
> GitHub Release archives (`install.sh`/`install.ps1`), a Homebrew tap Formula
> (`edonadei/tap/caliper`), and npm `optionalDependencies` packages
> (`caliper-eval`).

## Distribution

We package the compiled `caliper` binary as prebuilt wheels on PyPI via
`maturin` (`bindings = "bin"` in `pyproject.toml`, built in
`.github/workflows/publish.yml` for Linux x86_64/aarch64, macOS arm64/x86_64,
and Windows x64). Existing `pipx install caliper-eval`, `pip install
caliper-eval`, `uv tool install caliper-eval`, and `uvx --from caliper-eval
caliper` workflows continue to work with zero Python runtime dependencies
(because the distribution is `caliper-eval` while the binary is `caliper`,
`uvx` needs `--from caliper-eval`).

Task `assert:` scripts continue to execute via the user's `python3` interpreter
in the attempt workdir, and `skills/hillclimb-skill/climb.py` remains a
stdlib-only Python script bundled with its skill folder.

## Considered options

- **Keep Python alongside Rust in the same repo.** Rejected: maintaining two
  implementations doubles review cost and lets schemas drift. The final Python
  release remains tagged (`v0.26.0`) and branched (`legacy/python-v0.26.0`).
- **Publish only on crates.io / GitHub Releases and drop PyPI.** Rejected: every
  existing doc, skill (`evaluate-skill`, `grill-skill`, `hillclimb-skill`), and
  user installs `caliper-eval` from PyPI via `pipx`, `uv tool`, or `pip`.
- **Add PyO3 Python API bindings immediately.** Deferred: `caliper` previously
  shipped no public Python module API (`caliper/__init__.py` was empty). Because
  the workspace separates library crates from `caliper-cli`, a future
  `caliper-py` crate can wrap them cleanly without restructuring.

## Consequences

- Startup and offline CLI operations (`--version`, `validate`, `list`, `report`,
  `compare`) run 14×–88× faster with a single ~7.4 MiB static-feel binary
  (`docs/benchmarks.md`).
- Module boundaries, comment/suppression policies, statecharts, doc-sync,
  per-file domain coverage, Kani formal proofs, and visual PR diffs (`views.yml`)
  all remain enforced in CI on Linux, macOS, and Windows.
- Contributors need a Rust toolchain (auto-selected via `rust-toolchain.toml`);
  end users installing from PyPI wheels need no compiler.
