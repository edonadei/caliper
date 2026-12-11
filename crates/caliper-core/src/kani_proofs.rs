//! Formal verification proof harnesses for `caliper-core` using Kani.

use crate::backends::{
    get_backend, is_valid_backend, mcp_server_of, mcp_tool_separator, normalize_backend,
    VALID_BACKENDS,
};
use crate::schema::results::{
    pass_at_k, pass_hat_k, success_rate, AttemptRecord, Outcome, OutcomeCounts,
    SkillActivationStats, TaskResult, TokenUsage, UsageTotals,
};
use crate::schema::spec::{is_usable_spec_name, parse_target};
use crate::tool_time::{merge_intervals, valid_seconds};

/// Generate an arbitrary `Outcome` covering every variant exhaustively.
fn any_outcome() -> Outcome {
    let idx: u8 = kani::any();
    kani::assume((idx as usize) < Outcome::ALL.len());
    Outcome::ALL[idx as usize]
}

/// Generate an arbitrary execution-noise `Outcome`.
fn any_noise_outcome() -> Outcome {
    let idx: u8 = kani::any();
    kani::assume(idx < 3);
    match idx {
        0 => Outcome::JudgeError,
        1 => Outcome::InfraError,
        _ => Outcome::Timeout,
    }
}

/// Generate a bounded optional token count (`None` or `Some(0..=10_000)`).
///
/// Bounded to 14 bits so multi-operand carry chains and `u64` division in CBMC stay fast
/// while symbolically exercising every `Some`/`None` combination without overflow.
fn any_opt_tokens_bounded(max: u16) -> Option<u64> {
    if kani::any() {
        let n: u16 = kani::any();
        kani::assume(n <= max);
        Some(n as u64)
    } else {
        None
    }
}

/// Generate an arbitrary bounded `TokenUsage`.
fn any_token_usage(max: u16) -> TokenUsage {
    TokenUsage {
        input_tokens: any_opt_tokens_bounded(max),
        output_tokens: any_opt_tokens_bounded(max),
        cache_read_tokens: any_opt_tokens_bounded(max),
        cache_creation_tokens: any_opt_tokens_bounded(max),
    }
}

/// Exact integer timestamp in `[0.0, 896.0] ⊂ [0.0, 1000.0]` (8 distinct grid points via 3-bit shift).
///
/// With 8 distinct coordinates (> 6 endpoints of 3 intervals), every possible topological
/// ordering, overlap, abutment, nesting, duplication, and degeneracy of up to 3 intervals
/// is exhaustively verified with zero IEEE-754 rounding error.
fn any_exact_seconds() -> f64 {
    let ticks: u8 = kani::any();
    kani::assume(ticks <= 7);
    ((ticks as u16) << 7) as f64
}

/// Generate a valid finite interval `[s, e]` with `0.0 <= s <= e <= 1000.0`.
fn any_valid_interval() -> (f64, f64) {
    let s = any_exact_seconds();
    let e = any_exact_seconds();
    kani::assume(s <= e);
    (s, e)
}

/// Build an `AttemptRecord` with empty strings/vecs (zero heap allocations for unused fields).
fn make_attempt(
    attempt: usize,
    outcome: Outcome,
    duration_seconds: f64,
    tool_seconds: Option<f64>,
    judge_seconds: Option<f64>,
    usage: Option<TokenUsage>,
    retries: usize,
) -> AttemptRecord {
    AttemptRecord {
        attempt,
        output: String::new(),
        duration_seconds,
        outcome,
        hook_failures: Vec::new(),
        usage,
        transcript: None,
        cheat_evidence: Vec::new(),
        activated: None,
        activation_passed: None,
        builtin_activated: None,
        assert_passed: None,
        assert_evidence: None,
        autorater_passed: None,
        autorater_reasoning: None,
        autorater_script: None,
        judge_seconds,
        tool_seconds,
        retries,
    }
}

