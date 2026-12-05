# Tool time is the wall-clock union of tool calls

## Context

`AttemptRecord.duration_seconds` records an attempt's total wall-clock time, but
cannot tell whether a slow skill spent its time running shell commands and MCP
tools or waiting on the model and harness. Those have opposite fixes: a skill
that burns time in tools needs fewer or faster tool calls, whereas one that
burns time outside tools needs shorter output or less reasoning.

Native timing signals differ sharply across the six CLI backends:

- **`opencode`** emits native millisecond `part.state.time.{start, end}` on
  stdout `tool_use` events (and re-emits completed parts on compaction pruning
  with `state.time.compacted`).
- **`antigravity`** emits native `step_update.duration_seconds` on `DONE` and
  `ERROR` tool steps without start/end timestamps, polled every 25ms.
- **`pi`** (`>= 1.1.0`) emits native `tool_execution_end.durationMs` without
  start/end timestamps, alongside `tool_execution_start` / `tool_execution_end`
  stream events (including nested `parentToolCallId` events from `codemode`).
- **`codex`** emits `item.started` / `item.completed` on stdout without
  timestamps, and writes `item_completed` intervals
  (`started_at_ms`..`completed_at_ms`, plus `item.duration`) in root rollouts on
  newer builds.
- **`claude-code`** emits `tool_use` and `tool_result` on `stream-json` with no
  timestamps (only ISO timestamps in the persisted session JSONL and a
  run-level `duration_api_ms`).
- **`hermes`** (`hermes -z`) silences stdout/stderr until exit and exports
  messages from SQLite post-run with no per-tool stopwatch; older releases
  batch-flushed all messages milliseconds apart at turn end, while newer builds
  persist timestamps incrementally and flag `timings.available: true`.

## Decision

### 1. Attempt wall-clock union and per-call turn durations

Caliper records tool execution time at two levels:

- **`AttemptRecord.tool_seconds: Seconds | None = None`**: the **wall-clock
  union** of top-level tool execution intervals during the attempt. Parallel
  tool calls merge over their overlapping intervals so tool time stays a slice
  of `duration_seconds` (never added on top of it, unlike `judge_seconds` in
  [ADR 0033](0033-judge-time-is-the-autorater-model-call.md), which runs outside
  the harness spawn).
- **`TranscriptTurn.duration_seconds: Seconds | None = None`**: the individual
  elapsed seconds on a `role: "tool_use"` turn whenever the backend exposes
  per-call durations (`None` on non-tool turns, parallel Hermes batches,
  unpaired or untimed calls, or legacy runs). Per-call durations feed the
  `--verbose` `Tools` breakdown and the conditional `MCP servers` `time`
  column, which report per-call sums explicitly labeled `per-call sums, from
  transcripts` (so overlapping parallel calls can sum above the attempt's
  wall-clock union). `MCP servers` `time` covers activation-admissible attempts
  (matching its `called in` denominator), whereas `--verbose` `Tools` includes
  timed-out transcripts so hung tools surface in diagnostics, and shows
  `timed/total` in `calls` when only a subset of calls were timed.

### 2. Report tool time and share of wall, not "inference time"

Caliper reports `tool time` and its `% of wall` (`tool_share = min(1.0,
tool_seconds / tool_timed_wall_seconds)`) and deliberately does **not** label
`duration_seconds - tool_seconds` as "inference time". The remainder outside
tool calls mixes model inference (TTFT and token generation) with CLI startup,
skill discovery, MCP server initialization, prompt construction, internal hooks,
and provider retries. Naming that remainder "inference time" would misattribute
harness and MCP startup latency to the model.

For the same reason, Caliper does **not** derive tool time from Claude Code's
`duration_api_ms`: none of the other five backends expose an equivalent field,
and `duration_api_ms` sums API latencies across retries and subagents while
overlapping streaming tool execution, so `duration_ms - duration_api_ms` is not
tool execution time.

### 3. `None` vs `0.0`, timeouts, and retries

- **`None` means unmeasured; `0.0` means zero tools ran.** A saved run from
  before this field existed, a legacy batch-flushed Hermes run, a synthetic
  mock without timestamps, or an attempt that failed before parsing a stream
  (such as `SetupFailed`) records `tool_seconds: None`. A clean parsed attempt
  on a supporting backend that called zero tools records `0.0`.
- **Derived totals keep the denominator honest.** `UsageTotals` remains derived
  at render/JSON time (never persisted on `RunResults`): `tool_per_attempt`
  divides `usable_tool_seconds` by `usable_tool_timed_attempts`, and
  `tool_share` divides `tool_seconds` by `tool_timed_wall_seconds` (only the
  wall time of timed attempts). `RunComparison.tool_delta` is `None` (and the
  `Tools` footer row is omitted) unless both sides have timed attempts; like
  token and wall deltas ([ADR 0006](0006-track-token-volume-and-wall-time-not-dollar-cost.md)),
  `tool_delta` never feeds `has_regression`.
