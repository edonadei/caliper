use std::collections::{BTreeSet, VecDeque};

use caliper_core::{
    AttemptResult, CliRefusal, ConversationTurn, PromptResult, RefusalKind, TokenUsage,
};
use caliper_domain::{
    invoke_through_throttles, invoke_with_retry, merge, RetryPolicy, SpendingCapReached,
};

const NO_WAIT: RetryPolicy = RetryPolicy {
    max_retries: 2,
    base_delay_seconds: 0.0,
    jitter: 0.0,
};

fn base_result(output: &str) -> AttemptResult {
    AttemptResult::new(
        vec![ConversationTurn::new("assistant", output)],
        output,
        0,
        1.0,
    )
}

fn throttled_result() -> AttemptResult {
    let mut r = base_result("");
    r.error = Some("Error 429: rate limit exceeded".to_string());
    r.exit_code = 1;
    r.salvaged = true;
    r.refusal = Some(CliRefusal::new(
        RefusalKind::Throttle,
        "Error 429: rate limit exceeded",
    ));
    r
}

fn capped_result() -> AttemptResult {
    let mut r = base_result("You have reached your usage limit for this month.");
    r.salvaged = true;
    r.refusal = Some(CliRefusal::new(
        RefusalKind::SpendingCap,
        "You have reached your usage limit for this month.",
    ));
    r
}

#[test]
fn a_throttled_invocation_is_retried_until_it_lands() {
    let mut queue = VecDeque::from([throttled_result(), throttled_result(), base_result("done")]);
    let mut calls = 0usize;
    let invoked = invoke_with_retry(
        || {
            calls += 1;
            queue.pop_front().unwrap()
        },
        Some(NO_WAIT),
        |_| false,
    )
    .expect("should succeed");

    assert_eq!(calls, 3);
    assert_eq!(invoked.retries, 2);
    assert_eq!(invoked.result.final_output, "done");
}

#[test]
fn retries_are_bounded() {
    let mut queue: VecDeque<AttemptResult> = (0..5).map(|_| throttled_result()).collect();
    let mut calls = 0usize;
    let mut sleeps = 0usize;
    let invoked = invoke_with_retry(
        || {
            calls += 1;
            queue.pop_front().unwrap()
        },
        Some(NO_WAIT),
        |_| {
            sleeps += 1;
            false
        },
    )
    .expect("bounded retry returns last throttled result");

    assert_eq!(calls, 3);
    assert_eq!(sleeps, 2);
    assert_eq!(invoked.retries, 2);
    assert_eq!(invoked.result.exit_code, 1);
}

#[test]
fn clean_timeout_and_crash_invocations_are_not_retried() {
    // Clean
    let mut calls = 0;
    let inv = invoke_with_retry(
        || {
            calls += 1;
            base_result("done")
        },
        Some(NO_WAIT),
        |_| false,
    )
    .unwrap();
    assert_eq!((calls, inv.retries), (1, 0));

    // Timeout (even carrying a throttle refusal)
    let mut calls = 0;
    let mut to = throttled_result();
    to.timed_out = true;
    to.exit_code = 124;
    let inv = invoke_with_retry(
        || {
            calls += 1;
            to.clone()
        },
        Some(NO_WAIT),
        |_| false,
    )
    .unwrap();
    assert_eq!((calls, inv.retries), (1, 0));
    assert!(inv.result.timed_out);

    // Bare crash
    let mut calls = 0;
    let mut crash = base_result("");
    crash.exit_code = 1;
    crash.error = Some("Traceback: boom".to_string());
    let inv = invoke_with_retry(
        || {
            calls += 1;
            crash.clone()
        },
        Some(NO_WAIT),
        |_| false,
    )
    .unwrap();
    assert_eq!((calls, inv.retries), (1, 0));
}

#[test]
fn a_spending_cap_raises_instead_of_retrying() {
    let mut queue = VecDeque::from([capped_result(), base_result("done")]);
    let mut calls = 0usize;
    let err = invoke_with_retry(
        || {
            calls += 1;
            queue.pop_front().unwrap()
        },
        Some(NO_WAIT),
        |_| false,
    )
    .expect_err("spending cap must fail");

    assert_eq!(calls, 1);
    assert!(err.to_string().contains("usage limit"));
    assert!(err
        .to_string()
        .starts_with("Provider spending cap or usage limit reached:\n\n  "));
}