/// Generate a symbolic `AttemptRecord` with bounded durations, optional tool time, and usage.
fn any_attempt(attempt: usize, outcome: Outcome) -> AttemptRecord {
    let duration_u8: u8 = kani::any();
    kani::assume(duration_u8 <= 7);
    let duration = duration_u8 as f64;

    let tool_seconds = if kani::any() {
        let t: u8 = kani::any();
        kani::assume(t <= 7);
        Some(t as f64)
    } else {
        None
    };
    let usage = if kani::any() {
        Some(any_token_usage(7))
    } else {
        None
    };
    make_attempt(attempt, outcome, duration, tool_seconds, None, usage, 0)
}

/// Check whether `tool_name` starts with `mcp<sep><server><sep>` without heap allocation.
fn has_mcp_server_prefix(tool_name: &str, sep: &str, server: &str) -> bool {
    let Some(after_mcp) = tool_name.strip_prefix("mcp") else {
        return false;
    };
    let Some(after_sep1) = after_mcp.strip_prefix(sep) else {
        return false;
    };
    let Some(rest) = after_sep1.strip_prefix(server) else {
        return false;
    };
    rest.starts_with(sep)
}

// ---------------------------------------------------------------------------
// 1. Outcome partition & admissibility
// ---------------------------------------------------------------------------

#[kani::proof]
#[kani::unwind(14)]
fn prove_outcome_partition_and_admissibility() {
    let o = any_outcome();

    // Exhaustive match guarantees `Outcome::ALL` stays aligned with the enum definition.
    let expected_activation_usable = match o {
        Outcome::Pass
        | Outcome::TaskFail
        | Outcome::Cheat
        | Outcome::JudgeError
        | Outcome::NotChecked => true,
        Outcome::InfraError | Outcome::Timeout => false,
    };

    let usable = o.is_usable();
    let noise = o.is_execution_noise();
    let not_checked = o == Outcome::NotChecked;

    // Disjoint, exhaustive 3-way partition of `Outcome`.
    let partition_hits = (usable as u8) + (noise as u8) + (not_checked as u8);
    assert_eq!(partition_hits, 1);

    // Activation admissibility excludes only `InfraError` and `Timeout`.
    assert_eq!(o.is_activation_usable(), expected_activation_usable);
    assert_eq!(
        o.is_activation_usable(),
        !matches!(o, Outcome::InfraError | Outcome::Timeout)
    );
    if usable {
        assert!(o.is_activation_usable());
    }

    // `as_str` is non-empty and injective over distinct outcomes.
    let o2 = any_outcome();
    assert!(!o.as_str().is_empty());
    assert_eq!(o == o2, o.as_str() == o2.as_str());

    // `OutcomeCounts` conserves the 3-way partition for symbolic 3-attempt sequences.
    let o3 = any_outcome();
    let counts = OutcomeCounts::new(vec![o, o2, o3]);
    assert_eq!(
        counts.usable() + counts.unusable() + counts.unchecked(),
        counts.completed()
    );
    assert!(counts.successes() <= counts.usable());
    assert_eq!(counts.failed(), counts.usable() - counts.successes());
}

// ---------------------------------------------------------------------------
// 2. Scoring formulas: bounds, bracketing, and monotonicity
// ---------------------------------------------------------------------------

#[kani::proof]
#[kani::unwind(7)]
fn prove_scoring_bounds_and_bracketing() {
    let u_u8: u8 = kani::any();
    let s_u8: u8 = kani::any();
    kani::assume(u_u8 <= 32);
    kani::assume(s_u8 <= u_u8);
    let u = u_u8 as usize;
    let s = s_u8 as usize;

    let sr = success_rate(s, u);
    let pk = pass_at_k(s, u);
    let ph = pass_hat_k(s, u);

    if u == 0 {
        assert!(sr.is_none());
        assert!(pk.is_none());
        assert!(ph.is_none());
        return;
    }

    let score = sr.expect("usable > 0 implies Some");
    let at_k = pk.expect("usable > 0 implies Some");
    let hat_k = ph.expect("usable > 0 implies Some");

    assert!(score.is_finite());
    assert!(at_k.is_finite());
    assert!(hat_k.is_finite());

    assert!(0.0 <= hat_k);
    assert!(hat_k <= score);
    assert!(score <= at_k);
    assert!(at_k <= 1.0);

    if s == 0 {
        assert_eq!(score, 0.0);
        assert_eq!(at_k, 0.0);
        assert_eq!(hat_k, 0.0);
    }
    if s == u {
        assert_eq!(score, 1.0);
        assert_eq!(at_k, 1.0);
        assert_eq!(hat_k, 1.0);
    }
}

