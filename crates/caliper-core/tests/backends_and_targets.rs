use caliper_core::{
    get_backend, is_effort_word, is_valid_backend, mcp_server_of, mcp_tool_name,
    mcp_tool_separator, normalize_backend, parse_target, BACKENDS, DEFAULT_BACKEND, EFFORT_WORDS,
    VALID_BACKENDS,
};

#[test]
fn registry_has_all_six_backends_with_exact_separators_and_efforts() {
    assert_eq!(BACKENDS.len(), 6);
    assert_eq!(VALID_BACKENDS.len(), 6);
    assert_eq!(DEFAULT_BACKEND, "claude-code");

    let expected: &[(&str, &str, Option<&[&str]>)] = &[
        (
            "claude-code",
            "__",
            Some(&["low", "medium", "high", "xhigh", "max"]),
        ),
        ("codex", "__", None),
        (
            "hermes",
            "__",
            Some(&[
                "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
            ]),
        ),
        (
            "pi",
            "__",
            Some(&["off", "minimal", "low", "medium", "high", "xhigh", "max"]),
        ),
        (
            "antigravity",
            "_",
            Some(&["low", "medium", "high", "xhigh", "max"]),
        ),
        (
            "opencode",
            "__",
            Some(&["none", "minimal", "low", "medium", "high", "xhigh", "max"]),
        ),
    ];

    for &(name, sep, levels) in expected {
        assert!(is_valid_backend(name), "missing {name}");
        let b = get_backend(name).expect("registered");
        assert_eq!(b.name, name);
        assert_eq!(b.mcp_tool_separator, sep);
        assert_eq!(mcp_tool_separator(name), sep);
        assert_eq!(b.effort_levels, levels);
    }

    assert!(!is_valid_backend("bogus"));
    assert!(get_backend("bogus").is_none());
    assert_eq!(mcp_tool_separator("bogus"), "__");

    for word in [
        "none", "off", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
    ] {
        assert!(is_effort_word(word));
        assert!(EFFORT_WORDS.contains(&word));
    }
    assert!(!is_effort_word("turbo"));
    assert!(get_backend("codex").unwrap().accepts_effort("anything"));
    assert!(get_backend("hermes").unwrap().accepts_effort("ultra"));
    assert!(!get_backend("claude-code").unwrap().accepts_effort("ultra"));
}

#[test]
fn aliases_mean_the_same_backend_on_every_surface() {
    for (alias, expected) in [
        ("claude", "claude-code"),
        ("claude_code", "claude-code"),
        ("agy", "antigravity"),
    ] {
        assert_eq!(normalize_backend(alias), expected);
        assert_eq!(
            parse_target(alias),
            (Some(expected.to_string()), None, None)
        );
        assert_eq!(
            parse_target(&format!("{alias}:m")),
            (Some(expected.to_string()), Some("m".to_string()), None)
        );
        assert_eq!(get_backend(alias).unwrap().name, expected);
        assert_eq!(mcp_tool_separator(alias), mcp_tool_separator(expected));
    }
    assert_eq!(normalize_backend("unknown"), "unknown");
}

#[test]
fn parse_target_handles_compounds_bare_names_colons_and_efforts() {
    type TargetCase<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Option<&'a str>);
    let cases: &[TargetCase<'_>] = &[
        (
            "codex:gpt-5-codex",
            Some("codex"),
            Some("gpt-5-codex"),
            None,
        ),
        (
            "pi:claude-sonnet-4-6",
            Some("pi"),
            Some("claude-sonnet-4-6"),
            None,
        ),
        (
            "hermes:anthropic/claude-sonnet-4.6",
            Some("hermes"),
            Some("anthropic/claude-sonnet-4.6"),
            None,
        ),
        ("hermes", Some("hermes"), None, None),
        ("codex", Some("codex"), None, None),
        ("claude-code", Some("claude-code"), None, None),
        ("pi", Some("pi"), None, None),
        ("claude-sonnet-4-6", None, Some("claude-sonnet-4-6"), None),
        ("gpt-4o", None, Some("gpt-4o"), None),
        ("codex:", Some("codex"), None, None),
        (":claude-sonnet-4-6", None, Some("claude-sonnet-4-6"), None),
        ("codex:some:model", Some("codex"), Some("some:model"), None),
        // Efforts
        (
            "codex:gpt-5.6-sol@high",
            Some("codex"),
            Some("gpt-5.6-sol"),
            Some("high"),
        ),
        ("claude-code@low", Some("claude-code"), None, Some("low")),
        ("opus@max", None, Some("opus"), Some("max")),
        (
            "hermes:anthropic/claude-sonnet-4.6@ultra",
            Some("hermes"),
            Some("anthropic/claude-sonnet-4.6"),
            Some("ultra"),
        ),
        // Vertex-style dated id keeps its @
        (
            "claude-sonnet-4@20250514",
            None,
            Some("claude-sonnet-4@20250514"),
            None,
        ),
        (
            "pi:vertex/claude-sonnet-4@20250514@high",
            Some("pi"),
            Some("vertex/claude-sonnet-4@20250514"),
            Some("high"),
        ),
        // Bare backend before @ accepts any word as effort
        (
            "claude-code@turbo",
            Some("claude-code"),
            None,
            Some("turbo"),
        ),
        ("claude-code@", Some("claude-code"), None, None),
        ("agy@high", Some("antigravity"), None, Some("high")),
        ("", None, None, None),
        ("@low", None, None, Some("low")),
    ];

    for &(raw, b, m, e) in cases {
        assert_eq!(
            parse_target(raw),
            (
                b.map(str::to_string),
                m.map(str::to_string),
                e.map(str::to_string),
            ),
            "parse_target({raw:?})"
        );
    }
}

#[test]
fn mcp_tool_names_spell_and_disambiguate_per_backend() {
    for (backend, expected) in [
        ("claude-code", "mcp__mail__read"),
        ("codex", "mcp__mail__read"),
        ("hermes", "mcp__mail__read"),
        ("pi", "mcp__mail__read"),
        ("antigravity", "mcp_mail_read"),
        ("opencode", "mcp__mail__read"),
    ] {
        let name = mcp_tool_name(backend, "mail", "read");
        assert_eq!(name, expected);
        assert_eq!(
            mcp_server_of(&name, &["mail", "other"], backend),
            Some("mail")
        );
    }

    assert_eq!(mcp_tool_separator("hermes"), "__");
    assert_eq!(
        mcp_server_of("mcp__echo__secret_word", &["echo"], "hermes"),
        Some("echo")
    );
    assert_eq!(
        mcp_server_of(
            "mcp__mail__archive_read",
            &["mail", "mail_archive"],
            "hermes"
        ),
        Some("mail")
    );
    assert_eq!(
        mcp_server_of(
            "mcp__mail_archive__read",
            &["mail", "mail_archive"],
            "hermes"
        ),
        Some("mail_archive")
    );
    assert_eq!(
        mcp_server_of("mcp__my_srv__list_items", &["my_srv"], "hermes"),
        Some("my_srv")
    );

    // Single-separator ambiguity on antigravity: longest matching server wins.
    let name = mcp_tool_name("antigravity", "mail", "archive_read");
    assert_eq!(name, mcp_tool_name("antigravity", "mail_archive", "read"));
    assert_eq!(
        mcp_server_of(&name, &["mail", "mail_archive"], "antigravity"),
        Some("mail_archive")
    );
    assert_eq!(mcp_server_of("bash", &["mail"], "claude-code"), None);
}