#[test]
fn spending_cap_message_truncates_utf8_at_300_chars() {
    let mut cap = capped_result();
    cap.refusal = Some(CliRefusal::new(RefusalKind::SpendingCap, "é".repeat(500)));
    let err: SpendingCapReached =
        invoke_with_retry(|| cap.clone(), Some(NO_WAIT), |_| false).unwrap_err();
    let body = err
        .0
        .strip_prefix("Provider spending cap or usage limit reached:\n\n  ")
        .expect("prefix");
    assert_eq!(body.chars().count(), 300);
}

#[test]
fn a_cancelled_backoff_stops_retrying() {
    let mut queue = VecDeque::from([throttled_result(), base_result("done")]);
    let mut calls = 0usize;
    let mut slept_delay = None;
    let inv = invoke_with_retry(
        || {
            calls += 1;
            queue.pop_front().unwrap()
        },
        Some(RetryPolicy::new(2, 30.0, 0.25)),
        |delay| {
            slept_delay = Some(delay);
            true
        },
    )
    .unwrap();

    assert_eq!(calls, 1);
    assert_eq!(inv.retries, 0);
    assert!(slept_delay.unwrap() >= 30.0);
}

#[test]
fn backoff_grows_and_is_jittered() {
    let policy = RetryPolicy::default();
    assert_eq!(policy.max_retries, 2);
    assert_eq!(policy.base_delay_seconds, 2.0);
    assert_eq!(policy.jitter, 0.25);

    let first: Vec<f64> = (0..50).map(|_| policy.delay_for(0)).collect();
    let second: Vec<f64> = (0..50).map(|_| policy.delay_for(1)).collect();
    assert!(first.iter().all(|&d| (2.0..=2.5).contains(&d)));
    assert!(second.iter().all(|&d| (4.0..=5.0).contains(&d)));
    let distinct: BTreeSet<u64> = first.iter().map(|d| d.to_bits()).collect();
    assert!(distinct.len() > 1);
}

#[test]
fn merge_keeps_last_answer_sums_time_usage_and_non_salvaged_turns() {
    let mut r1 = base_result("429 rate limit");
    r1.duration_seconds = 3.0;
    r1.usage = Some(TokenUsage {
        input_tokens: Some(10),
        output_tokens: Some(1),
        ..Default::default()
    });
    let mut r2 = base_result("the answer");
    r2.duration_seconds = 5.0;
    r2.usage = Some(TokenUsage {
        input_tokens: Some(20),
        output_tokens: Some(2),
        ..Default::default()
    });

    let merged = merge(&[r1, r2]);
    assert_eq!(merged.final_output, "the answer");
    assert_eq!(merged.duration_seconds, 8.0);
    assert_eq!(merged.usage.as_ref().unwrap().input_tokens, Some(30));
    assert_eq!(merged.usage.as_ref().unwrap().output_tokens, Some(3));

    // None usage stays None.
    let no_usage = merge(&[base_result("a"), base_result("b")]);
    assert_eq!(no_usage.usage, None);

    // Salvaged prior turns dropped; non-salvaged prior turns preserved.
    let salvaged_prior = throttled_result();
    let mut talked = throttled_result();
    talked.salvaged = false;
    talked.transcript = vec![ConversationTurn::new("assistant", "wrote done.txt")];
    talked.final_output = "wrote done.txt".to_string();
    let final_ok = base_result("the answer");
    let combined = merge(&[salvaged_prior, talked, final_ok]);
    let contents: Vec<&str> = combined
        .transcript
        .iter()
        .map(|t| t.content.as_str())
        .collect();
    assert_eq!(contents, vec!["wrote done.txt", "the answer"]);
}