#[kani::proof]
fn prove_scoring_monotonicity() {
    let u_u8: u8 = kani::any();
    let s1_u8: u8 = kani::any();
    let s2_u8: u8 = kani::any();
    kani::assume(u_u8 >= 1 && u_u8 <= 32);
    kani::assume(s1_u8 <= s2_u8 && s2_u8 <= u_u8);
    let u = u_u8 as usize;
    let s1 = s1_u8 as usize;
    let s2 = s2_u8 as usize;

    // Monotonicity in successes at fixed `u`: `s1 <= s2 => score(s1, u) <= score(s2, u)`.
    let sr1 = success_rate(s1, u).unwrap();
    let sr2 = success_rate(s2, u).unwrap();
    assert!(sr1.is_finite() && sr2.is_finite());
    assert!(sr1 <= sr2);

    // Adding a pass never lowers the score; adding a failure never raises it.
    let sr_plus_pass = success_rate(s1 + 1, u + 1).unwrap();
    let sr_plus_fail = success_rate(s1, u + 1).unwrap();
    assert!(sr_plus_pass >= sr1);
    assert!(sr_plus_fail <= sr1);
}

// ---------------------------------------------------------------------------
// 3. SkillActivationStats invariants
// ---------------------------------------------------------------------------

#[kani::proof]
fn prove_activation_stats_bounds() {
    let total_u8: u8 = kani::any();
    let expected_u8: u8 = kani::any();
    let fired_u8: u8 = kani::any();
    let hits_u8: u8 = kani::any();

    kani::assume(total_u8 <= 64);
    kani::assume(hits_u8 <= expected_u8);
    kani::assume(hits_u8 <= fired_u8);
    kani::assume(expected_u8 <= total_u8);
    kani::assume(fired_u8 <= total_u8);
    // Inclusion-exclusion Venn invariant: |Expected ∪ Fired| = expected + fired - hits <= total,
    // equivalently false positives (`fired - hits`) <= negative opportunities (`total - expected`).
    kani::assume((expected_u8 as u16) + (fired_u8 as u16) - (hits_u8 as u16) <= (total_u8 as u16));

    let total = total_u8 as usize;
    let expected = expected_u8 as usize;
    let fired = fired_u8 as usize;
    let hits = hits_u8 as usize;

    let stats = SkillActivationStats {
        skill: String::new(),
        total,
        expected,
        fired,
        hits,
    };

    let opp = stats.opportunities();
    let unwanted = stats.unwanted();
    assert_eq!(opp, total - expected);
    assert_eq!(unwanted, (fired - hits) as i64);
    assert!(unwanted >= 0);
    assert!((unwanted as usize) <= opp);

    let recall = stats.recall();
    let precision = stats.precision();
    let unwanted_rate = stats.unwanted_rate();

    assert_eq!(recall.is_none(), expected == 0);
    assert_eq!(precision.is_none(), fired == 0);
    assert_eq!(unwanted_rate.is_none(), opp == 0);

    if let Some(r) = recall {
        assert!(r.is_finite() && (0.0..=1.0).contains(&r));
    }
    if let Some(p) = precision {
        assert!(p.is_finite() && (0.0..=1.0).contains(&p));
    }
    if let Some(u) = unwanted_rate {
        assert!(u.is_finite() && (0.0..=1.0).contains(&u));
    }
}

// ---------------------------------------------------------------------------
// 4. TokenUsage disjoint sum & merge
// ---------------------------------------------------------------------------

