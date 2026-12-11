//! Comprehensive tests for `caliper_cli::telemetry` covering consent, privacy, and delivery.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use caliper_cli::telemetry::{
    build_payload, destination_from, duration_bucket, forced_off, in_ci, os_family, post_to_url,
    preference_in, record_with, set_enabled_in, DeliveryFn, RecordContext, CAPTURE_PATH, COMMANDS,
    DELIVERY_BUDGET_SECONDS, DISTINCT_ID, EVENT_NAME, NOTICE, POSTHOG_HOSTS, POSTHOG_PROJECT_TOKEN,
    USER_AGENT,
};
use caliper_core::VALID_BACKENDS;
use serde_json::{json, Value};

static ENV_LOCK: Mutex<()> = Mutex::new(());

type CapturedDeliveries = Arc<Mutex<Vec<(String, Value)>>>;

fn capture_sender() -> (CapturedDeliveries, DeliveryFn) {
    let sent: CapturedDeliveries = Arc::new(Mutex::new(Vec::new()));
    let cloned = Arc::clone(&sent);
    let sender: DeliveryFn = Box::new(move |host, body| {
        let parsed: Value = serde_json::from_slice(&body).expect("valid JSON telemetry body");
        cloned.lock().unwrap().push((host, parsed));
    });
    (sent, sender)
}

#[test]
fn first_run_shows_notice_and_sends_nothing_then_collects() {
    let dir = tempfile::tempdir().unwrap();
    let pref_path = dir.path().join("telemetry.json");
    assert_eq!(preference_in(dir.path()), None);
    assert!(!pref_path.exists());

    // First command: prints NOTICE, writes {"enabled": true}, sends NOTHING.
    let (sent1, sender1) = capture_sender();
    let mut notice1 = Vec::new();
    let mut ctx1 = RecordContext {
        config_dir: dir.path(),
        forced_off: false,
        in_ci: false,
        destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
        caliper_version: Some("0.26.0"),
        budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
        notice_writer: &mut notice1,
    };
    record_with(&mut ctx1, "validate", "bad_input", 0.4, None, Some(sender1));

    let notice_str = String::from_utf8(notice1).unwrap();
    assert!(notice_str.contains(NOTICE));
    assert!(sent1.lock().unwrap().is_empty());
    let saved: Value = serde_json::from_str(&fs::read_to_string(&pref_path).unwrap()).unwrap();
    assert_eq!(saved, json!({ "enabled": true }));

    // Second command: no notice, sends 1 event.
    let (sent2, sender2) = capture_sender();
    let mut notice2 = Vec::new();
    let mut ctx2 = RecordContext {
        config_dir: dir.path(),
        forced_off: false,
        in_ci: false,
        destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
        caliper_version: Some("0.26.0"),
        budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
        notice_writer: &mut notice2,
    };
    record_with(&mut ctx2, "validate", "bad_input", 0.4, None, Some(sender2));

    assert!(notice2.is_empty());
    assert_eq!(sent2.lock().unwrap().len(), 1);
}

#[test]
fn disable_before_first_command_never_shows_notice_or_sends() {
    let dir = tempfile::tempdir().unwrap();
    set_enabled_in(dir.path(), false).unwrap();
    assert_eq!(preference_in(dir.path()), Some(false));

    let (sent, sender) = capture_sender();
    let mut notice = Vec::new();
    let mut ctx = RecordContext {
        config_dir: dir.path(),
        forced_off: false,
        in_ci: false,
        destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
        caliper_version: Some("0.26.0"),
        budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
        notice_writer: &mut notice,
    };
    record_with(&mut ctx, "validate", "success", 0.2, None, Some(sender));

    assert!(notice.is_empty());
    assert!(sent.lock().unwrap().is_empty());
}

#[test]
fn ci_without_saved_preference_shows_nothing_and_sends_nothing_until_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let (sent1, sender1) = capture_sender();
    let mut notice1 = Vec::new();
    let mut ctx1 = RecordContext {
        config_dir: dir.path(),
        forced_off: false,
        in_ci: true,
        destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
        caliper_version: Some("0.26.0"),
        budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
        notice_writer: &mut notice1,
    };
    record_with(&mut ctx1, "validate", "success", 0.5, None, Some(sender1));

    assert!(notice1.is_empty());
    assert!(!dir.path().join("telemetry.json").exists());
    assert!(sent1.lock().unwrap().is_empty());

    // Explicit enable in CI collects.
    set_enabled_in(dir.path(), true).unwrap();
    let (sent2, sender2) = capture_sender();
    let mut notice2 = Vec::new();
    let mut ctx2 = RecordContext {
        config_dir: dir.path(),
        forced_off: false,
        in_ci: true,
        destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
        caliper_version: Some("0.26.0"),
        budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
        notice_writer: &mut notice2,
    };
    record_with(&mut ctx2, "validate", "success", 0.5, None, Some(sender2));
    assert!(notice2.is_empty());
    assert_eq!(sent2.lock().unwrap().len(), 1);
}