#[test]
fn merge_sums_tool_seconds_preserving_none_and_zero() {
    let cases: &[(&[Option<f64>], Option<f64>)] = &[
        (&[Some(1.25), Some(2.5)], Some(3.75)),
        (&[None, Some(3.5)], Some(3.5)),
        (&[Some(2.0), None], Some(2.0)),
        (&[None, Some(0.0)], Some(0.0)),
        (&[None, None], None),
        (&[None], None),
    ];
    for (vals, exp) in cases {
        let runs: Vec<AttemptResult> = vals
            .iter()
            .map(|&ts| {
                let mut r = base_result("ok");
                r.tool_seconds = ts;
                r
            })
            .collect();
        let got = merge(&runs).tool_seconds;
        match (got, exp) {
            (Some(a), Some(b)) => assert!((a - b).abs() < 1e-12),
            (None, None) => {}
            _ => panic!("expected {exp:?}, got {got:?}"),
        }
    }
}

#[test]
fn invoke_with_retry_sums_tool_seconds_and_config_refusal_not_retried() {
    let mut t1 = throttled_result();
    t1.tool_seconds = Some(1.5);
    let t2 = throttled_result();
    let mut ok = base_result("done");
    ok.tool_seconds = Some(2.25);

    let mut q = VecDeque::from([t1, t2, ok]);
    let inv = invoke_with_retry(|| q.pop_front().unwrap(), Some(NO_WAIT), |_| false).unwrap();
    assert_eq!(inv.retries, 2);
    assert!((inv.result.tool_seconds.unwrap() - 3.75).abs() < 1e-12);

    // Config refusal is not retried
    let mut cfg = base_result("");
    cfg.refusal = Some(CliRefusal::with_login(
        RefusalKind::Config,
        "not logged in",
        true,
    ));
    let mut calls = 0;
    let inv = invoke_with_retry(
        || {
            calls += 1;
            cfg.clone()
        },
        Some(NO_WAIT),
        |_| false,
    )
    .unwrap();
    assert_eq!((calls, inv.retries), (1, 0));

    // Generic invoke_through_throttles works for PromptResult too
    let mut p1 = PromptResult::new("");
    p1.refusal = Some(CliRefusal::new(RefusalKind::Throttle, "429"));
    let p2 = PromptResult::new(r#"{"mode":"verdict","passed":true}"#);
    let mut pq = VecDeque::from([p1, p2]);
    let runs = invoke_through_throttles(
        || pq.pop_front().unwrap(),
        |pr| pr.refusal.as_ref(),
        Some(NO_WAIT),
        |_| false,
    )
    .unwrap();
    assert_eq!(runs.len(), 2);
    assert!(runs.last().unwrap().text.contains("passed"));
}

#[test]
fn fail_fast_streak_and_edge_cases() {
    use caliper_core::Outcome;
    use caliper_domain::FailFastStreak;

    // Overflowing exponent saturates cleanly to +inf.
    let policy = RetryPolicy::default();
    assert!(policy.delay_for_with_sample(1024, 0.0).is_infinite());

    // Empty spending-cap message keeps prefix cleanly.
    let mut empty_cap = base_result("");
    empty_cap.refusal = Some(CliRefusal::new(RefusalKind::SpendingCap, ""));
    let err = invoke_with_retry(|| empty_cap.clone(), Some(NO_WAIT), |_| false).unwrap_err();
    assert!(err.0.contains("Provider spending cap"));

    // Disabled threshold (0) never trips.
    let mut disabled = FailFastStreak::new(0);
    assert_eq!(disabled.threshold(), 0);
    assert!(!disabled.record(Outcome::InfraError));
    assert!(!disabled.is_tripped());

    // Threshold 2 counts InfraError/Timeout, ignores JudgeError, resets on Pass.
    let mut ff = FailFastStreak::new(2);
    assert_eq!((ff.threshold(), ff.streak()), (2, 0));
    assert!(!ff.record(Outcome::InfraError));
    assert_eq!(ff.streak(), 1);
    assert!(!ff.record(Outcome::JudgeError));
    assert_eq!(ff.streak(), 1);
    assert!(!ff.record(Outcome::Pass));
    assert_eq!(ff.streak(), 0);
    assert!(!ff.record(Outcome::Timeout));
    assert!(ff.record(Outcome::InfraError));
    assert!(ff.is_tripped());
}
