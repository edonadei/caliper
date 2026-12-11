# Formal Verification

Caliper's core mathematical primitives, schema guards, retry/fail-fast policies,
comparison algebra, and all three state machines in [statecharts.md](statecharts.md)
are formally verified directly against the production Rust code using
[Kani](https://model-checking.github.io/kani/) (`kani-verifier 0.68.0`, CBMC `6.11.0`,
CaDiCaL SAT solver).

Unlike external model specifications that can drift from the implementation, every
proof harness lives in `#[cfg(kani)] mod kani_proofs` inside `caliper-core` and
`caliper-domain` and invokes the exact production functions compiled into the `caliper`
binary — proving panic freedom, arithmetic overflow safety, memory safety, and every
functional invariant over all symbolic inputs within the declared bounds.

## Reproducing all 24 proofs

```bash
cargo install --locked kani-verifier
cargo kani setup

cargo kani -p caliper-core --output-format=terse -j
cargo kani -p caliper-domain --output-format=terse
```

## Summary

| Crate | Harnesses | Result | Total checks failed | Wall time |
| --- | ---: | --- | ---: | ---: |
| `caliper-core` | 15 | **15 / 15 VERIFICATION:- SUCCESSFUL** | 0 | 2m 58.6s (parallel `-j`) |
| `caliper-domain` | 9 | **9 / 9 VERIFICATION:- SUCCESSFUL** | 0 | 2m 28.7s (sequential) |
| **Total** | **24** | **24 / 24 VERIFICATION:- SUCCESSFUL** | **0** | — |

## `caliper-core` proof obligations (`crates/caliper-core/src/kani_proofs.rs`)