#[kani::proof]
#[kani::unwind(6)]
fn prove_token_usage_total_and_merge() {
    let a = any_token_usage(10_000);
    let b = any_token_usage(10_000);

    let a_all_none = a.input_tokens.is_none()
        && a.output_tokens.is_none()
        && a.cache_read_tokens.is_none()
        && a.cache_creation_tokens.is_none();

    let a_total = a.total_tokens();
    assert_eq!(a_total.is_none(), a_all_none);
    if let Some(tot) = a_total {
        let expected = a.input_tokens.unwrap_or(0)
            + a.output_tokens.unwrap_or(0)
            + a.cache_read_tokens.unwrap_or(0)
            + a.cache_creation_tokens.unwrap_or(0);
        assert_eq!(tot, expected);
    }

    // Empty and all-None inputs preserve `None`.
    let empty: [Option<&TokenUsage>; 0] = [];
    assert_eq!(TokenUsage::merge(empty), None);
    assert_eq!(TokenUsage::merge([None, None]), None);

    // Commutativity over any two `Option<&TokenUsage>` and total-token homomorphism.
    let has_a: bool = kani::any();
    let has_b: bool = kani::any();
    let opt_a = has_a.then_some(&a);
    let opt_b = has_b.then_some(&b);
    let ab = TokenUsage::merge([opt_a, opt_b]);
    let ba = TokenUsage::merge([opt_b, opt_a]);
    assert_eq!(ab, ba);

    if has_a && has_b {
        let merged = ab.expect("two Some rows produce Some");
        let expected_total = match (a_total, b.total_tokens()) {
            (None, None) => None,
            (Some(x), None) => Some(x),
            (None, Some(y)) => Some(y),
            (Some(x), Some(y)) => Some(x + y),
        };
        assert_eq!(merged.total_tokens(), expected_total);
    } else if !has_a && !has_b {
        assert!(ab.is_none());
    }
}

// ---------------------------------------------------------------------------
// 5. Tool-time interval union (`merge_intervals`) & `valid_seconds`
// ---------------------------------------------------------------------------

#[kani::proof]
#[kani::unwind(4)]
fn prove_merge_intervals_non_negative_and_subadditive() {
    // 3 arbitrary valid intervals `[s_i, e_i]` with `0 <= s_i <= e_i <= 1000.0`.
    // Degenerate intervals (`s_i == e_i`) are skipped by `merge_intervals`, so this single
    // call simultaneously covers 0, 1, 2, and 3 active intervals.
    let i0 = any_valid_interval();
    let i1 = any_valid_interval();
    let i2 = any_valid_interval();

    let merged = merge_intervals([i0, i1, i2]);
    let sum_len = (i0.1 - i0.0) + (i1.1 - i1.0) + (i2.1 - i2.0);
    let min_s = i0.0.min(i1.0).min(i2.0);
    let max_e = i0.1.max(i1.1).max(i2.1);

    assert!(merged.is_finite());
    assert!(merged >= 0.0);
    assert!(merged <= sum_len);
    assert!(merged <= max_e - min_s);

    // Empty slice yields exact `0.0`.
    assert_eq!(merge_intervals([]), 0.0);
}

#[kani::proof]
#[kani::unwind(4)]
fn prove_merge_intervals_order_invariant() {
    // 3 arbitrary valid intervals cover both 2-interval swap (when `i2.0 == i2.1`)
    // and full 3-interval `S_3` permutation invariance in only 2 calls to `merge_intervals`.
    let i0 = any_valid_interval();
    let i1 = any_valid_interval();
    let i2 = any_valid_interval();

    let base = merge_intervals([i0, i1, i2]);
    let perm_idx: u8 = kani::any();
    kani::assume(perm_idx < 6);
    let perm = match perm_idx {
        0 => [i0, i1, i2],
        1 => [i0, i2, i1],
        2 => [i1, i0, i2],
        3 => [i1, i2, i0],
        4 => [i2, i0, i1],
        _ => [i2, i1, i0],
    };
    assert_eq!(merge_intervals(perm), base);
}

