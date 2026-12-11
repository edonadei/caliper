//! Retry throttled invocations and fold them into one attempt (docs/adr/0019, docs/adr/0030).

use caliper_core::{AttemptResult, CliRefusal, Outcome, RefusalKind, TokenUsage};
#[cfg(not(kani))]
use rand::Rng;
use thiserror::Error;

use crate::refusal::truncate_chars;

const CAP_MESSAGE_LIMIT: usize = 300;
const CAP_MESSAGE_PREFIX: &str = "Provider spending cap or usage limit reached:\n\n  ";

/// Account budget exhausted — fatal for the run, not retried.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct SpendingCapReached(pub String);

/// Backoff configuration for retrying throttled invocations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetryPolicy {
    pub max_retries: usize,
    pub base_delay_seconds: f64,
    pub jitter: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 2,
            base_delay_seconds: 2.0,
            jitter: 0.25,
        }
    }
}

impl RetryPolicy {
    pub fn new(max_retries: usize, base_delay_seconds: f64, jitter: f64) -> Self {
        Self {
            max_retries,
            base_delay_seconds,
            jitter,
        }
    }

    /// Compute jittered exponential backoff delay in seconds for `retry_index` (0-based).
    pub fn delay_for(&self, retry_index: usize) -> f64 {
        if self.jitter == 0.0 || self.base_delay_seconds == 0.0 {
            return self.delay_for_with_sample(retry_index, 0.0);
        }
        #[cfg(not(kani))]
        let sample: f64 = rand::thread_rng().gen();
        #[cfg(kani)]
        let sample: f64 = {
            let num: u8 = kani::any();
            kani::assume(num < 64);
            f64::from(num) / 64.0
        };
        self.delay_for_with_sample(retry_index, sample)
    }

    /// Deterministic backoff delay for a unit sample in `[0.0, 1.0)`.
    pub fn delay_for_with_sample(&self, retry_index: usize, sample: f64) -> f64 {
        let scale = pow2_f64(retry_index);
        let base = self.base_delay_seconds * scale;
        if self.jitter == 0.0 || sample == 0.0 {
            return base;
        }
        base * (1.0 + sample * self.jitter)
    }
}

/// Exact IEEE 754 `2.0^exp` without calling libm `powi` (bit-exact for all `usize` exponents).
#[inline]
fn pow2_f64(exp: usize) -> f64 {
    if exp >= 1024 {
        f64::INFINITY
    } else {
        f64::from_bits(((1023 + exp) as u64) << 52)
    }
}

/// Folded outcome of an invocation sequence alongside the number of retries performed.
#[derive(Debug, Clone, PartialEq)]
pub struct RetriedInvocation {
    pub result: AttemptResult,
    pub retries: usize,
}

/// Fold retried invocations: last status, non-salvaged prior turns, summed cost/time.
///
/// # Panics
/// Panics if `runs` is empty.
pub fn merge(runs: &[AttemptResult]) -> AttemptResult {
    assert!(
        !runs.is_empty(),
        "merge requires at least one AttemptResult"
    );
    if runs.len() == 1 {
        return runs[0].clone();
    }

    let last = runs.last().expect("runs is non-empty");
    let mut transcript = Vec::new();
    for run in &runs[..runs.len() - 1] {
        if !run.salvaged {
            transcript.extend(run.transcript.iter().cloned());
        }
    }
    transcript.extend(last.transcript.iter().cloned());

    let duration_seconds: f64 = runs.iter().map(|r| r.duration_seconds).sum();
    let mut tool_sum = 0.0;
    let mut any_tool = false;
    for run in runs {
        if let Some(secs) = run.tool_seconds {
            tool_sum += secs;
            any_tool = true;
        }
    }
    let tool_seconds = any_tool.then_some(tool_sum);
    let usage = TokenUsage::merge(runs.iter().map(|r| r.usage.as_ref()));

    let mut merged = last.clone();
    merged.transcript = transcript;
    merged.duration_seconds = duration_seconds;
    merged.tool_seconds = tool_seconds;
    merged.usage = usage;
    merged
}

