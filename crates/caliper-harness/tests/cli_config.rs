mod common;

use std::fs;
use std::path::Path;

use caliper_core::McpServer;
use caliper_harness::cli_config::{
    resolve_config_home, validate_config_home_dir, CliConfig, Codec, CLAUDE_CONFIG_DIR, CODEX_HOME,
    HERMES_HOME, PI_CODING_AGENT_DIR, XDG_CONFIG_HOME, XDG_DATA_HOME,
};
use caliper_harness::mcp::resolve_servers;
use caliper_harness::HarnessError;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use tempfile::TempDir;

use common::{global_lock, run_context, EnvGuard};

fn codex_config() -> CliConfig {
    CliConfig::new(
        "config.toml",
        Codec::Toml,
        ["model_provider", "model_providers"],
    )
    .with_dropped_keys(["model"])
    .with_entry(|srv| {
        let mut entry = srv.entry();
        if let Some(h) = entry.remove("headers") {
            entry.insert("http_headers".to_string(), h);
        }
        entry
    })
}

fn hermes_config() -> CliConfig {
    CliConfig::new("config.yaml", Codec::Yaml, ["model", "provider"])
}

fn opencode_config() -> CliConfig {
    CliConfig::new("opencode.json", Codec::Jsonc, ["model", "provider"])
        .with_servers_key("mcp")
        .with_source_paths(["config.json", "opencode.json", "opencode.jsonc"])
        .with_entry(|srv| {
            let mut m = Map::new();
            if srv.is_remote {
                m.insert("type".to_string(), Value::String("remote".to_string()));
                if let Some(ref u) = srv.url {
                    m.insert("url".to_string(), Value::String(u.clone()));
                }
                if !srv.headers.is_empty() {
                    m.insert("headers".to_string(), json!(srv.headers));
                }
            } else {
                m.insert("type".to_string(), Value::String("local".to_string()));
                let mut cmd = Vec::new();
                if let Some(ref c) = srv.command {
                    cmd.push(Value::String(c.clone()));
                }
                cmd.extend(srv.args.iter().cloned().map(Value::String));
                m.insert("command".to_string(), Value::Array(cmd));
                if !srv.env.is_empty() {
                    m.insert("environment".to_string(), json!(srv.env));
                }
            }
            m
        })
}

fn pi_config() -> CliConfig {
    CliConfig::new(
        "settings.json",
        Codec::Json,
        ["defaultProvider", "defaultModel", "httpProxy"],
    )
    .without_servers()
}

fn agy_mcp_config() -> CliConfig {
    CliConfig::new("config/mcp_config.json", Codec::Json, Vec::<&str>::new())
        .with_servers_key("mcpServers")
}