#[test]
fn invalid_or_unreadable_consent_files_fail_closed_and_preserve_state() {
    let cases = [
        "invalid",
        "[]",
        "null",
        "\"enabled\"",
        r#"{"enabled": "true"}"#,
        r#"{"enabled": 1}"#,
        r#"{"enabled": false}"#,
    ];
    for contents in cases {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("telemetry.json"), contents).unwrap();
        assert_eq!(preference_in(dir.path()), Some(false), "for {contents}");

        let (sent, sender) = capture_sender();
        let mut notice = Vec::new();
        let mut ctx = RecordContext {
            config_dir: dir.path(),
            forced_off: false,
            in_ci: false,
            destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
            caliper_version: Some("0.26.0"),
            budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
            notice_writer: &mut notice,
        };
        record_with(&mut ctx, "validate", "bad_input", 0.1, None, Some(sender));
        assert!(notice.is_empty());
        assert!(sent.lock().unwrap().is_empty());
    }

    // Unreadable directory at telemetry.json is never overwritten and never shows notice.
    let dir = tempfile::tempdir().unwrap();
    let pref_dir = dir.path().join("telemetry.json");
    fs::create_dir(&pref_dir).unwrap();
    assert_eq!(preference_in(dir.path()), Some(false));
    let (sent, sender) = capture_sender();
    let mut notice = Vec::new();
    let mut ctx = RecordContext {
        config_dir: dir.path(),
        forced_off: false,
        in_ci: false,
        destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
        caliper_version: Some("0.26.0"),
        budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
        notice_writer: &mut notice,
    };
    record_with(&mut ctx, "validate", "bad_input", 0.1, None, Some(sender));
    assert!(notice.is_empty());
    assert!(pref_dir.is_dir());
    assert!(sent.lock().unwrap().is_empty());
}

#[test]
fn env_kill_switches_and_ci_semantics() {
    let _guard = ENV_LOCK.lock().unwrap();
    let saved_vars: Vec<(&str, Option<String>)> =
        ["CALIPER_TELEMETRY_DISABLED", "DO_NOT_TRACK", "CI"]
            .into_iter()
            .map(|k| (k, std::env::var(k).ok()))
            .collect();

    let clear = || {
        std::env::remove_var("CALIPER_TELEMETRY_DISABLED");
        std::env::remove_var("DO_NOT_TRACK");
        std::env::remove_var("CI");
    };

    clear();
    assert!(!forced_off());
    assert!(!in_ci());

    std::env::set_var("CALIPER_TELEMETRY_DISABLED", "1");
    assert!(forced_off());
    clear();

    std::env::set_var("DO_NOT_TRACK", "1");
    assert!(forced_off());
    std::env::set_var("DO_NOT_TRACK", "0");
    assert!(!forced_off());
    std::env::set_var("DO_NOT_TRACK", "false");
    assert!(!forced_off());
    std::env::set_var("DO_NOT_TRACK", "no");
    assert!(!forced_off());
    clear();

    std::env::set_var("CI", "true");
    assert!(in_ci());
    std::env::set_var("CI", "0");
    assert!(!in_ci());
    std::env::set_var("CI", "false");
    assert!(!in_ci());
    std::env::set_var("CI", "no");
    assert!(!in_ci());

    // Restore original env.
    for (k, v) in saved_vars {
        match v {
            Some(val) => std::env::set_var(k, val),
            None => std::env::remove_var(k),
        }
    }
}

#[test]
fn forced_off_suppresses_first_run_notice_and_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let (sent, sender) = capture_sender();
    let mut notice = Vec::new();
    let mut ctx = RecordContext {
        config_dir: dir.path(),
        forced_off: true,
        in_ci: false,
        destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
        caliper_version: Some("0.26.0"),
        budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
        notice_writer: &mut notice,
    };
    record_with(&mut ctx, "validate", "success", 0.1, None, Some(sender));
    assert!(notice.is_empty());
    assert!(!dir.path().join("telemetry.json").exists());
    assert!(sent.lock().unwrap().is_empty());
}