| # | Harness | Property formally proved | Status |
| --- | --- | --- | --- |
| 1 | `prove_outcome_partition_and_admissibility` | `{is_usable, is_execution_noise, == NotChecked}` disjointly partition all 7 `Outcome` variants; `is_activation_usable <=> !(InfraError \| Timeout)`; `as_str` is injective; `OutcomeCounts` conserves the partition. | `VERIFICATION:- SUCCESSFUL` |
| 2 | `prove_scoring_bounds_and_bracketing` | For all `0 <= s <= u <= 32`: `success_rate`, `pass_at_k`, and `pass_hat_k` never panic or yield NaN/Inf, return `None` iff `u == 0`, satisfy `0.0 <= pass_hat_k <= score <= pass_at_k <= 1.0`, and hit exact `0.0`/`1.0` boundaries. | `VERIFICATION:- SUCCESSFUL` |
| 3 | `prove_scoring_monotonicity` | For all `0 <= s1 <= s2 <= u <= 32` (`u >= 1`): `score(s1, u) <= score(s2, u)`, adding a pass never lowers score (`score(s1+1, u+1) >= score(s1, u)`), and adding a failure never raises it. | `VERIFICATION:- SUCCESSFUL` |
| 4 | `prove_activation_stats_bounds` | Over all valid symbolic confusion-matrix counts (`total <= 64`, `hits <= expected`, `hits <= fired`, `expected + fired - hits <= total`): `recall`, `precision`, and `unwanted_rate` never panic or underflow, return `None` iff their denominator is `0`, and are finite in `[0.0, 1.0]` when `Some`. | `VERIFICATION:- SUCCESSFUL` |
| 5 | `prove_token_usage_total_and_merge` | `TokenUsage::total_tokens` returns `None` iff all 4 fields are `None` and otherwise equals their exact disjoint sum without overflow; `TokenUsage::merge` returns `None` on empty/all-`None`, is commutative, and commutes with `total_tokens`. | `VERIFICATION:- SUCCESSFUL` |
| 6 | `prove_merge_intervals_non_negative_and_subadditive` | For up to 3 arbitrary valid intervals `[s_i, e_i]` in `[0.0, 1000.0]`: `0.0 <= merge_intervals <= sum(e_i - s_i)` and `<= max(e) - min(s)`, and `merge_intervals([]) == 0.0` (ADR 0050). | `VERIFICATION:- SUCCESSFUL` |
| 7 | `prove_merge_intervals_order_invariant` | `merge_intervals` produces identical union durations across 2-interval swaps and all 6 permutations (`S_3`) of 3 intervals. | `VERIFICATION:- SUCCESSFUL` |
| 8 | `prove_merge_intervals_nesting_and_idempotence` | Adding any nested sub-interval `[a, b]` (`s <= a <= b <= e`) or duplicating an existing interval never increases or changes `merge_intervals` (1- and 2-interval bases). | `VERIFICATION:- SUCCESSFUL` |
| 9 | `prove_valid_seconds_normalizes_neg_zero_and_rejects_invalid` | Exhaustively over all `2^64` IEEE-754 `f64` bit patterns: rejects NaN, `±Inf`, and negatives; accepts all finite `>= 0.0` with `!is_sign_negative()`; normalizes `-0.0` to `+0.0` bit-for-bit. | `VERIFICATION:- SUCCESSFUL` |
| 10 | `prove_usage_totals_conservation` | Over empty and 3-attempt symbolic sequences: `usable_attempts + unusable_attempts == attempts`, `usable_wall_seconds >= 0.0`, `usable_tool_seconds >= 0.0`, and `tool_share` is `None` iff zero denominator/count else in `[0.0, 1.0]`. | `VERIFICATION:- SUCCESSFUL` |
| 11 | `prove_usage_totals_tokens_per_attempt_noise_invariance` | Appending any execution-noise attempt (`JudgeError \| InfraError \| Timeout`) with arbitrary `TokenUsage` leaves `usable_attempts` and `tokens_per_attempt` bit-for-bit unchanged. | `VERIFICATION:- SUCCESSFUL` |
| 12 | `prove_normalize_backend_idempotent` | `normalize_backend(normalize_backend(x)) == normalize_backend(x)` across all 6 canonical backends, 3 aliases (`claude`, `claude_code`, `agy`), and unknown strings; all known inputs map into `VALID_BACKENDS`. | `VERIFICATION:- SUCCESSFUL` |
| 13 | `prove_mcp_server_longest_prefix` | Across all registered separators (`__`, `_`) and all 6 permutations of overlapping prefixes `["a", "a_b", "a__b"]`, `mcp_server_of` always returns the strictly longest matching server prefix (or `None`). | `VERIFICATION:- SUCCESSFUL` |
| 14 | `prove_is_usable_spec_name_rejects_traversal` | Exhaustively over all ASCII strings of length `0..=5`: `is_usable_spec_name` returns `false` iff the string is `""`, `"."`, `".."`, or contains `'/'` or `'\\'`. | `VERIFICATION:- SUCCESSFUL` |
| 15 | `prove_parse_target_known_backends` | `parse_target` never panics and consistently resolves bare backends, aliases, `backend@effort`, `backend:model`, `backend:model@effort`, colons inside models, dated `@YYYYMMDD` models, and `""`. | `VERIFICATION:- SUCCESSFUL` |

## `caliper-domain` proof obligations (`crates/caliper-domain/src/kani_proofs.rs`)