fn write_user_cfg(home: &Path, cfg: &CliConfig, connection: &str, ambient: &str) {
    let path = home.join(&cfg.path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut map = Map::new();
    map.insert(connection.to_string(), Value::String("kept".to_string()));
    map.insert(ambient.to_string(), Value::String("leaked".to_string()));
    if let Some(ref skey) = cfg.servers_key {
        map.insert(skey.clone(), json!({"personal": {"command": "mine"}}));
    }
    fs::write(&path, cfg.codec.dumps(&map).unwrap()).unwrap();
}

#[test]
fn isolated_keeps_only_connection_keys_and_declared_servers_with_0600_mode() {
    let cases = [
        (codex_config(), "codex", "model_provider", "approval_policy"),
        (hermes_config(), "hermes", "provider", "personality"),
        (opencode_config(), "opencode", "model", "instructions"),
    ];
    for (cfg, backend, conn, ambient) in cases {
        let tmp = TempDir::new().unwrap();
        write_user_cfg(&tmp.path().join("home"), &cfg, conn, ambient);

        let mut ctx = run_context(
            tmp.path().join("iso").to_string_lossy(),
            tmp.path().join("work").to_string_lossy(),
        );
        let mut servers = IndexMap::new();
        servers.insert("echo".to_string(), McpServer::stdio("echo"));
        ctx.mcp_servers = Some(servers);
        ctx.populate_spec_names();

        let attempt = tmp.path().join("iso/config-home");
        let real = tmp.path().join("home").join(&cfg.path);
        cfg.write(&ctx, &attempt, backend, &real).unwrap();

        let written = cfg.read(&attempt).unwrap();
        assert_eq!(written.get(conn), Some(&Value::String("kept".to_string())));
        assert!(!written.contains_key(ambient));
        assert_eq!(
            cfg.servers(&attempt),
            ["echo".to_string()].into_iter().collect()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(attempt.join(&cfg.path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}

#[test]
fn user_customizations_merge_servers_and_spec_wins_including_ablated() {
    let cases = [
        (codex_config(), "codex", "model_provider", "approval_policy"),
        (hermes_config(), "hermes", "provider", "personality"),
        (opencode_config(), "opencode", "model", "instructions"),
    ];
    for (cfg, backend, conn, ambient) in cases {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("home").join(&cfg.path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut map = Map::new();
        map.insert(conn.to_string(), Value::String("kept".to_string()));
        map.insert(ambient.to_string(), Value::String("leaked".to_string()));
        map.insert(
            cfg.servers_key.clone().unwrap(),
            json!({
                "personal": {"command": "mine"},
                "ablated": {"command": "from-user"},
                "extra": {"command": "user-only"}
            }),
        );
        fs::write(&path, cfg.codec.dumps(&map).unwrap()).unwrap();

        let mut ctx = run_context(
            tmp.path().join("iso").to_string_lossy(),
            tmp.path().join("work").to_string_lossy(),
        );
        let mut servers = IndexMap::new();
        servers.insert("personal".to_string(), McpServer::stdio("declared"));
        ctx.mcp_servers = Some(servers.clone());
        ctx.user_customizations = true;
        ctx.spec_mcp_names.insert("ablated".to_string());
        ctx.populate_spec_names();

        let attempt = tmp.path().join("iso/config-home");
        cfg.write(&ctx, &attempt, backend, &path).unwrap();

        let written = cfg.read(&attempt).unwrap();
        assert_eq!(
            written.get(ambient),
            Some(&Value::String("leaked".to_string()))
        );
        let expected_entry = (cfg.entry)(&resolve_servers(Some(&servers)).unwrap()["personal"]);
        let written_servers = written
            .get(cfg.servers_key.as_ref().unwrap())
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(
            written_servers.get("personal"),
            Some(&Value::Object(expected_entry))
        );
        assert!(written_servers.contains_key("extra"));
        assert!(!written_servers.contains_key("ablated"));
    }
}

#[test]
fn nothing_written_without_config_or_servers_or_pinned() {
    for (cfg, backend) in [
        (codex_config(), "codex"),
        (hermes_config(), "hermes"),
        (opencode_config(), "opencode"),
    ] {
        let tmp = TempDir::new().unwrap();
        let ctx = run_context(
            tmp.path().join("iso").to_string_lossy(),
            tmp.path().join("work").to_string_lossy(),
        );
        let attempt = tmp.path().join("iso/config-home");
        let real = tmp.path().join("home").join(&cfg.path);
        cfg.write(&ctx, &attempt, backend, &real).unwrap();
        assert!(!attempt.join(&cfg.path).exists());
        assert!(cfg.servers(&attempt).is_empty());
    }
}

#[test]
fn corrupt_config_is_refused_with_codec_name() {
    for (cfg, backend) in [
        (codex_config(), "codex"),
        (hermes_config(), "hermes"),
        (opencode_config(), "opencode"),
        (pi_config(), "pi"),
    ] {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("home").join(&cfg.path);
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::write(&real, "[unclosed\n  - : {").unwrap();

        let ctx = run_context(
            tmp.path().join("iso").to_string_lossy(),
            tmp.path().join("work").to_string_lossy(),
        );
        let err = cfg
            .write(&ctx, &tmp.path().join("iso/cfg"), backend, &real)
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(&format!("not valid {}", cfg.codec.name())),
            "unexpected error for {backend}: {msg}"
        );
    }
}

#[test]
fn utf8_and_jsonc_comments_trailing_commas_and_bom_parse_cleanly() {
    let tmp = TempDir::new().unwrap();
    let cfg = opencode_config();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.json"),
        r#"{"provider": {"a": "café → ☕"}, "model": "old"}"#,
    )
    .unwrap();
    fs::write(
        home.join("opencode.jsonc"),
        "\u{feff}{\n\
         // line comment with \"http://example.com\" inside\n\
         \"model\": \"https://keep//slashes\",\n\
         /* block comment */\n\
         \"mcp\": {\n\
           \"one\": {\"type\": \"local\", \"command\": [\"echo\",],},\n\
         },\n\
        }\n",
    )
    .unwrap();

    let mut ctx = run_context(
        tmp.path().join("iso").to_string_lossy(),
        tmp.path().join("work").to_string_lossy(),
    );
    ctx.user_customizations = true;
    let attempt = tmp.path().join("iso/cfg");
    cfg.write(&ctx, &attempt, "opencode", &home.join("opencode.json"))
        .unwrap();

    let written = cfg.read(&attempt).unwrap();
    assert_eq!(written["provider"]["a"], "café → ☕");
    assert_eq!(written["model"], "https://keep//slashes");
    assert_eq!(
        cfg.servers(&attempt),
        ["one".to_string()].into_iter().collect()
    );
}

#[test]
fn servers_checks_disabled_booleans_strictly_and_tolerates_non_mappings() {
    let tmp = TempDir::new().unwrap();
    let cfg = opencode_config();
    let attempt = tmp.path().join("attempt");
    fs::create_dir_all(&attempt).unwrap();
    let body = json!({
        "mcp": {
            "real_off": {"command": ["echo"], "enabled": false},
            "real_disabled": {"command": ["echo"], "disabled": true},
            "str_false": {"command": ["echo"], "enabled": "false"},
            "zero_enabled": {"command": ["echo"], "enabled": 0},
            "none_enabled": {"command": ["echo"], "enabled": null},
            "str_true": {"command": ["echo"], "disabled": "true"},
            "one_disabled": {"command": ["echo"], "disabled": 1},
            "none_disabled": {"command": ["echo"], "disabled": null},
            "null_entry": null,
            "scalar_entry": "not-a-mapping"
        }
    });
    fs::write(
        attempt.join(&cfg.path),
        serde_json::to_string(&body).unwrap(),
    )
    .unwrap();

    let expected = [
        "str_false",
        "zero_enabled",
        "none_enabled",
        "str_true",
        "one_disabled",
        "none_disabled",
        "null_entry",
        "scalar_entry",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(cfg.servers(&attempt), expected);
}

#[test]
fn declared_server_overrides_disabled_user_server_and_pi_ignores_mcp() {
    let tmp = TempDir::new().unwrap();
    let agy = agy_mcp_config();
    let real = tmp.path().join("home").join(&agy.path);
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::write(
        &real,
        r#"{"mcpServers": {"personal": {"command": "mine", "disabled": true}, "still_off": {"command": "mine", "disabled": true}}}"#,
    )
    .unwrap();

    let mut ctx = run_context(
        tmp.path().join("iso").to_string_lossy(),
        tmp.path().join("work").to_string_lossy(),
    );
    ctx.user_customizations = true;
    let mut servers = IndexMap::new();
    servers.insert("personal".to_string(), McpServer::stdio("declared"));
    ctx.mcp_servers = Some(servers);
    ctx.populate_spec_names();

    let attempt = tmp.path().join("iso/agy");
    agy.write(&ctx, &attempt, "antigravity", &real).unwrap();
    assert_eq!(
        agy.servers(&attempt),
        ["personal".to_string()].into_iter().collect()
    );

    // Pi config ignores MCP and handles empty / BOM JSON cleanly.
    let pi = pi_config();
    let pi_real = tmp.path().join("home").join(&pi.path);
    fs::write(&pi_real, "").unwrap();
    let pi_attempt = tmp.path().join("iso/pi");
    pi.write(&ctx, &pi_attempt, "pi", &pi_real).unwrap();
    assert_eq!(pi.read(&pi_attempt).unwrap(), Map::new());
    assert!(pi.servers(&pi_attempt).is_empty());

    fs::write(
        &pi_real,
        "\u{feff}{\"defaultProvider\": \"openai\", \"defaultThinkingLevel\": \"high\"}",
    )
    .unwrap();
    ctx.user_customizations = false;
    pi.write(&ctx, &pi_attempt, "pi", &pi_real).unwrap();
    let read_pi = pi.read(&pi_attempt).unwrap();
    assert_eq!(read_pi.len(), 1);
    assert_eq!(read_pi["defaultProvider"], "openai");
}

#[test]
fn resolve_config_home_honors_env_overrides_and_refuses_non_directories() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real-home");
    fs::create_dir_all(&real_home).unwrap();
    env.set("HOME", &real_home.to_string_lossy());

    let cases = [
        (CLAUDE_CONFIG_DIR, ".claude", "claude-code"),
        (CODEX_HOME, ".codex", "codex"),
        (PI_CODING_AGENT_DIR, ".pi/agent", "pi"),
        (HERMES_HOME, ".hermes", "hermes"),
        (XDG_CONFIG_HOME, ".config", "opencode"),
        (XDG_DATA_HOME, ".local/share", "opencode"),
    ];

    for (var, default_rel, backend) in cases {
        env.remove(var);
        let fallback = resolve_config_home(Some(var), default_rel, backend).unwrap();
        assert_eq!(fallback, real_home.join(default_rel));

        let custom = tmp.path().join(format!("custom-{var}"));
        fs::create_dir_all(&custom).unwrap();
        env.set(var, &custom.to_string_lossy());
        let selected = resolve_config_home(Some(var), default_rel, backend).unwrap();
        assert_eq!(selected, custom);

        let missing = tmp.path().join(format!("missing-{var}"));
        env.set(var, &missing.to_string_lossy());
        let err = validate_config_home_dir(var, backend).unwrap_err();
        assert!(matches!(err, HarnessError::Configuration(_)));
        let msg = err.to_string();
        assert!(msg.contains(var), "expected {var} in: {msg}");
        assert!(msg.contains(&missing.to_string_lossy().to_string()));

        let a_file = tmp.path().join(format!("file-{var}"));
        fs::write(&a_file, "not a dir").unwrap();
        env.set(var, &a_file.to_string_lossy());
        assert!(resolve_config_home(Some(var), default_rel, backend).is_err());

        env.remove(var);
    }
}
