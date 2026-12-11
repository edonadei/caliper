//! Opt-out anonymous command counts (docs/adr/0042-usage-telemetry-is-opt-out-after-a-notice.md).

use std::fs;
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use caliper_core::{config_home, VALID_BACKENDS};
use serde_json::{json, Value};

/// Public ingestion-only PostHog project token; never put a personal API key here.
pub const POSTHOG_PROJECT_TOKEN: &str = "phc_oBpkgiYCN3XSHrA6VxgFpgaTzYhQkLhLPpKRJt2RLgrG";

/// Allowed PostHog capture hosts (EU Cloud and US Cloud).
pub const POSTHOG_HOSTS: &[&str] = &["https://eu.i.posthog.com", "https://us.i.posthog.com"];

/// Maximum time a command waits for background telemetry delivery after preparing the payload.
pub const DELIVERY_BUDGET_SECONDS: f64 = 0.2;

/// Product commands that may emit a telemetry event.
pub const COMMANDS: &[&str] = &[
    "run", "report", "compare", "list", "validate", "login", "logout",
];

/// One-time notice printed to stderr on the first product command with no saved preference.
pub const NOTICE: &str = "Caliper collects anonymous usage metrics: the command, Caliper version, OS family, backend, outcome and a duration bucket. No prompts, outputs, paths, skill or model names, arguments or IDs are sent. Nothing was sent for this command.\nOpt out with `caliper telemetry disable` or CALIPER_TELEMETRY_DISABLED=1. Details: https://github.com/edonadei/caliper/blob/main/docs/telemetry.md";

/// Shared anonymous distinct ID used by every Caliper installation.
pub const DISTINCT_ID: &str = "caliper-anonymous";

/// PostHog event name emitted on command completion.
pub const EVENT_NAME: &str = "caliper_command_completed";

/// Constant HTTP User-Agent sent with telemetry events.
pub const USER_AGENT: &str = "caliper-telemetry/1";

/// PostHog capture endpoint path.
pub const CAPTURE_PATH: &str = "/i/v0/e/";

/// Delivery callback hook used by [`record`] and tests to capture or transport events.
pub type DeliveryFn = Box<dyn FnOnce(String, Vec<u8>) + Send + 'static>;

fn is_truthy_flag(val: Option<&str>) -> bool {
    let norm = val.unwrap_or("").trim().to_ascii_lowercase();
    !matches!(norm.as_str(), "" | "0" | "false" | "no")
}

fn is_valid_token(token: &str) -> bool {
    let Some(rest) = token.strip_prefix("phc_") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Read the saved telemetry preference from the given config directory.
///
/// Returns `None` if `telemetry.json` does not exist yet, `Some(true)` only when the file
/// contains a JSON object with `"enabled": true`, and `Some(false)` for any other value or
/// unreadable/malformed file.
pub fn preference_in(dir: &Path) -> Option<bool> {
    let path = dir.join("telemetry.json");
    let raw = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(false),
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(val) => val,
        Err(_) => return Some(false),
    };
    let enabled = parsed
        .as_object()
        .and_then(|map| map.get("enabled"))
        .and_then(Value::as_bool)
        == Some(true);
    Some(enabled)
}

/// Read the saved telemetry preference from Caliper's per-user config directory.
pub fn preference() -> Option<bool> {
    preference_in(&config_home())
}

/// Atomically persist `{"enabled": value}` to `telemetry.json` in `dir`.
pub fn set_enabled_in(dir: &Path, value: bool) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let body = serde_json::to_string(&json!({ "enabled": value }))
        .map_err(|err| io::Error::other(err.to_string()))?;
    tmp.write_all(body.as_bytes())?;
    tmp.flush()?;
    tmp.persist(dir.join("telemetry.json"))
        .map_err(|err| err.error)?;
    Ok(())
}

/// Atomically persist `{"enabled": value}` in Caliper's per-user config directory.
pub fn set_enabled(value: bool) -> io::Result<()> {
    set_enabled_in(&config_home(), value)
}

/// Return `true` when running in a CI environment (`CI` set to anything except `0`/`false`/`no`).
pub fn in_ci() -> bool {
    is_truthy_flag(std::env::var("CI").ok().as_deref())
}

/// Return `true` when `CALIPER_TELEMETRY_DISABLED` (any non-empty value) or `DO_NOT_TRACK`
/// (anything except `0`/`false`/`no`) disables telemetry.
pub fn forced_off() -> bool {
    let disabled = std::env::var("CALIPER_TELEMETRY_DISABLED")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let dnt = is_truthy_flag(std::env::var("DO_NOT_TRACK").ok().as_deref());
    disabled || dnt
}

/// Resolve and validate the telemetry destination `(host, token)` from explicit overrides.
///
/// Mirrors `os.getenv(key, default)`: `None` uses the built-in default, while `Some("")`
/// overrides with an empty string and fails closed (`None`).
pub fn destination_from(
    host_override: Option<&str>,
    token_override: Option<&str>,
) -> Option<(String, String)> {
    let token = token_override.unwrap_or(POSTHOG_PROJECT_TOKEN);
    let host = host_override.unwrap_or(POSTHOG_HOSTS[1]);
    if !POSTHOG_HOSTS.contains(&host) || !is_valid_token(token) {
        return None;
    }
    let bare_host = host.strip_prefix("https://")?.to_string();
    Some((bare_host, token.to_string()))
}