| # | Harness | Property formally proved | Status |
| --- | --- | --- | --- |
| 16 | `prove_verdict_precedence_and_admissibility` | Exhaustively over all `2^8` combinations of `VerdictFacts`, `JudgeVerdict`, `skill_loaded`, and `expected_asserted`: exact `docs/statecharts.md` precedence order, judge invocation iff no earlier exit holds, every transition edge belongs to `VERDICT_EDGES`, and exact activation admissibility (`setup_failed` -> `None/None`, inadmissible -> positive-only observation and `None` verdict, admissible -> exact observation and verdict). | `VERIFICATION:- SUCCESSFUL` |
| 17 | `prove_classify_pre_judge_precedence` | Over symbolic `timed_out`, `exit_code: i32`, `has_refusal`, `salvaged`, `has_final_output`, `has_non_user_turn`, and `total_tokens: Option<u64>`: `classify_pre_judge_outcome` obeys `Timeout > exit_nonzero > refusal > no_model_call` and agrees with `is_activation_admissible`. | `VERIFICATION:- SUCCESSFUL` |
| 18 | `prove_tracked_process_state_machine` | Exhaustive transition check + 5-step symbolic execution of `TrackedProcessModel` over `{Spawn, ExitOwn, Kill, StopRequest, LeaveTrack}`: `was_killed <=> Killed`, `Finished` never transitions back to `Killed`, `Killed` is absorbing, `leave_track` clears tracking while preserving `was_killed`, every edge is in `PROCESS_EDGES`, and `!tool_alive` whenever killed or killed while tracked/tagged. | `VERIFICATION:- SUCCESSFUL` |
| 19 | `prove_hillclimb_held_out_non_interference` | Over symbolic 64-bit `measured_mask` and 4 subsequent arbitrary commands on `HillclimbModel`: `< 8` tasks stays `Unsplit`; `>= 8` tasks partitions into disjoint, covering, non-empty `train`/`held_out` (`\|3*ho - n\| <= 1`); subsequent splits are refused leaving state bit-for-bit unchanged; all edges in `HILLCLIMB_EDGES`; non-interference proves `failures`, `failures --task`, and `scores` never expose any held-out task. | `VERIFICATION:- SUCCESSFUL` |
| 20 | `prove_retry_policy_bounds_and_spending_cap` | Over real `invoke_through_throttles` (`max_retries in 0..=4`, arbitrary `[Option<RefusalKind>; 5]`, per-step `sleep_interrupted`): `SpendingCap` aborts immediately on first occurrence; `Throttle` invokes at most `max_retries + 1` times; stop during backoff terminates immediately; `None`/`Config` stops after 1 call (`retries == 0`). | `VERIFICATION:- SUCCESSFUL` |
| 21 | `prove_retry_delay_bounds` | Over dyadic grid `base in [0.0, 16.0]`, `jitter in [0.0, 1.0]`, `retry_index in 0..=6`, `u in [0.0, 1.0]`: `RetryPolicy::delay_for_with_sample` is finite, non-negative, within `[base * 2^i, base * 2^i * (1 + jitter)]`, exact at `u = 0`, and monotonic in `u`. | `VERIFICATION:- SUCCESSFUL` |
| 22 | `prove_fail_fast_counts_attempts_not_invocations` | Over `FailFastStreak` (`threshold in 0..=4`, `k in 1..=6`, all 7 outcomes) composed with real `invoke_through_throttles` (`max_retries = 2`): stops strictly at `threshold` consecutive `InfraError \| Timeout` attempts (not spawns), resets on non-noise, preserves streak on `JudgeError`, and never stops when `threshold == 0`. | `VERIFICATION:- SUCCESSFUL` |
| 23 | `prove_task_comparison_regression_and_antisymmetry` | Over arbitrary finite `f64` scores in `[0.0, 1.0]` (or `None`) and rational `success_rate` pairs: `regression <=> (b < a)` when both `Some` else `false`, exact antisymmetry `delta(a, b) == -delta(b, a)`, self-comparison `delta == Some(0.0)` and `!regression`, `None` never flags regression, and exact cross-multiplied rational equivalence `s_b * u_a < s_a * u_b`. | `VERIFICATION:- SUCCESSFUL` |
| 24 | `prove_check_activation_exact_set_equality` | Over real `check_activation` with arbitrary symbolic slices (`len 0..=3`, arbitrary order & duplicates): returns `None` iff either side is `None`, and otherwise matches exact bitset equality (order-independent, duplicate-insensitive, symmetric, reflexive). | `VERIFICATION:- SUCCESSFUL` |

## Complementary Verification Layers

Alongside the 24 Kani SMT proofs, the workspace enforces:

1. **Compile-time ADR 0044 architecture boundaries**: Separate Cargo crates (`caliper-core` ← `caliper-domain` ← `caliper-runtime` / `caliper-harness` ← `caliper-cli`) plus a private `backends` module behind `get_harness()`.
2. **Property-based & stateful testing (`proptest`)**: Randomized fuzzing and state-machine sequence tests across `caliper-core`, `caliper-domain`, `caliper-runtime`, and `caliper-harness` (including real subprocess `TrackedProcess` and `stopped_run` state machines).
3. **Differential parity testing**: Side-by-side execution comparing the Rust `caliper` binary against the original Python `caliper` CLI across `validate`, `list`, `report`, `compare`, exit codes, JSON schemas, and `hillclimb-skill/climb.py`.
