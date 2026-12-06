# Tool time is the wall-clock union of tool calls

`AttemptRecord.duration_seconds` cannot separate slow tools from model and
harness latency, which have opposite fixes. Native signals also vary across the
six CLIs (`opencode` emits start/end ms, `antigravity` and `pi >= 1.1.0` emit
per-call durations, `claude-code` and `codex` emit untimed start/end events, and
`hermes` exports SQLite messages post-run).

We record tool time at two levels using live stream timing and native signals:

- **Attempt union vs per-call turns.** `AttemptRecord.tool_seconds: Seconds | None`
  is the wall-clock union of top-level tool intervals — a slice of
  `duration_seconds`, never added on top (unlike `judge_seconds` in
  [ADR 0033](0033-judge-time-is-the-autorater-model-call.md)). Overlapping
  parallel calls merge, and nested/subagent calls never double-count inside
  their parent. `TranscriptTurn.duration_seconds` holds per-call durations on
  `tool_use` turns for `--verbose` `Tools` (including timeouts, showing
  `timed/total` calls when partial) and `MCP servers` `time` (activation-usable
  attempts); both report per-call sums.
- **Tool time and `% of wall`, never "inference time".** The remainder outside
  tools mixes inference with CLI/MCP startup, skill discovery, hooks, and retries.
- **`None` vs `0.0`, timeouts, retries, and totals.** `None` = unmeasured
  (legacy runs, pre-`timings` Hermes, `SetupFailed`); `0.0` = measured zero
  tools. `UsageTotals` stays derived (`tool_per_attempt` over timed usable
  attempts; `tool_share = min(1.0, tool_seconds / tool_timed_wall_seconds)`).
  `RunComparison.tool_delta` is `None` unless both sides timed and never feeds
  `has_regression` ([ADR 0006](0006-track-token-volume-and-wall-time-not-dollar-cost.md)).
  Streaming backends (`claude-code`, `codex`, `pi`, `antigravity`) close
  in-flight tools at `end_monotonic` on timeout (`opencode` and `hermes` time
  completed tools only); `retry.merge()` sums across spawns
  ([ADR 0019](0019-an-attempt-may-be-invoked-more-than-once.md)).
- **Live stream timing and backend rules.** `_communicate` stamps real stdout
  lines with `time.monotonic()` via non-blocking `selectors` on POSIX (zero
  extra threads) and existing reader threads on Windows. `claude-code` pairs
  live `tool_use` → `tool_result` (`parent_tool_use_id is None`); `codex` pairs
  live `item.started` → `item.completed` (excluding non-tool items); `pi` pairs
  live start/end (`parentToolCallId is None`, native `durationMs` for per-call);
  `opencode` uses native `part.state.time.{start, end}` (deduped); `antigravity`
  anchors `step_update.duration_seconds` (deduped, excluding `subagent`) to
  arrival time; `hermes` computes `sessions export` round spans only when
  `timings.available` is `true` (see [backends](../backends.md#tool-time-by-backend)).

## Considered options

- **Sum per-call durations for `tool_seconds`.** Parallel batches exceed wall
  time and push `% of wall` past 100%.
- **Label remainder "inference time" or use Claude's `duration_api_ms`.**
  Conflates harness/MCP boot with inference; `duration_api_ms` is Claude-only
  and includes retries/subagents while overlapping streaming tools.
- **Unconditional Hermes timestamp diffs or `chat --format stream-json`.**
  Legacy Hermes batch-flushes near-zero spans; `stream-json` lacks `tool_call_id`.
- **POSIX reader threads in `_communicate`.** Closing a pipe fd does not wake
  blocked `os.read`, breaking zero-leaked-thread cancellation.

## Consequences

- All six backends report `tool_seconds`, with clean `None` fallback on legacy
  runs and older Hermes; missing fields load cleanly and omit tool-time UI.
- Arrival timestamps reflect CLI flush cadence; native durations stay exact.
