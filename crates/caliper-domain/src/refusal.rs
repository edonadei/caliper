//! CLI refusals: the agent's CLI declining to run (docs/CONTEXT.md → CLI refusal, docs/adr/0030).

use std::sync::OnceLock;

pub use caliper_core::{CliRefusal, ConfigSignal, RefusalKind, SignalMarkers, AUTH_MARKERS};
use regex::Regex;
use serde_json::Value;

const TRUNCATE_LIMIT: usize = 1000;

fn cap_signals() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)spending cap|quota (?:exceeded|reached)|usage[ _]limit")
            .expect("valid cap signal regex")
    })
}

fn throttle_signals() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)rate.?limit|\b429\b|overloaded|too many requests|service unavailable|\b503\b|\b529\b",
        )
        .expect("valid throttle signal regex")
    })
}

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> &str {
    // Every UTF-8 character is at least 1 byte, so len <= max_chars guarantees <= max_chars chars.
    if s.len() <= max_chars {
        return s;
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

fn collect_json_strings<'a>(val: &'a Value, out: &mut Vec<&'a str>) {
    match val {
        Value::String(s) => out.push(s.as_str()),
        Value::Object(map) => {
            for v in map.values() {
                collect_json_strings(v, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_json_strings(item, out);
            }
        }
        _ => {}
    }
}

/// Optional structural diagnosis callback invoked after cap/throttle checks.
pub type DiagnoseFn<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Classify CLI-authored refusal text in priority order (docs/adr/0030):
/// 1. `SpendingCap` (extracting matching line / nested JSON string value)
/// 2. `Throttle` (truncated to 1000 characters)
/// 3. Optional structural `diagnose` callback -> `Config`
/// 4. Backend `config_signals` (DOTALL regex or lowercased substring list, `{text}` substitution)
pub fn classify(
    cli_text: &str,
    config_signals: &[ConfigSignal],
    diagnose: Option<DiagnoseFn<'_>>,
) -> Option<CliRefusal> {
    let text = cli_text.trim();
    if text.is_empty() {
        return None;
    }

    let cap = cap_signals();
    if cap.is_match(text) {
        let mut lines = text.lines();
        let first = lines.next().unwrap_or(text);
        let mut chosen = std::iter::once(first)
            .chain(lines)
            .find(|ln| cap.is_match(ln))
            .unwrap_or(first)
            .to_string();

        if let Ok(parsed) = serde_json::from_str::<Value>(&chosen) {
            let mut vals = Vec::new();
            collect_json_strings(&parsed, &mut vals);
            if let Some(hit) = vals.into_iter().find(|s| cap.is_match(s)) {
                chosen = hit.to_string();
            }
        }
        return Some(CliRefusal::new(RefusalKind::SpendingCap, chosen));
    }

    if throttle_signals().is_match(text) {
        return Some(CliRefusal::new(
            RefusalKind::Throttle,
            truncate_chars(text, TRUNCATE_LIMIT),
        ));
    }

    if let Some(diag_fn) = diagnose {
        if let Some(diagnosis) = diag_fn(text) {
            if !diagnosis.is_empty() {
                return Some(CliRefusal::new(RefusalKind::Config, diagnosis));
            }
        }
    }

    let low = text.to_lowercase();
    for sig in config_signals {
        let matched = match &sig.markers {
            SignalMarkers::Regex(pattern) => fancy_regex::Regex::new(&format!("(?s:{pattern})"))
                .ok()
                .and_then(|re| re.is_match(&low).ok())
                .unwrap_or(false),
            SignalMarkers::Substrings(parts) => parts.iter().any(|p| low.contains(p.as_str())),
        };
        if matched {
            let diag = sig
                .diagnosis
                .replace("{text}", truncate_chars(text, TRUNCATE_LIMIT));
            return Some(CliRefusal::with_login(RefusalKind::Config, diag, sig.login));
        }
    }

    None
}
