# Contributing to Caliper

## Finding something to work on

Work is tracked in [GitHub issues](https://github.com/edonadei/caliper/issues).
Two labels are good starting points:

- `good first issue`: small, well-scoped, and a good way to learn the codebase.
- `ready-for-agent`: specified well enough that a coding agent (Claude Code,
  Codex, …) can implement it from the issue body alone.

Issues labelled `question` are still being designed. Comment on them before you
start writing code.

## Setup

Caliper is a 5-crate Rust workspace (`caliper-core`, `caliper-domain`,
`caliper-runtime`, `caliper-harness`, `caliper-cli`) distributed as prebuilt
wheels on PyPI (`caliper-eval`) via `maturin`
([ADR 0051](../docs/adr/0051-rust-implementation-and-maturin-distribution.md)).

Install [rustup](https://rustup.rs/). Running any `cargo` command inside this
repo automatically installs the pinned toolchain from `rust-toolchain.toml`
(**`1.100.1`** with `rustfmt`, `clippy`, and `llvm-tools-preview`):

```bash
cargo build --release -p caliper-cli
./target/release/caliper --version
```

`Cargo.lock` is committed. Don't commit unrelated churn in it. To test building
the Python wheel locally:

```bash
uvx maturin build --release
```

## Agent skills (recommended)

This repo is built to be worked with [Matt Pocock's engineering
skills](https://github.com/mattpocock/skills). Install them with:

```bash
npx skills@latest add mattpocock/skills
```

The pack changes often. Treat its own docs as the source of truth for the
current set and how to update it. Here is the rough lifecycle it encourages:
grill the plan, record the terms and decisions it produces, build test-first
(`/tdd`), and run `/code-review` before you open a PR.

The pack reads and writes `docs/CONTEXT.md` and `docs/adr/` (see
[Decision docs](#decision-docs)), so agents pick up domain context and design
rationale instead of rediscovering it each session. Repo-specific agent
instructions live in `AGENTS.md`.

## Decision docs

- `docs/CONTEXT.md` is the glossary, the domain's shared language. It holds
  terms only: no implementation details or specs.
- `docs/adr/` holds Architecture Decision Records. Add one for a decision that
  is hard to reverse, not obvious, and a real trade-off. Number it after the
  highest existing record.

Both ship with the repo, so link them from code comments and docs (for example
`see docs/adr/0001-attempt-outcome-taxonomy.md`) instead of re-explaining the
decision inline. A comment block or doc-comment block in `crates/*/src/` is five
lines at most, a `TODO` cites its issue (`// TODO(#123): ...`), every
`#[allow(...)]` or `#[expect(...)]` gives `reason = "..."`, silencing `warnings`
is forbidden, and `caliper-core`/`caliper-domain` forbid `unsafe`.
`crates/caliper-cli/tests/comment_policy.rs` checks all five.

## Updating docs after API changes

Some changes have to be documented in several places:

- a `caliper` CLI flag is added, removed, or renamed (most often on `caliper run`)
- the `.eval.yaml` spec format changes
- the judge's behavior changes (how `expect:` or `assert:` are evaluated)
- the results JSON schema changes (`RunMeta`, `AttemptRecord`, …)

For those, update every one of these files that covers the change:

1. `README.md`: CLI reference, exit codes, and the related prose
2. `docs/spec-reference.md`: the full `.eval.yaml` format and judging rules
3. `docs/backends.md`: backend setup, `--model` syntax, and MCP support by backend
4. `docs/results.md`: scoring, `caliper compare`, and the results JSON schema
5. `skills/evaluate-skill/REFERENCE.md`
6. `skills/grill-skill/REFERENCE.md`
7. `skills/hillclimb-skill/`: the commands its `REFERENCE.md` and `SKILL.md` run,
   and the results and `compare` JSON that `climb.py` reads
8. `docs/feature-map.md`: a row per command, flag and backend, naming the test
   that proves it

## Formatting and linting

Caliper uses the pinned Rust toolchain (**`1.100.1`**) in `rust-toolchain.toml`
as the single authority for formatting (`rustfmt`) and linting (`clippy`).
Keep the version pin in lockstep across:

- `rust-toolchain.toml` (`channel = "1.100.1"`)
- `.github/CONTRIBUTING.md` (this file)
- `AGENTS.md`

`crates/caliper-cli/tests/architecture_and_doc_sync.rs` checks that all three
stay in sync.

### Commands

```bash
cargo fmt --all                                        # reformat in place
cargo fmt --all -- --check                             # check only (what CI runs)
cargo clippy --workspace --all-targets -- -D warnings  # zero-warning lint
```

For the small standalone helper scripts (`skills/hillclimb-skill/climb.py`,
`scripts/*.py`, `docs/render_readme_hero.py`, `docs/render_social_preview.py`,
`tests/fixtures/`), CI also runs `ruff==0.15.20`:

```bash
uvx ruff@0.15.20 format --check scripts docs/render_readme_hero.py docs/render_social_preview.py skills/hillclimb-skill/climb.py tests/fixtures
uvx ruff@0.15.20 check scripts docs/render_readme_hero.py docs/render_social_preview.py skills/hillclimb-skill/climb.py tests/fixtures
```

### Pre-commit hook

Install the hook once so formatting and lint checks run on every commit:

```bash
pre-commit install
```

### Don't hand-format unrelated lines

`rustfmt` is the **single source of truth** for style. Don't reformat lines
outside your change by hand, because manual reflow inflates diffs.

## Tests

```bash
cargo test --workspace
```

The suite needs no network, no agent CLIs, and no credentials. Every backend is
faked at the subprocess boundary.

### Coverage floor

The pure domain crates (`caliper-core` and `caliper-domain`) do no I/O, so unit
and property tests can reach every module. Each file in `[tool.caliper.coverage]`
in `pyproject.toml` is held to the per-file floor on its own (no big file can
hide an untested small one):

```bash
python3 scripts/coverage_floor.py --run
```

### Formal verification (Kani)

Critical invariants in `caliper-core` and `caliper-domain` (scoring bounds,
token accounting, interval merging, attempt verdict precedence, comparison
antisymmetry, and hillclimb held-out non-interference) are exhaustively verified
with [Kani](https://model-checking.github.io/kani/) (`docs/formal-verification.md`):

```bash
cargo kani -p caliper-core --output-format=terse -j
cargo kani -p caliper-domain --output-format=terse -j
```

### README SVG views

Sample terminal outputs under `docs/assets/` are rendered directly from the real
Rust reporter:

```bash
cargo run --quiet --example render_readme_samples
python3 docs/render_readme_hero.py
cargo test -p caliper-cli --test readme_renders
```

### Backend smoke evals

`tests/*-smoke.eval.yaml` are end-to-end evals against real agent CLIs
(`claude-code`, `codex`, `hermes`, `pi`, `antigravity`, `opencode`, and the MCP
and history variants). They call paid models, so CI doesn't run them. When you
change a harness, run the matching one yourself with that backend installed and
logged in:

```bash
./target/release/caliper run tests/claude-code-smoke.eval.yaml --model claude-code:claude-haiku-4-5-20251001 --k 1
```

The comment at the top of each file shows how to run it. Offline fixture
lifecycles are verified automatically by `crates/caliper-cli/tests/smoke_fixtures.rs`.

## CI

`.github/workflows/lint.yml` runs on every pull request and every push to `main`:

| Job | What it runs |
| --- | --- |
| `lint` | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `ruff` on helper Python scripts |
| `test` | `cargo test --workspace` with LLVM instrumentation and `scripts/coverage_floor.py --run` on Linux |
| `formal-verification` | `cargo kani` proofs on `caliper-core` and `caliper-domain` |
| `platform-test (macos-latest)` | `cargo test --workspace` on macOS |
| `platform-test (windows-latest)` | `cargo test --workspace` on Windows |

`.github/workflows/views.yml` runs on pull requests touching the reporter,
comparison logic, SVG exporter, or `docs/assets/`. Its `views` job checks
`cargo test -p caliper-cli --test readme_renders` and posts before/after images
in the job summary.

## Pull requests

- Keep each PR to one issue, and link that issue in the body (`Closes #123`).
- Write the title as a plain sentence in the imperative mood, in sentence case,
  saying what changes for the user. Don't use a `feat:` or `fix:` prefix.
- Explain in the body why the change is needed and how you verified it.

Before opening a PR, run:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 scripts/coverage_floor.py --run
./target/release/caliper validate skills/evaluate-skill/evaluate-skill.eval.yaml
```

## Releases

Maintainers cut releases:

1. Bump `version` in both `Cargo.toml` (`[workspace.package]`) and
   `pyproject.toml` (`[project]`), and refresh `Cargo.lock` (`cargo check`), in
   a PR named "Bump version to vX.Y.Z".
2. After it merges, publish a GitHub release tagged `vX.Y.Z`.
   `.github/workflows/publish.yml` compiles each platform binary once via
   `maturin` and publishes across all configured channels ([ADR 0052](../docs/adr/0052-multi-channel-binary-distribution-from-maturin-wheels.md)):
   - **GitHub Releases**: `.tar.gz`/`.zip` archives, `SHA256SUMS.txt`,
     `install.sh`/`install.ps1`, and Sigstore provenance attestations.
   - **PyPI (`caliper-eval`)**: prebuilt wheels + `sdist` via OIDC.
   - **Homebrew tap (`edonadei/tap/caliper`)**: automated `Formula/caliper.rb`
     push to `edonadei/homebrew-tap` (requires `HOMEBREW_TAP_TOKEN`).
   - **npm (`caliper-eval` + `@edonadei/caliper-*`)**: `optionalDependencies`
     packages via npm OIDC Trusted Publishing (enabled when `vars.NPM_OIDC_READY`
     is `true`).

You can dry-run the entire build, wheel extraction, Homebrew formula check, and
npm launcher smoke test without publishing via `workflow_dispatch` on
`.github/workflows/publish.yml`.
