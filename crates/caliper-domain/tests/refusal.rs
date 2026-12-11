use caliper_domain::refusal::{classify, CliRefusal, ConfigSignal, RefusalKind};

fn login_signal() -> ConfigSignal {
    ConfigSignal::substrings(["not logged in"], "Log in. The CLI said: {text}", true)
}

#[test]
fn known_provider_signals_are_refusals() {
    let cases = [
        ("Spending cap reached", RefusalKind::SpendingCap),
        ("quota exceeded for this key", RefusalKind::SpendingCap),
        ("quota reached on project", RefusalKind::SpendingCap),
        ("usage_limit hit", RefusalKind::SpendingCap),
        ("rate limit exceeded", RefusalKind::Throttle),
        ("HTTP 429 Too Many Requests", RefusalKind::Throttle),
        ("the model is overloaded", RefusalKind::Throttle),
        ("503 service unavailable", RefusalKind::Throttle),
        ("Error 529 overloaded", RefusalKind::Throttle),
    ];
    for (text, kind) in cases {
        let refusal =
            classify(text, &[], None).unwrap_or_else(|| panic!("expected refusal: {text}"));
        assert_eq!(refusal.kind, kind, "{text}");
    }
}

#[test]
fn nothing_the_cli_wrote_is_no_refusal() {
    let signals = [login_signal()];
    assert_eq!(classify("", &signals, None), None);
    assert_eq!(classify("   \n", &signals, None), None);
    assert_eq!(
        classify("Reading prompt from stdin...", &signals, None),
        None
    );
}

#[test]
fn a_cap_wins_over_a_config_marker_it_brushes() {
    let signals = [
        login_signal(),
        ConfigSignal::substrings(["subscription"], "subscription", false),
    ];
    let refusal = classify(
        "You have reached your subscription usage limit. Not logged in? Try later.",
        &signals,
        None,
    )
    .expect("refusal");
    assert_eq!(refusal.kind, RefusalKind::SpendingCap);
}

#[test]
fn a_throttle_wins_over_a_config_marker_it_brushes() {
    let signals = [ConfigSignal::substrings(["authentication"], "auth", false)];
    let refusal = classify(
        "429 rate_limit_error: authentication rate limit exceeded",
        &signals,
        None,
    )
    .expect("refusal");
    assert_eq!(refusal.kind, RefusalKind::Throttle);
}

#[test]
fn a_config_marker_is_diagnosed_with_what_the_cli_said() {
    let refusal = classify("Error: Not logged in", &[login_signal()], None);
    assert_eq!(
        refusal,
        Some(CliRefusal::with_login(
            RefusalKind::Config,
            "Log in. The CLI said: Error: Not logged in",
            true,
        ))
    );
}

#[test]
fn only_a_login_signal_is_fixed_by_logging_in() {
    let signals = [
        login_signal(),
        ConfigSignal::substrings(["no access"], "Ask your admin: {text}", false),
    ];
    let refusal = classify("Error: no access for this org", &signals, None);
    assert_eq!(
        refusal,
        Some(CliRefusal::with_login(
            RefusalKind::Config,
            "Ask your admin: Error: no access for this org",
            false,
        ))
    );
}

#[test]
fn a_structural_diagnosis_runs_after_cap_and_throttle() {
    let diagnose = |text: &str| text.contains("TypeError").then(|| "crashed".to_string());
    assert_eq!(
        classify("TypeError: x", &[], Some(&diagnose)),
        Some(CliRefusal::new(RefusalKind::Config, "crashed"))
    );
    let capped = classify("TypeError: spending cap reached", &[], Some(&diagnose)).expect("capped");
    assert_eq!(capped.kind, RefusalKind::SpendingCap);
}

#[test]
fn a_spending_cap_quotes_the_line_that_says_so() {
    let text = concat!(
        "{\"type\":\"thread.started\",\"thread_id\":\"t\"}\n",
        "{\"type\":\"error\",\"message\":\"You've hit your usage limit. Upgrade to Pro ",
        "(https://chatgpt.com/explore/pro), visit ",
        "https://chatgpt.com/codex/settings/usage to purchase more credits or ",
        "try again at Sep 24th, 2026 2:02 AM.\"}"
    );
    let refusal = classify(text, &[], None).expect("refusal");
    assert_eq!(refusal.kind, RefusalKind::SpendingCap);
    assert!(refusal
        .message
        .ends_with("try again at Sep 24th, 2026 2:02 AM."));
    assert!(!refusal.message.contains("thread.started"));
}

#[test]
fn a_spending_cap_nested_in_a_json_event_is_quoted_by_its_text() {
    let text = concat!(
        "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[],",
        "\"usage\":{\"input\":0},\"errorMessage\":\"Codex error: The usage limit ",
        "has been reached\"}}"
    );
    let refusal = classify(text, &[], None).expect("refusal");
    assert_eq!(refusal.kind, RefusalKind::SpendingCap);
    assert_eq!(
        refusal.message,
        "Codex error: The usage limit has been reached"
    );
}

#[test]
fn regex_config_signal_uses_dotall_and_truncates_utf8_at_1000_chars() {
    let signals = [ConfigSignal::regex(
        r"auth.*expired",
        "Fix auth: {text}",
        true,
    )];
    let long = format!("Auth\nExpired — {}", "é".repeat(1200));
    let refusal = classify(&long, &signals, None).expect("config refusal");
    assert_eq!(refusal.kind, RefusalKind::Config);
    assert!(refusal.login);
    let prefix = "Fix auth: ";
    assert!(refusal.message.starts_with(prefix));
    assert_eq!(refusal.message[prefix.len()..].chars().count(), 1000);

    // Throttle also truncates safely at 1000 UTF-8 characters.
    let throttle = format!("429 {}", "—".repeat(1200));
    let tr = classify(&throttle, &[], None).expect("throttle refusal");
    assert_eq!(tr.kind, RefusalKind::Throttle);
    assert_eq!(tr.message.chars().count(), 1000);
}

#[test]
fn empty_diagnose_falls_through_and_multiline_plain_cap_quotes_matching_line() {
    let empty_diag = |_: &str| Some(String::new());
    let refusal = classify("Error: Not logged in", &[login_signal()], Some(&empty_diag))
        .expect("fallback to config signal");
    assert_eq!(refusal.kind, RefusalKind::Config);
    assert!(refusal.login);

    let multiline = "starting session...\nError: spending cap reached for workspace\ndone";
    let cap = classify(multiline, &[], None).expect("spending cap");
    assert_eq!(cap.kind, RefusalKind::SpendingCap);
    assert_eq!(cap.message, "Error: spending cap reached for workspace");
}