#[kani::proof]
#[kani::unwind(4)]
fn prove_merge_intervals_nesting_and_idempotence() {
    // Covers:
    // - nesting `[a, b]` inside `[s, e]` (both 1 outer interval when `s2 == e2` and 2 outer intervals),
    // - idempotence / duplication (when `a == s && b == e`).
    let (s, e) = any_valid_interval();
    let (s2, e2) = any_valid_interval();
    let a = any_exact_seconds();
    let b = any_exact_seconds();
    kani::assume(s <= a && a <= b && b <= e);

    let base = merge_intervals([(s, e), (s2, e2)]);
    let with_nested_or_dup = merge_intervals([(s, e), (s2, e2), (a, b)]);
    assert_eq!(with_nested_or_dup, base);
}

#[kani::proof]
fn prove_valid_seconds_normalizes_neg_zero_and_rejects_invalid() {
    let val: f64 = kani::any();
    let res = valid_seconds(val);

    if val.is_nan() || val.is_infinite() || val < 0.0 {
        assert!(res.is_none());
    } else {
        let secs = res.expect("finite non-negative f64 must yield Some");
        assert!(secs.is_finite());
        assert!(secs >= 0.0);
        assert!(!secs.is_sign_negative());
        assert_eq!(secs, val);
    }

    // Explicit `-0.0` normalization check at the bit level.
    let neg_zero = valid_seconds(-0.0).expect("-0.0 is valid");
    assert_eq!(neg_zero.to_bits(), 0.0_f64.to_bits());
    assert!(!neg_zero.is_sign_negative());
}

// ---------------------------------------------------------------------------
// 6. UsageTotals conservation
// ---------------------------------------------------------------------------

#[kani::proof]
#[kani::unwind(5)]
fn prove_usage_totals_conservation() {
    // Empty run edge case.
    let empty = UsageTotals::from_task_results(&[]);
    assert_eq!(empty.attempts, 0);
    assert_eq!(empty.usable_attempts(), 0);
    assert_eq!(empty.tool_share(), None);
    assert_eq!(empty.tokens_per_attempt(), None);

    // 3 symbolic attempts with arbitrary outcomes, durations, optional tool times, and token usages.
    let tasks = [TaskResult {
        task_id: String::new(),
        task_name: String::new(),
        attempts: vec![
            any_attempt(1, any_outcome()),
            any_attempt(2, any_outcome()),
            any_attempt(3, any_outcome()),
        ],
        activation_expected: None,
        expect: None,
        prompt: None,
    }];

    let totals = UsageTotals::from_task_results(&tasks);

    // Attempt conservation.
    assert_eq!(totals.attempts, 3);
    assert_eq!(
        totals.usable_attempts() + totals.unusable_attempts,
        totals.attempts
    );

    // Non-negative finite wall and tool times.
    let usable_wall = totals.usable_wall_seconds();
    assert!(usable_wall.is_finite() && usable_wall >= 0.0);
    let usable_tool = totals.usable_tool_seconds();
    assert!(usable_tool.is_finite() && usable_tool >= 0.0);
    assert!(totals.usable_tool_timed_attempts <= totals.tool_timed_attempts);
    assert!(totals.tool_timed_attempts <= totals.attempts);

    // `tool_share` is `None` iff denominator/count is 0, else in `[0.0, 1.0]`.
    match totals.tool_share() {
        None => {
            assert!(totals.tool_timed_wall_seconds <= 0.0 || totals.tool_timed_attempts == 0);
        }
        Some(share) => {
            assert!(totals.tool_timed_wall_seconds > 0.0 && totals.tool_timed_attempts > 0);
            assert!(share.is_finite() && (0.0..=1.0).contains(&share));
        }
    }

    // Skip dead `Drop` glue for unused `Option<Vec<TranscriptTurn>>` (`serde_json::Map` BTreeMap).
    std::mem::forget(tasks);
}