/// Resolve and validate `(host, token)` from environment overrides and built-in defaults.
pub fn destination() -> Option<(String, String)> {
    let host_env = std::env::var("CALIPER_TELEMETRY_HOST").ok();
    let token_env = std::env::var("CALIPER_TELEMETRY_PROJECT_TOKEN").ok();
    destination_from(host_env.as_deref(), token_env.as_deref())
}

/// Bucket an execution duration into one of the five fixed telemetry intervals.
///
/// Lower bounds are inclusive and upper bounds exclusive.
pub fn duration_bucket(seconds: f64) -> &'static str {
    if seconds < 1.0 {
        "lt_1s"
    } else if seconds < 10.0 {
        "1s_10s"
    } else if seconds < 60.0 {
        "10s_60s"
    } else if seconds < 600.0 {
        "1m_10m"
    } else {
        "ge_10m"
    }
}

/// Map a Rust `std::env::consts::OS` identifier to the telemetry `os_family` enum.
pub fn os_family_for(os: &str) -> &'static str {
    match os {
        "macos" => "macos",
        "windows" => "windows",
        "linux" => "linux",
        _ => "other",
    }
}

/// Return the normalized `os_family` for the current platform.
pub fn os_family() -> &'static str {
    os_family_for(std::env::consts::OS)
}

/// Map a Caliper CLI exit code to its telemetry outcome label.
pub fn outcome_from_exit_code(code: i32) -> &'static str {
    match code {
        0 => "success",
        1 => "bad_input",
        2 => "cannot_run",
        3 => "bar_not_met",
        130 => "interrupted",
        _ => "error",
    }
}

/// Validate a Caliper version string against the release pattern, discarding local labels.
///
/// Matches `^\d{1,5}\.\d{1,5}\.\d{1,5}(?:(?:a|b|rc)\d{1,5})?$`; anything else becomes `"unknown"`.
pub fn sanitize_version(raw: &str) -> String {
    if is_release_version(raw) {
        raw.to_string()
    } else {
        "unknown".to_string()
    }
}

fn is_release_version(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;

    let read_digits = |idx: &mut usize| -> bool {
        let start = *idx;
        while *idx < bytes.len() && bytes[*idx].is_ascii_digit() {
            *idx += 1;
        }
        let len = *idx - start;
        (1..=5).contains(&len)
    };

    if !read_digits(&mut i) || i >= bytes.len() || bytes[i] != b'.' {
        return false;
    }
    i += 1;
    if !read_digits(&mut i) || i >= bytes.len() || bytes[i] != b'.' {
        return false;
    }
    i += 1;
    if !read_digits(&mut i) {
        return false;
    }
    if i == bytes.len() {
        return true;
    }
    if bytes[i] == b'a' || bytes[i] == b'b' {
        i += 1;
    } else if bytes[i..].starts_with(b"rc") {
        i += 2;
    } else {
        return false;
    }
    read_digits(&mut i) && i == bytes.len()
}

/// Allow-list `backend` strictly to registered canonical backend names on `run` commands.
pub fn sanitize_backend(command: &str, backend: Option<&str>) -> Option<&'static str> {
    if command != "run" {
        return None;
    }
    let name = backend?;
    VALID_BACKENDS.iter().copied().find(|&valid| valid == name)
}

/// Build the exact anonymous PostHog capture payload.
///
/// Contains only the fixed privacy-safe fields; never includes paths, models, prompts,
/// outputs, errors, arguments, or installation identifiers.
pub fn build_payload(
    api_key: &str,
    command: &str,
    outcome: &str,
    seconds: f64,
    backend: Option<&str>,
    caliper_version: Option<&str>,
) -> Value {
    let ver = sanitize_version(caliper_version.unwrap_or(env!("CARGO_PKG_VERSION")));
    let clean_backend = sanitize_backend(command, backend);
    json!({
        "api_key": api_key,
        "event": EVENT_NAME,
        "distinct_id": DISTINCT_ID,
        "properties": {
            "schema_version": 1,
            "$process_person_profile": false,
            "$geoip_disable": true,
            "$ip": "0.0.0.0",
            "command": command,
            "caliper_version": ver,
            "os_family": os_family(),
            "backend": clean_backend,
            "outcome": outcome,
            "duration_bucket": duration_bucket(seconds),
        }
    })
}

/// Perform a single POST to `url` with fixed headers, zero redirects, and bounded timeout.
///
/// Silently ignores all transport and HTTP status errors.
pub fn post_to_url(url: &str, body: &[u8], timeout: Duration) {
    let agent = ureq::AgentBuilder::new()
        .timeout(timeout)
        .redirects(0)
        .build();
    let _ = agent
        .post(url)
        .set("Content-Type", "application/json")
        .set("User-Agent", USER_AGENT)
        .send_bytes(body);
}

