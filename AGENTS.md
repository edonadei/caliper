# Caliper — agent instructions

> Contributor setup, formatting, linting, coverage, and formal verification
> details live in **`.github/CONTRIBUTING.md`** — GitHub's conventional
> location, not the repo root. Read it there.

## Updating docs after API changes

When any of the following change, update every location below that covers it before marking the task done:

- A `caliper` CLI flag is added, removed, or renamed (most often on `caliper run`)
- The `.eval.yaml` spec format changes (new fields, removed fields, renamed keys)
- The judge behavior changes (how `expect:` or `assert:` are evaluated)
- The results JSON schema changes (`RunMeta`, `AttemptRecord`, etc.)

**Locations to update:**

1. `README.md` — CLI reference table, exit codes, and any relevant prose sections
2. `docs/spec-reference.md` — the full `.eval.yaml` format and judging rules
3. `docs/backends.md` — backend setup, `--model` syntax, MCP support by backend
4. `docs/results.md` — scoring, `caliper compare`, and the results JSON schema
5. `skills/evaluate-skill/REFERENCE.md` — the source skill reference
6. `skills/grill-skill/REFERENCE.md` — the grill-skill reference
7. `skills/hillclimb-skill/` — the commands its `REFERENCE.md` and `SKILL.md`
   run, and the results and `compare` JSON that `climb.py` reads
8. `docs/feature-map.md` — a row per command, flag and backend, naming the
   Rust test that proves it

`crates/caliper-cli/tests/architecture_and_doc_sync.rs` locks CLI subcommands,
`caliper run` flags (and that skill docs pass only real flags to any command),
the feature map's rows and the tests they name, exit codes, registered backends,
`.eval.yaml` keys, `Outcome` values, `RunResults` schema fields, toolchain pin,
and the 5-crate Cargo dependency DAG (ADR 0044); keep surrounding prose and
judging rules aligned when behavior changes. Run:

```bash
cargo test -p caliper-cli --test architecture_and_doc_sync --test comment_policy --test state_machines
```

## Formatting, linting, and verification

The pinned Rust toolchain in `rust-toolchain.toml` (**`1.100.1`**) provides the
single formatting and linting authority (`rustfmt` + `clippy`). Run:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Leave lines outside your change as they are: `rustfmt` is the only style
authority, and manual reflow inflates diffs. When changing `caliper-core` or
`caliper-domain`, also re-verify the Kani formal proofs (`cargo kani -p
caliper-core --output-format=terse -j` and `cargo kani -p caliper-domain
--output-format=terse -j`) and the per-module coverage floor (`python3
scripts/coverage_floor.py --run`).

For the small helper Python scripts (`skills/hillclimb-skill/climb.py`,
`scripts/*.py`, `docs/render_readme_hero.py`, `docs/render_social_preview.py`,
`tests/fixtures/`), `ruff` stays pinned at `ruff==0.15.20`.

## Decision docs

This repo keeps its domain model and design decisions **in version control**:

- `docs/CONTEXT.md` — the glossary / ubiquitous language. A glossary only: no
  implementation details, no specs, no scratch notes. This is where the
  grill-with-docs and domain-modeling skills read and write terms. In this repo
  it lives at `docs/CONTEXT.md`, **not** the repo root — look there.
- `docs/adr/` — Architecture Decision Records (`0001-*.md`, …), one short entry
  per hard-to-reverse, non-obvious, real-trade-off decision.

Both ship with the repo, so **link them freely** from code comments,
docstrings, and docs — e.g. `see docs/CONTEXT.md → Regression` or
`docs/adr/0001-attempt-outcome-taxonomy.md`.

## Comments and lint suppressions

A comment in `crates/*/src/` says what the code cannot: why, a quirk and its
reproducer test, or a link to the record holding the reasoning. Aim for three
lines; five is the ceiling, for doc comments (`///` / `//!`) too. A `TODO` cites
its issue (`// TODO(#123): ...`), every `#[allow(...)]` or `#[expect(...)]`
includes `reason = "..."`, silencing `warnings` is forbidden, and
`caliper-core`/`caliper-domain` carry `#![forbid(unsafe_code)]`.
`crates/caliper-cli/tests/comment_policy.rs` enforces all of these.