fn format_spending_cap_message(message: &str) -> String {
    let tail = truncate_chars(message, CAP_MESSAGE_LIMIT);
    if tail.is_empty() {
        return String::from(CAP_MESSAGE_PREFIX);
    }
    let mut msg = String::with_capacity(CAP_MESSAGE_PREFIX.len() + tail.len());
    msg.push_str(CAP_MESSAGE_PREFIX);
    msg.push_str(tail);
    msg
}

/// Invoke `invoke` repeatedly through throttles, aborting immediately on a spending cap.
///
/// `sleep_unless_stopped` waits for the given delay in seconds and returns `true` if a stop
/// interrupted the wait (in which case retrying stops immediately).
pub fn invoke_through_throttles<T, I, R, S>(
    mut invoke: I,
    refusal_of: R,
    policy: Option<RetryPolicy>,
    mut sleep_unless_stopped: S,
) -> Result<Vec<T>, SpendingCapReached>
where
    I: FnMut() -> T,
    R: Fn(&T) -> Option<&CliRefusal>,
    S: FnMut(f64) -> bool,
{
    let policy = policy.unwrap_or_default();
    let mut runs = Vec::with_capacity(policy.max_retries + 1);
    let cap_msg = run_throttle_loop(
        policy,
        &mut || {
            let result = invoke();
            let kind = refusal_of(&result).map(|r| r.kind);
            runs.push(result);
            kind
        },
        &mut sleep_unless_stopped,
    );
    if cap_msg {
        let msg = runs
            .last()
            .and_then(&refusal_of)
            .map(|r| r.message.as_str())
            .unwrap_or("");
        return Err(SpendingCapReached(format_spending_cap_message(msg)));
    }
    Ok(runs)
}

fn run_throttle_loop(
    policy: RetryPolicy,
    step: &mut dyn FnMut() -> Option<RefusalKind>,
    sleep_unless_stopped: &mut dyn FnMut(f64) -> bool,
) -> bool {
    for attempt in 0..=policy.max_retries {
        match step() {
            Some(RefusalKind::SpendingCap) => return true,
            Some(RefusalKind::Throttle) => {
                if attempt < policy.max_retries && sleep_unless_stopped(policy.delay_for(attempt)) {
                    break;
                }
            }
            _ => break,
        }
    }
    false
}

/// Run an attempt invocation with throttle retries and fold all spawns into one [`RetriedInvocation`].
pub fn invoke_with_retry<I, S>(
    invoke: I,
    policy: Option<RetryPolicy>,
    sleep_unless_stopped: S,
) -> Result<RetriedInvocation, SpendingCapReached>
where
    I: FnMut() -> AttemptResult,
    S: FnMut(f64) -> bool,
{
    let runs = invoke_through_throttles(
        invoke,
        |res| {
            if res.timed_out {
                None
            } else {
                res.refusal.as_ref()
            }
        },
        policy,
        sleep_unless_stopped,
    )?;
    let retries = runs.len().saturating_sub(1);
    Ok(RetriedInvocation {
        result: merge(&runs),
        retries,
    })
}

/// Per-task `--fail-fast N` streak machine (`docs/results.md`, `docs/adr/0019`).
///
/// Counts consecutive `InfraError` or `Timeout` *attempts* (not inner retry spawns).
/// `JudgeError` leaves the streak unchanged; non-noise outcomes reset it to zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailFastStreak {
    threshold: usize,
    streak: usize,
}

impl FailFastStreak {
    /// Create a fail-fast tracker; `threshold == 0` disables early stopping.
    pub const fn new(threshold: usize) -> Self {
        Self {
            threshold,
            streak: 0,
        }
    }

    pub const fn threshold(&self) -> usize {
        self.threshold
    }

    pub const fn streak(&self) -> usize {
        self.streak
    }

    pub const fn is_tripped(&self) -> bool {
        self.threshold > 0 && self.streak >= self.threshold
    }

    /// Record one completed attempt's outcome and return whether the task must stop early.
    pub fn record(&mut self, outcome: Outcome) -> bool {
        match outcome {
            Outcome::InfraError | Outcome::Timeout => {
                self.streak = self.streak.saturating_add(1);
            }
            Outcome::JudgeError => {}
            Outcome::Pass | Outcome::TaskFail | Outcome::Cheat | Outcome::NotChecked => {
                self.streak = 0;
            }
        }
        self.is_tripped()
    }
}