#[test]
fn destination_validation_fails_closed_on_invalid_hosts_or_tokens() {
    assert_eq!(
        destination_from(None, None),
        Some((
            "us.i.posthog.com".to_string(),
            POSTHOG_PROJECT_TOKEN.to_string()
        ))
    );
    assert_eq!(
        destination_from(Some(POSTHOG_HOSTS[0]), Some("phc_Abc123")),
        Some(("eu.i.posthog.com".to_string(), "phc_Abc123".to_string()))
    );
    assert_eq!(destination_from(None, Some("")), None);
    assert_eq!(destination_from(None, Some("phx_private_key")), None);
    assert_eq!(destination_from(None, Some("phc_")), None);
    assert_eq!(destination_from(None, Some("phc_bad-char")), None);
    assert_eq!(
        destination_from(Some("http://us.i.posthog.com"), None),
        None
    );
    assert_eq!(
        destination_from(Some("https://attacker.example"), None),
        None
    );
    assert_eq!(
        destination_from(Some("https://us.i.posthog.com@attacker.example"), None),
        None
    );
}

#[test]
fn payload_privacy_audit_exact_schema_and_backend_allowlist() {
    let payload = build_payload(
        "phc_test",
        "run",
        "bad_input",
        12.0,
        Some("codex"),
        Some("0.26.0"),
    );

    let top_keys: BTreeSet<&str> = payload
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        top_keys,
        BTreeSet::from(["api_key", "distinct_id", "event", "properties"])
    );
    assert_eq!(payload["api_key"], "phc_test");
    assert_eq!(payload["event"], EVENT_NAME);
    assert_eq!(payload["distinct_id"], DISTINCT_ID);

    let props = payload["properties"].as_object().unwrap();
    let prop_keys: BTreeSet<&str> = props.keys().map(String::as_str).collect();
    assert_eq!(
        prop_keys,
        BTreeSet::from([
            "$geoip_disable",
            "$ip",
            "$process_person_profile",
            "backend",
            "caliper_version",
            "command",
            "duration_bucket",
            "os_family",
            "outcome",
            "schema_version",
        ])
    );
    assert_eq!(props["schema_version"], 1);
    assert_eq!(props["$process_person_profile"], false);
    assert_eq!(props["$geoip_disable"], true);
    assert_eq!(props["$ip"], "0.0.0.0");
    assert_eq!(props["command"], "run");
    assert_eq!(props["caliper_version"], "0.26.0");
    assert_eq!(props["os_family"], os_family());
    assert_eq!(props["backend"], "codex");
    assert_eq!(props["outcome"], "bad_input");
    assert_eq!(props["duration_bucket"], duration_bucket(12.0));

    // Private/unknown backends never leave the machine.
    let bad_backend = build_payload(
        "phc_test",
        "run",
        "success",
        1.0,
        Some("customer-private-backend"),
        Some("0.26.0+private.branch"),
    );
    assert_eq!(bad_backend["properties"]["backend"], Value::Null);
    assert_eq!(bad_backend["properties"]["caliper_version"], "unknown");

    // Non-run commands always send backend: null.
    let validate_payload =
        build_payload("phc_test", "validate", "success", 0.5, Some("codex"), None);
    assert_eq!(validate_payload["properties"]["backend"], Value::Null);

    // Every registered backend is accepted on `run`.
    for &b in VALID_BACKENDS {
        let p = build_payload("phc_test", "run", "success", 0.5, Some(b), None);
        assert_eq!(p["properties"]["backend"], b);
    }
}

#[test]
fn non_product_commands_send_nothing() {
    let dir = tempfile::tempdir().unwrap();
    set_enabled_in(dir.path(), true).unwrap();

    for cmd in ["telemetry", "unknown-secret", ""] {
        let (sent, sender) = capture_sender();
        let mut notice = Vec::new();
        let mut ctx = RecordContext {
            config_dir: dir.path(),
            forced_off: false,
            in_ci: false,
            destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
            caliper_version: Some("0.26.0"),
            budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
            notice_writer: &mut notice,
        };
        record_with(&mut ctx, cmd, "success", 0.1, None, Some(sender));
        assert!(
            sent.lock().unwrap().is_empty(),
            "command {cmd:?} must not send"
        );
    }

    // All 7 product commands emit events.
    assert_eq!(
        COMMANDS,
        &["run", "report", "compare", "list", "validate", "login", "logout"]
    );
}

