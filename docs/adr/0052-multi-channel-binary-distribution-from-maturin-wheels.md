# Multi-channel binary distribution from maturin wheels

[ADR 0051](0051-rust-implementation-and-maturin-distribution.md) moved Caliper
to a standalone Rust binary packaged on PyPI via `maturin`, keeping existing
`pipx`/`uv tool` installs working. However, Caliper's primary Quick Start
starts in Node (`npx skills@latest add edonadei/caliper`) and none of its six
supported agent CLIs install via `pipx`, creating avoidable onboarding friction
for macOS, Linux, Windows, and agent-driven installs.

We extend `.github/workflows/publish.yml` to build each platform binary **once**
through `maturin` and distribute that exact artifact across four channels:

1. **GitHub Releases** — `.tar.gz` / `.zip` archives, `SHA256SUMS.txt`,
   Sigstore build provenance attestations (`actions/attest-build-provenance`),
   and standalone `install.sh` / `install.ps1` scripts. This also serves as the
   upstream archive source for `mise`, `aqua`, Nix, AUR, and future community
   packages.
2. **PyPI (`caliper-eval`)** — existing `maturin` wheels + `sdist` via PyPI
   OIDC Trusted Publishing (`skip-existing: true` for safe retries).
3. **Homebrew Tap (`edonadei/homebrew-tap`)** — automated `Formula/caliper.rb`
   updated after GitHub Release assets upload. We ship a **Formula** (not a
   Cask) because Homebrew Formulae avoid `com.apple.quarantine` and preserve
   ad-hoc code signatures on Apple Silicon without requiring a paid Apple
   Developer ID certificate.
4. **npm (`caliper-eval` + `@edonadei/caliper-<platform>`)** — thin zero-dep
   Node launcher (`bin/caliper.js`) plus per-platform `optionalDependencies`
   packages declaring `os`, `cpu`, and (on Linux) `libc: ["glibc"]`. Zero
   `postinstall` scripts, published via **npm OIDC Trusted Publishing** with
   `--provenance` (gated by `vars.NPM_OIDC_READY == 'true'` until one-time
   bootstrap completes).

## Why extract from maturin wheels

- **Single compile per target:** `scripts/package_release.py` extracts
  `caliper_eval-*.data/scripts/caliper[.exe]` directly from each built `.whl`,
  avoiding duplicate Cargo builds and ensuring every channel ships byte-identical
  binaries.
- **Portable Linux glibc everywhere:** `maturin-action` builds Linux wheels
  inside `manylinux2014` containers (`GLIBC_2.16` / `GLIBC_2.17`), so extracting
  from them prevents the `GLIBC_2.39+` crashes that raw `cargo build` on
  `ubuntu-latest` produces on older Linux distributions and containers.
- **Cross-compiled macOS Intel:** `x86_64-apple-darwin` is cross-compiled on
  `macos-latest` (`arm64`), eliminating reliance on retiring `macos-15-intel`
  runners while verifying `lipo`, `otool -L`, and `codesign -v` in CI.

## Considered options

- **`cargo-dist` alongside `maturin`.** Rejected: `cargo-dist` does not
  natively build PyPI wheels (requiring duplicate compilation or a forked
  workflow), its stock npm installer uses `postinstall` (which breaks under
  `pnpm`, `Bun`, `--ignore-scripts`, and corporate mirrors) and static
  `NPM_TOKEN` secrets instead of npm OIDC, and its release trigger suppresses
  downstream `on: release: [published]` workflows.
- **npm `postinstall` binary downloader.** Rejected: blocked by default in
  modern package managers (`pnpm`, `Bun`, `--ignore-scripts`) and air-gapped
  registries.
- **Publishing to `crates.io`.** Deferred: both `caliper` and `caliper-cli` are
  already owned on crates.io by unrelated projects, publishing requires
  versioning and maintaining all 5 workspace crates in DAG order, and `crates.io`
  accounts for a negligible fraction of installs for non-Rust-library CLIs.
- **Homebrew core, Scoop, Winget, AUR, Nix, and paid code signing.** Deferred
  for `0.x`: GitHub Release archives with stable names and `SHA256SUMS.txt`
  unblock community packaging and `mise`/`aqua` immediately without adding
  solo-maintainer release tax.

## Consequences

- `scripts/package_release.py` is the single source of truth for target
  triples, wheel extraction, checksums, Homebrew formula rendering, and npm
  package staging, and is exercised on every `workflow_dispatch` dry-run as well
  as in automated tests.
- Python 3 remains a runtime requirement for `assert:` scripts, LLM judge
  script mode, and `skills/hillclimb-skill/climb.py`; startup preflight
  (`check_assert_python`) reports missing or stub Python 3 cleanly regardless of
  how `caliper` was installed.