#[kani::proof]
#[kani::unwind(5)]
fn prove_usage_totals_tokens_per_attempt_noise_invariance() {
    // Directly verify `tokens_per_attempt()` is completely unaffected by adding an
    // execution-noise attempt with arbitrary token usage (over 2 base attempts + 1 noise = 3 attempts).
    let a1 = make_attempt(
        1,
        any_outcome(),
        0.0,
        None,
        None,
        if kani::any() {
            Some(any_token_usage(3))
        } else {
            None
        },
        0,
    );
    let a2 = make_attempt(
        2,
        any_outcome(),
        0.0,
        None,
        None,
        if kani::any() {
            Some(any_token_usage(3))
        } else {
            None
        },
        0,
    );
    let noise = make_attempt(
        3,
        any_noise_outcome(),
        0.0,
        None,
        None,
        if kani::any() {
            Some(any_token_usage(3))
        } else {
            None
        },
        0,
    );
    let tasks = [
        TaskResult {
            task_id: String::new(),
            task_name: String::new(),
            attempts: vec![a1, a2],
            activation_expected: None,
            expect: None,
            prompt: None,
        },
        TaskResult {
            task_id: String::new(),
            task_name: String::new(),
            attempts: vec![noise],
            activation_expected: None,
            expect: None,
            prompt: None,
        },
    ];

    let before = UsageTotals::from_task_results(&tasks[..1]);
    let after = UsageTotals::from_task_results(&tasks);
    assert_eq!(after.attempts, before.attempts + 1);
    assert_eq!(after.usable_attempts(), before.usable_attempts());
    assert_eq!(after.tokens_per_attempt(), before.tokens_per_attempt());

    std::mem::forget(tasks);
}

// ---------------------------------------------------------------------------
// 7. Backend normalization & MCP longest-prefix soundness
// ---------------------------------------------------------------------------

#[kani::proof]
#[kani::unwind(16)]
fn prove_normalize_backend_idempotent() {
    const KNOWN_AND_ALIASES: [&str; 9] = [
        "claude-code",
        "codex",
        "hermes",
        "pi",
        "antigravity",
        "opencode",
        "claude",
        "claude_code",
        "agy",
    ];

    let idx: u8 = kani::any();
    kani::assume((idx as usize) < KNOWN_AND_ALIASES.len());
    let input = KNOWN_AND_ALIASES[idx as usize];

    let once = normalize_backend(input);
    let twice = normalize_backend(once);
    assert_eq!(once, twice);
    assert!(is_valid_backend(once));
    assert!(VALID_BACKENDS.contains(&once));

    let entry = get_backend(input).expect("known backend or alias resolves");
    assert_eq!(entry.name, once);

    // Unknown strings are fixed points of `normalize_backend`.
    const UNKNOWN_CASES: [&str; 4] = ["", "gpt", "custom-backend", "CLAUDE"];
    let uidx: u8 = kani::any();
    kani::assume((uidx as usize) < UNKNOWN_CASES.len());
    let unk = UNKNOWN_CASES[uidx as usize];
    assert_eq!(
        normalize_backend(normalize_backend(unk)),
        normalize_backend(unk)
    );
}