#[test]
fn stalled_delivery_and_interrupted_and_panicking_sender_are_bounded_and_safe() {
    let dir = tempfile::tempdir().unwrap();
    set_enabled_in(dir.path(), true).unwrap();

    // 1. Stalled delivery does not block past budget.
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let stalled_sender: DeliveryFn = Box::new(move |_host, _body| {
        let _ = gate_rx.recv_timeout(Duration::from_secs(5));
    });
    let mut notice = Vec::new();
    let mut ctx = RecordContext {
        config_dir: dir.path(),
        forced_off: false,
        in_ci: false,
        destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
        caliper_version: Some("0.26.0"),
        budget: Duration::from_millis(20),
        notice_writer: &mut notice,
    };
    let start = Instant::now();
    record_with(
        &mut ctx,
        "validate",
        "success",
        0.1,
        None,
        Some(stalled_sender),
    );
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "stalled for {elapsed:?}"
    );
    let _ = gate_tx.send(());

    // 2. Interrupted command skips wait completely.
    let (int_tx, int_rx) = std::sync::mpsc::channel::<()>();
    let slow_sender: DeliveryFn = Box::new(move |_host, _body| {
        let _ = int_rx.recv_timeout(Duration::from_secs(5));
    });
    ctx.budget = Duration::from_secs(2);
    let start_int = Instant::now();
    record_with(
        &mut ctx,
        "list",
        "interrupted",
        0.1,
        None,
        Some(slow_sender),
    );
    assert!(start_int.elapsed() < Duration::from_millis(200));
    let _ = int_tx.send(());

    // 3. Panicking sender never panics caller.
    let panic_sender: DeliveryFn = Box::new(|_host, _body| panic!("simulated failure"));
    record_with(&mut ctx, "list", "success", 0.1, None, Some(panic_sender));
}

#[test]
fn real_http_delivery_uses_fixed_headers_and_never_follows_redirects() {
    for status in ["200 OK", "302 Found", "500 Internal Server Error"] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);
        let status_owned = status.to_string();

        let server = thread::spawn(move || {
            listener.set_nonblocking(false).unwrap();
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end: Option<usize> = None;
                let mut content_len: usize = 0;
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let end = pos + 4;
                            header_end = Some(end);
                            let hdrs = String::from_utf8_lossy(&raw[..end]);
                            for line in hdrs.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&raw).to_string();
                captured_srv.lock().unwrap().push(req);
                let resp = format!(
                    "HTTP/1.1 {status_owned}\r\nLocation: /must-not-follow\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let url = format!("http://{addr}{CAPTURE_PATH}");
        post_to_url(&url, br#"{"event":"test"}"#, Duration::from_secs(1));
        server.join().unwrap();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1, "must make exactly 1 request for {status}");
        let req = &reqs[0];
        let lower = req.to_ascii_lowercase();
        assert!(req.starts_with(&format!("POST {CAPTURE_PATH} ")));
        assert!(lower.contains(&format!("user-agent: {}", USER_AGENT.to_ascii_lowercase())));
        assert!(lower.contains("content-type: application/json"));
        assert!(!lower.contains("authorization:"));
        assert!(req.ends_with(r#"{"event":"test"}"#));
    }

    // Offline port is silent and does not panic.
    let closed_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    post_to_url(
        &format!("http://127.0.0.1:{closed_port}{CAPTURE_PATH}"),
        b"{}",
        Duration::from_millis(100),
    );
}

#[test]
fn failed_first_run_save_repeats_notice_and_never_sends() {
    // A regular file where config_dir is expected makes preference_in return None (NotFound on
    // child lookup? Wait: ENOTDIR -> Some(false)); to trigger saved == None + failed save, use a
    // read-only directory where telemetry.json does not exist.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();

        for _ in 0..2 {
            let (sent, sender) = capture_sender();
            let mut notice = Vec::new();
            let mut ctx = RecordContext {
                config_dir: dir.path(),
                forced_off: false,
                in_ci: false,
                destination: Some(("us.i.posthog.com".to_string(), "phc_test".to_string())),
                caliper_version: Some("0.26.0"),
                budget: Duration::from_secs_f64(DELIVERY_BUDGET_SECONDS),
                notice_writer: &mut notice,
            };
            record_with(&mut ctx, "validate", "bad_input", 0.2, None, Some(sender));
            let notice_str = String::from_utf8(notice).unwrap();
            assert!(notice_str.contains(NOTICE));
            assert!(sent.lock().unwrap().is_empty());
        }

        // Restore write bit so tempdir cleans up cleanly.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn failed_consent_save_preserves_previous_preference_without_temp_files() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        set_enabled_in(dir.path(), true).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();

        assert!(set_enabled_in(dir.path(), false).is_err());

        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(preference_in(dir.path()), Some(true));
        let entries: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["telemetry.json"]);
    }
}
