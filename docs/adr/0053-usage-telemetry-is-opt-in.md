# Usage telemetry is opt-in by default

> Supersedes [0042](0042-usage-telemetry-is-opt-out-after-a-notice.md).
> Privacy boundaries from
> [0041](0041-usage-telemetry-has-no-installation-identity.md) remain unchanged.

Caliper's anonymous usage metrics are **off by default**. With no saved
preference, Caliper sends no telemetry, prints no first-run notice to stderr,
and writes no `telemetry.json` file. Collection starts only after an explicit
`caliper telemetry enable`, and can still be overridden at any time with
`caliper telemetry disable`,
`CALIPER_TELEMETRY_DISABLED=1`, or `DO_NOT_TRACK=1`.

Two facts reversed ADR 0042's trade-off after the Rust rewrite (ADR 0051):

1. **Exit-latency contradiction on fast offline commands.** Every participating
   command waited up to `DELIVERY_BUDGET_SECONDS` (200 ms) on exit for a TLS
   POST to PostHog. On the compiled Rust CLI, `validate`, `report`, and
   `compare` finish in 8–19 ms, so default-on telemetry added an order-of-magnitude
   network stall to every local command unless `CALIPER_TELEMETRY_DISABLED=1`
   was set.
2. **Developer trust outweighs coarse command counts.** A local developer CLI
   that evaluates private agent workflows earns more adoption by guaranteeing
   zero phone-home by default than it learns from a small sample of anonymous
   command totals. Package-manager download metrics (GitHub Releases, Homebrew,
   npm, PyPI, and `skills.sh`) already track adoption without touching user
   machines.

## Considered options

- **Keep opt-out and spawn a detached background process on exit.** Rejected:
  removes the 200 ms wait, but lingering background processes phoning an
  analytics host after a CLI returns erode trust even more than a bounded wait.
- **Keep opt-out and send only on `caliper run`.** Rejected: removes the fast-command
  latency penalty, but keeps default-on phone-home behavior.
- **Honour every saved `{"enabled": true}`.** Rejected: the old notice saved that
  value itself, so it can't be told apart from a deliberate choice, and
  upgraded users would keep sending without ever having opted in.
- **Remove telemetry completely.** Rejected: keeping the privacy-audited,
  opt-in implementation lets contributors and users who want to share backend
  counts opt in cleanly with `caliper telemetry enable`.

## Consequences

- Default CLI invocations never open a network connection to PostHog and never
  pay the 200 ms exit delivery budget, so measured benchmark latencies match
  default interactive execution.
- Opt-in event counts will be smaller and self-selected; use them only as
  supplemental signal alongside package-registry and GitHub metrics.
- `caliper telemetry enable` saves `{"enabled": true, "opt_in": true}`. A bare
  `{"enabled": true}` from an earlier release counts as no preference, so
  anyone who enabled telemetry deliberately must do so once more.