#[kani::proof]
#[kani::unwind(16)]
fn prove_mcp_server_longest_prefix() {
    // Verify separator classification across all registered backends.
    for &backend in VALID_BACKENDS {
        let expected_sep = if backend == "antigravity" { "_" } else { "__" };
        assert_eq!(mcp_tool_separator(backend), expected_sep);
    }

    // Exhaustively verify all 6 permutations of overlapping prefixes `["a", "a_b", "a__b"]`
    // across both `"__"` and `"_"` separators.
    let perm_idx: u8 = kani::any();
    kani::assume(perm_idx < 6);
    let servers: [&str; 3] = match perm_idx {
        0 => ["a", "a_b", "a__b"],
        1 => ["a", "a__b", "a_b"],
        2 => ["a_b", "a", "a__b"],
        3 => ["a_b", "a__b", "a"],
        4 => ["a__b", "a", "a_b"],
        _ => ["a__b", "a_b", "a"],
    };

    const CASES: [(&str, &str, &str); 8] = [
        ("claude-code", "__", "mcp__a__t"),
        ("claude-code", "__", "mcp__a_b__t"),
        ("claude-code", "__", "mcp__a__b__t"),
        ("claude-code", "__", "mcp__a"),
        ("antigravity", "_", "mcp_a_t"),
        ("antigravity", "_", "mcp_a_b_t"),
        ("antigravity", "_", "mcp_a__b_t"),
        ("antigravity", "_", "plain"),
    ];

    let c_idx: u8 = kani::any();
    kani::assume((c_idx as usize) < CASES.len());
    let (backend, sep, tool) = CASES[c_idx as usize];

    let found = mcp_server_of(tool, &servers, backend);
    match found {
        Some(chosen) => {
            assert!(has_mcp_server_prefix(tool, sep, chosen));
            let mut in_list = false;
            for &other in &servers {
                if other == chosen {
                    in_list = true;
                } else if has_mcp_server_prefix(tool, sep, other) {
                    assert!(chosen.len() > other.len());
                }
            }
            assert!(in_list);
        }
        None => {
            for &other in &servers {
                assert!(!has_mcp_server_prefix(tool, sep, other));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 8. Spec name guard & target parser
// ---------------------------------------------------------------------------

#[kani::proof]
#[kani::unwind(8)]
fn prove_is_usable_spec_name_rejects_traversal() {
    // Exhaustively verify over ALL ASCII strings of length 0..=5.
    let mut buf = [0u8; 5];
    let len_u8: u8 = kani::any();
    kani::assume((len_u8 as usize) <= buf.len());
    let len = len_u8 as usize;

    let mut has_slash = false;
    let mut i = 0;
    while i < len {
        let b: u8 = kani::any();
        kani::assume(b <= 0x7f);
        buf[i] = b;
        if b == b'/' || b == b'\\' {
            has_slash = true;
        }
        i += 1;
    }

    let s = std::str::from_utf8(&buf[..len]).expect("ASCII bytes are valid UTF-8");
    let usable = is_usable_spec_name(s);

    let is_empty_or_dots =
        len == 0 || (len == 1 && buf[0] == b'.') || (len == 2 && buf[0] == b'.' && buf[1] == b'.');

    if is_empty_or_dots || has_slash {
        assert!(!usable);
    } else {
        assert!(usable);
    }
}

#[kani::proof]
#[kani::unwind(26)]
fn prove_parse_target_known_backends() {
    // Exhaustively verify bare backends, aliases, `backend@effort`, `backend:model`,
    // `backend:model@effort`, colon-containing models, dated models, and empty input.
    #[allow(
        clippy::type_complexity,
        reason = "compact test-case table inside Kani proof harness"
    )]
    const CASES: [(&str, Option<&str>, Option<&str>, Option<&str>); 18] = [
        // Bare canonical backends and aliases
        ("claude-code", Some("claude-code"), None, None),
        ("codex", Some("codex"), None, None),
        ("hermes", Some("hermes"), None, None),
        ("pi", Some("pi"), None, None),
        ("antigravity", Some("antigravity"), None, None),
        ("opencode", Some("opencode"), None, None),
        ("claude", Some("claude-code"), None, None),
        ("claude_code", Some("claude-code"), None, None),
        ("agy", Some("antigravity"), None, None),
        // `backend@effort` across aliases and backend-specific effort words
        ("claude@high", Some("claude-code"), None, Some("high")),
        ("agy@max", Some("antigravity"), None, Some("max")),
        ("hermes@ultra", Some("hermes"), None, Some("ultra")),
        ("pi@off", Some("pi"), None, Some("off")),
        // `backend:model` and `backend:model@effort` (including colon-in-model)
        (
            "claude-code:sonnet",
            Some("claude-code"),
            Some("sonnet"),
            None,
        ),
        (
            "agy:gemini@low",
            Some("antigravity"),
            Some("gemini"),
            Some("low"),
        ),
        (
            "codex:openai:gpt-5@xhigh",
            Some("codex"),
            Some("openai:gpt-5"),
            Some("xhigh"),
        ),
        // Dated model keeps `@date`, and empty string yields all-None without panicking
        ("gpt-5@20260401", None, Some("gpt-5@20260401"), None),
        ("", None, None, None),
    ];

    for &(raw, exp_b, exp_m, exp_e) in &CASES {
        let (b, m, e) = parse_target(raw);
        assert_eq!(b.as_deref(), exp_b);
        assert_eq!(m.as_deref(), exp_m);
        assert_eq!(e.as_deref(), exp_e);
    }
}
