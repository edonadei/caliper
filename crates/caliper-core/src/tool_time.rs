//! Tool-time validation and wall-clock interval merging (docs/adr/0050).

use indexmap::IndexMap;

/// Return `Some(val)` when `val` is a finite floating-point number, else `None`.
pub fn finite_number(val: f64) -> Option<f64> {
    if val.is_finite() {
        Some(val)
    } else {
        None
    }
}

/// Extract a finite number from a JSON value, rejecting booleans, strings, nulls, etc.
pub fn finite_number_json(val: &serde_json::Value) -> Option<f64> {
    match val {
        serde_json::Value::Number(num) => num.as_f64().and_then(finite_number),
        _ => None,
    }
}

/// Return `Some(secs)` when `val` is finite and `>= 0.0`, normalizing `-0.0` to `+0.0`.
pub fn valid_seconds(val: f64) -> Option<f64> {
    let num = finite_number(val)?;
    if num >= 0.0 {
        Some(if num == 0.0 { 0.0 } else { num })
    } else {
        None
    }
}

/// Extract a valid non-negative duration in seconds from a JSON value.
pub fn valid_seconds_json(val: &serde_json::Value) -> Option<f64> {
    finite_number_json(val).and_then(valid_seconds)
}

/// Compute the wall-clock union length of `[start, end]` intervals (docs/adr/0050).
///
/// Non-finite endpoints and intervals with `end <= start` are skipped.
pub fn merge_intervals<I>(intervals: I) -> f64
where
    I: IntoIterator<Item = (f64, f64)>,
{
    let mut spans: Vec<(f64, f64)> = intervals
        .into_iter()
        .map(|(a, b)| match (finite_number(a), finite_number(b)) {
            (Some(lo), Some(hi)) if hi > lo => (lo, hi),
            _ => (f64::INFINITY, f64::INFINITY),
        })
        .collect();
    merge_intervals_spans(&mut spans)
}

fn merge_intervals_spans(spans: &mut [(f64, f64)]) -> f64 {
    if spans.is_empty() {
        return 0.0;
    }

    let cmp_span = |(lo_a, hi_a): &(f64, f64), (lo_b, hi_b): &(f64, f64)| {
        lo_a.total_cmp(lo_b).then_with(|| hi_a.total_cmp(hi_b))
    };
    for i in 1..spans.len() {
        let mut j = i;
        while j > 0 && cmp_span(&spans[j - 1], &spans[j]).is_gt() {
            spans.swap(j - 1, j);
            j -= 1;
        }
    }

    if !spans[0].0.is_finite() {
        return 0.0;
    }

    let mut total = 0.0;
    let (mut cur_lo, mut cur_hi) = spans[0];
    for &(lo, hi) in &spans[1..] {
        if !lo.is_finite() {
            break;
        }
        if lo <= cur_hi {
            cur_hi = cur_hi.max(hi);
        } else {
            total += cur_hi - cur_lo;
            cur_lo = lo;
            cur_hi = hi;
        }
    }
    total + (cur_hi - cur_lo)
}

/// Live tracker for in-flight tool calls and top-level wall-clock tool intervals.
///
/// Streaming harnesses record tool starts (`start`) and completions (`finish`),
/// optionally closing in-flight tools at process timeout (`close_pending`),
/// then compute the merged top-level wall-clock union via `finalize`.
#[derive(Debug, Clone, Default)]
pub struct ToolTimer {
    pending: IndexMap<String, (Option<f64>, Option<usize>, bool)>,
    top_intervals: Vec<(f64, f64)>,
    seen_top: bool,
}

impl ToolTimer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the start of a tool call.
    ///
    /// First-seen semantics (`entry().or_insert`) match Python `pending.setdefault`.
    pub fn start(
        &mut self,
        id: impl Into<String>,
        start_ts: Option<f64>,
        turn_index: Option<usize>,
        is_top: bool,
    ) {
        self.seen_top |= is_top;
        let id = id.into();
        if !id.is_empty() {
            let ts = start_ts.and_then(finite_number);
            self.pending.entry(id).or_insert((ts, turn_index, is_top));
        }
    }

    /// Mark that a top-level tool call was seen even if it carried no call id.
    pub fn mark_top_seen(&mut self) {
        self.seen_top = true;
    }

    /// Complete an in-flight tool call by `id`, returning `(turn_index, duration_seconds)`
    /// if both start and end timestamps were valid and `end >= start`.
    pub fn finish(&mut self, id: &str, end_ts: Option<f64>) -> Option<(Option<usize>, f64)> {
        let (start, turn_index, is_top) = self.pending.shift_remove(id)?;
        let start = start?;
        let end = end_ts.and_then(finite_number)?;
        if end < start {
            return None;
        }
        let dur = valid_seconds(end - start)?;
        if is_top {
            self.top_intervals.push((start, end));
        }
        Some((turn_index, dur))
    }

    /// Directly record a completed top-level interval `[start, end]`.
    pub fn record_interval(&mut self, start: f64, end: f64) {
        if let (Some(lo), Some(hi)) = (finite_number(start), finite_number(end)) {
            if hi >= lo {
                self.seen_top = true;
                self.top_intervals.push((lo, hi));
            }
        }
    }

    /// Close all remaining in-flight tool calls at `end_ts` (e.g. `end_monotonic` on timeout).
    ///
    /// Returns `(turn_index, duration_seconds)` for every closed call with valid bounds.
    pub fn close_pending(&mut self, end_ts: f64) -> Vec<(Option<usize>, f64)> {
        let Some(end) = finite_number(end_ts) else {
            return Vec::new();
        };
        let mut closed = Vec::new();
        for (_, (start, turn_index, is_top)) in self.pending.drain(..) {
            if let Some(s) = start {
                if end >= s {
                    if let Some(dur) = valid_seconds(end - s) {
                        if is_top {
                            self.top_intervals.push((s, end));
                        }
                        closed.push((turn_index, dur));
                    }
                }
            }
        }
        closed
    }

    /// Whether any top-level tool call has been observed.
    pub fn seen_top(&self) -> bool {
        self.seen_top
    }

    /// Whether any top-level intervals have been recorded.
    pub fn has_intervals(&self) -> bool {
        !self.top_intervals.is_empty()
    }

    /// Recorded top-level intervals.
    pub fn intervals(&self) -> &[(f64, f64)] {
        &self.top_intervals
    }

    /// Number of tool calls currently in flight.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Merged wall-clock tool time over recorded top-level intervals, or `None` if none recorded.
    pub fn total_seconds(&self) -> Option<f64> {
        if self.top_intervals.is_empty() {
            None
        } else {
            Some(merge_intervals(self.top_intervals.iter().copied()))
        }
    }

    /// Finalize attempt `tool_seconds` per ADR 0050:
    /// - `Some(merged)` if any top-level intervals were measured;
    /// - `Some(0.0)` if no top-level tools occurred on an `ok` timed stream;
    /// - `None` otherwise (unmeasured).
    pub fn finalize(&self, stream_timed: bool, ok: bool) -> Option<f64> {
        if !self.top_intervals.is_empty() {
            Some(merge_intervals(self.top_intervals.iter().copied()))
        } else if !self.seen_top && stream_timed && ok {
            Some(0.0)
        } else {
            None
        }
    }
}