fn post_default(host: &str, body: &[u8]) {
    let url = format!("https://{host}{CAPTURE_PATH}");
    post_to_url(&url, body, Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS));
}

/// Injectable execution context for deterministic, offline testing of [`record_with`].
pub struct RecordContext<'a> {
    pub config_dir: &'a Path,
    pub forced_off: bool,
    pub in_ci: bool,
    pub destination: Option<(String, String)>,
    pub caliper_version: Option<&'a str>,
    pub budget: Duration,
    pub notice_writer: &'a mut dyn Write,
}

/// Emit one anonymous command event using explicit configuration and optional custom sender.
///
/// Never panics and never surfaces errors to callers.
pub fn record_with(
    ctx: &mut RecordContext<'_>,
    command: &str,
    outcome: &str,
    seconds: f64,
    backend: Option<&str>,
    sender: Option<DeliveryFn>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !COMMANDS.contains(&command) || ctx.forced_off {
            return;
        }
        let saved = preference_in(ctx.config_dir);
        if saved.is_none() && !ctx.in_ci {
            let _ = writeln!(ctx.notice_writer, "{NOTICE}");
            let _ = set_enabled_in(ctx.config_dir, true);
        }
        if saved != Some(true) {
            return;
        }
        let Some((host, token)) = ctx.destination.clone() else {
            return;
        };
        let payload = build_payload(
            &token,
            command,
            outcome,
            seconds,
            backend,
            ctx.caliper_version,
        );
        let Ok(body) = serde_json::to_vec(&payload) else {
            return;
        };
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let spawn = thread::Builder::new()
            .name("caliper-telemetry".to_string())
            .spawn(move || {
                let _ = catch_unwind(AssertUnwindSafe(move || match sender {
                    Some(func) => func(host, body),
                    None => post_default(&host, &body),
                }));
                let _ = tx.send(());
            });
        if spawn.is_ok() && outcome != "interrupted" {
            let _ = rx.recv_timeout(ctx.budget);
        }
    }));
}

/// Emit one anonymous command event with a bounded 200ms wait, never altering CLI exit.
///
/// On the first product command without a saved preference (outside CI), prints [`NOTICE`]
/// to stderr, records `{"enabled": true}`, and sends nothing for this invocation.
pub fn record(
    command: &str,
    outcome: &str,
    seconds: f64,
    backend: Option<&str>,
    sender: Option<DeliveryFn>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let dir = config_home();
        let mut stderr = io::stderr();
        let mut ctx = RecordContext {
            config_dir: &dir,
            forced_off: forced_off(),
            in_ci: in_ci(),
            destination: destination(),
            caliper_version: None,
            budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
            notice_writer: &mut stderr,
        };
        record_with(&mut ctx, command, outcome, seconds, backend, sender);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_version_regex_parity() {
        assert_eq!(sanitize_version("0.26.0"), "0.26.0");
        assert_eq!(sanitize_version("1.2.3a1"), "1.2.3a1");
        assert_eq!(sanitize_version("1.2.3b12"), "1.2.3b12");
        assert_eq!(sanitize_version("1.2.3rc4"), "1.2.3rc4");
        assert_eq!(sanitize_version("0.21.0+private.customer"), "unknown");
        assert_eq!(sanitize_version("0.21.0-dev"), "unknown");
        assert_eq!(sanitize_version("123456.0.0"), "unknown");
        assert_eq!(sanitize_version("0.1"), "unknown");
        assert_eq!(sanitize_version(""), "unknown");
    }

    #[test]
    fn duration_buckets_boundaries() {
        assert_eq!(duration_bucket(0.0), "lt_1s");
        assert_eq!(duration_bucket(0.999), "lt_1s");
        assert_eq!(duration_bucket(1.0), "1s_10s");
        assert_eq!(duration_bucket(9.999), "1s_10s");
        assert_eq!(duration_bucket(10.0), "10s_60s");
        assert_eq!(duration_bucket(59.999), "10s_60s");
        assert_eq!(duration_bucket(60.0), "1m_10m");
        assert_eq!(duration_bucket(599.999), "1m_10m");
        assert_eq!(duration_bucket(600.0), "ge_10m");
        assert_eq!(duration_bucket(3600.0), "ge_10m");
    }

    #[test]
    fn os_family_mapping() {
        assert_eq!(os_family_for("macos"), "macos");
        assert_eq!(os_family_for("windows"), "windows");
        assert_eq!(os_family_for("linux"), "linux");
        assert_eq!(os_family_for("freebsd"), "other");
    }

    #[test]
    fn exit_code_outcome_mapping() {
        assert_eq!(outcome_from_exit_code(0), "success");
        assert_eq!(outcome_from_exit_code(1), "bad_input");
        assert_eq!(outcome_from_exit_code(2), "cannot_run");
        assert_eq!(outcome_from_exit_code(3), "bar_not_met");
        assert_eq!(outcome_from_exit_code(130), "interrupted");
        assert_eq!(outcome_from_exit_code(42), "error");
    }
}