- **Timeouts close in-flight tools on streaming backends.** When an attempt
  times out on streaming backends (`claude-code`, `codex`, `pi`,
  `antigravity`), any tool call still running when the subprocess is killed
  closes at the timeout's monotonic timestamp (`end_monotonic`), recording both
  `AttemptRecord.tool_seconds` and a hung `TranscriptTurn` so a hung tool's
  wall time and identity are captured instead of dropped. `opencode` (whose
  stdout emits only on terminal tool states) and `hermes` (post-run session
  export without a live timeout anchor) time completed tools only.
- **Retries sum across spawns.** Across throttled invocations folded into one
  attempt ([ADR 0019](0019-an-attempt-may-be-invoked-more-than-once.md)),
  `retry.merge()` sums `tool_seconds` across spawns that reported it and stays
  `None` if none did, matching `duration_seconds` and `TokenUsage.merge`.

### 4. Live stream timing, double-count guards, and the Hermes gate

- **Live line-arrival timestamps in `_communicate`.** For real subprocesses,
  `_communicate` stamps each stdout line with `time.monotonic()` as it arrives
  — using `selectors` with non-blocking `os.read` on POSIX (zero extra threads,
  preserving pipe-holder cancellation) and the existing reader threads on
  Windows, while leaving fake `Popen` test seams unchanged. Backends pair live
  start/end events (`claude-code`, `codex`, `pi`) or anchor native durations to
  arrival time (`[t_recv - d, t_recv]` on `antigravity`) to obtain wall-clock
  unions across parallel batches, falling back to native/persisted records
  offline (Claude session JSONL, Codex root rollout, Pi `durationMs`,
  Antigravity `step_update.duration_seconds`).
- **Top-level only and deduplicated.** `AttemptRecord.tool_seconds` counts
  top-level tool calls only so child or subagent calls never double-count
  inside their parent: `claude-code` excludes events with `parent_tool_use_id`
  from `AttemptRecord.tool_seconds` while still keeping per-call
  `TranscriptTurn.duration_seconds` on nested turns (matching `pi`, which
  excludes `parentToolCallId` from the attempt union while keeping per-call
  `duration_seconds` on nested turns such as `codemode` MCP calls), `codex`
  reads only root rollouts and filters out non-tool stdout items
  (`agent_message`, `user_message`, `reasoning`, `todo_list`, `error`,
  `hook_prompt`) so all tool items including `image_view` and `extension` are
  captured and timed, and `antigravity` excludes `step_type == "subagent"`
  (whose duration mixes child inference and tools) and deduplicates terminal
  `DONE`/`ERROR` steps by `step_index`. `opencode` deduplicates
  compaction-pruned `tool_use` re-emissions (`state.time.compacted`) by
  `part.id` / `callID` from both the transcript and timing so already-finished
  calls are never duplicated or double-counted.
- **Hermes `timings` gate.** Because older Hermes releases batch-flushed
  messages at turn end with millisecond-spaced timestamps, `hermes` computes
  tool time *only* when `sessions export` reports `timings.available is True`.
  Under that gate, each tool round's span runs from the assistant message's
  `timestamp` to the latest `tool` message's `timestamp`, and per-call
  `TranscriptTurn.duration_seconds` is populated only on single-call rounds
  (`None` on parallel batches). Legacy Hermes exports keep `tool_seconds: None`.

## Considered options

- **Sum of per-call durations for `AttemptRecord.tool_seconds`.** Rejected:
  parallel batches easily sum past `duration_seconds`, making `% of wall` exceed
  100% and hiding whether concurrency shortened wall time. Per-call sums belong
  in the `--verbose` `Tools` table and `MCP servers` breakdown, not the attempt
  wall-clock slice.
- **Report `duration_seconds - tool_seconds` as "inference time".** Rejected:
  conflates model latency with CLI startup, MCP boot, hooks, and retries.
- **Use Claude Code's `duration_api_ms` to derive `wall - api`.** Rejected:
  Claude-only, includes API retries and subagents, and overlaps streaming tool
  calls.
- **Compute Hermes message timestamp diffs unconditionally, or switch Hermes to
  `chat -q --format stream-json`.** Rejected: unconditional diffs fabricate
  near-zero tool times on legacy batch-flushed Hermes; `chat --format
  stream-json` is absent on older Hermes, lacks `tool_call_id` (clobbering
  concurrent same-name calls), and diverges from `-z` oneshot normalization.
- **Spawn POSIX reader threads in `_communicate`.** Rejected: closing a pipe fd
  on POSIX does not reliably wake a thread blocked in `os.read`, breaking
  Caliper's zero-leaked-thread cancellation invariant when a child holds stdout
  open.

## Consequences

- All six backends report `tool_seconds` (with `hermes` cleanly reporting `None`
  on pre-`timings` builds and `None` whenever no timing source is available).
- Existing saved runs remain fully compatible: missing `tool_seconds` and
  `TranscriptTurn.duration_seconds` load as `None`, `report` omits tool-time
  lines and columns, and `compare` omits the `Tools` footer row
  (`tool_delta: None`).
- Live line-arrival timestamps reflect each CLI's stdout flush cadence (for
  example, `antigravity`'s 25ms poll cadence or `pi` emitting sibling
  `tool_execution_start` lines before `Promise.all`), while native durations
  keep per-call measurements exact wherever the CLI reports them.
