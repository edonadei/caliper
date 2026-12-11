mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use caliper_core::{EffortSource, McpServer, PlantedShellCall, PlantedTurn};
use caliper_harness::{get_harness, HarnessError};
use indexmap::IndexMap;
use serde_json::{json, Value};
use tempfile::TempDir;

use common::{echo_server_fixture, global_lock, mcp_stdio, python_bin, run_context, EnvGuard};

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Write a fake `opencode` executable handling `--version`, `import`, and `run`.
#[allow(clippy::too_many_arguments)]
fn make_fake_opencode(
    dir: &Path,
    log_path: &Path,
    stdout_text: &str,
    stderr_text: &str,
    rc: i32,
    import_rc: i32,
    import_stderr: &str,
    db_rows_json: Option<&str>,
) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let script_path = dir.join("fake-opencode");
    let stdout_file = dir.join("fake-oc.stdout");
    let stderr_file = dir.join("fake-oc.stderr");
    let imp_err_file = dir.join("fake-oc.imperr");
    let db_rows_file = dir.join("fake-oc.dbrows");
    fs::write(&stdout_file, stdout_text).unwrap();
    fs::write(&stderr_file, stderr_text).unwrap();
    fs::write(&imp_err_file, import_stderr).unwrap();
    if let Some(rows) = db_rows_json {
        fs::write(&db_rows_file, rows).unwrap();
    }

    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, pathlib, sqlite3, sys
argv = sys.argv
if argv[1:] == ['--version']:
    sys.stdout.write('1.19.5\n')
    sys.exit(0)
stdin_data = sys.stdin.read()
rec = {{
    'argv': argv,
    'stdin': stdin_data,
    'HOME': os.environ.get('HOME'),
    'XDG_CONFIG_HOME': os.environ.get('XDG_CONFIG_HOME'),
    'OPENCODE_DISABLE_AUTOUPDATE': os.environ.get('OPENCODE_DISABLE_AUTOUPDATE'),
}}
with open({log:?}, 'a', encoding='utf-8') as f:
    f.write(json.dumps(rec) + '\n')
if len(argv) > 1 and argv[1] == 'import':
    sys.stderr.write(pathlib.Path({imp_err:?}).read_text(encoding='utf-8'))
    sys.exit({import_rc})
rows_path = pathlib.Path({db_rows:?})
if rows_path.exists():
    data_dir = pathlib.Path(os.environ['HOME']) / '.local' / 'share' / 'opencode'
    data_dir.mkdir(parents=True, exist_ok=True)
    con = sqlite3.connect(data_dir / 'opencode.db')
    con.execute('CREATE TABLE IF NOT EXISTS message (id text, session_id text, time_created integer, time_updated integer, data text)')
    for i, row in enumerate(json.loads(rows_path.read_text(encoding='utf-8'))):
        con.execute('INSERT INTO message VALUES (?, ?, ?, ?, ?)', (f'm{{i}}', row['sid'], row['ts'], row['ts'], json.dumps(row['info'])))
    con.commit()
    con.close()
sys.stdout.write(pathlib.Path({out:?}).read_text(encoding='utf-8'))
sys.stderr.write(pathlib.Path({err:?}).read_text(encoding='utf-8'))
sys.exit({rc})
"#,
        log = log_path.to_string_lossy(),
        out = stdout_file.to_string_lossy(),
        err = stderr_file.to_string_lossy(),
        imp_err = imp_err_file.to_string_lossy(),
        db_rows = db_rows_file.to_string_lossy(),
        rc = rc,
        import_rc = import_rc,
    );
    write_executable(&script_path, &script);
    script_path
}

fn read_calls(log_path: &Path) -> Vec<Value> {
    if !log_path.exists() {
        return Vec::new();
    }
    fs::read_to_string(log_path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn clean_oc_env(env: &mut EnvGuard, real_home: &Path, cli: Option<&Path>) {
    env.set("HOME", &real_home.to_string_lossy());
    env.remove("XDG_CONFIG_HOME");
    env.remove("XDG_DATA_HOME");
    match cli {
        Some(p) => env.set("OPENCODE_CLI_PATH", &p.to_string_lossy()),
        None => env.remove("OPENCODE_CLI_PATH"),
    }
}

fn jsonl(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

fn sample_stream() -> Vec<Value> {
    vec![
        json!({"type": "step_start", "part": {"type": "step-start"}}),
        json!({
            "type": "tool_use",
            "part": {
                "type": "tool",
                "tool": "read",
                "callID": "call_1",
                "state": {
                    "status": "completed",
                    "input": {"filePath": "/work/note.txt"},
                    "output": "1: hello caliper"
                }
            }
        }),
        json!({
            "type": "step_finish",
            "part": {
                "type": "step-finish",
                "reason": "tool-calls",
                "tokens": {
                    "total": 25196,
                    "input": 23299,
                    "output": 105,
                    "reasoning": 0,
                    "cache": {"write": 0, "read": 1792}
                }
            }
        }),
        json!({"type": "step_start", "part": {"type": "step-start"}}),
        json!({"type": "text", "part": {"type": "text", "text": "hello caliper"}}),
        json!({
            "type": "step_finish",
            "part": {
                "type": "step-finish",
                "reason": "stop",
                "tokens": {
                    "total": 25311,
                    "input": 218,
                    "output": 5,
                    "reasoning": 3,
                    "cache": {"write": 7, "read": 25088}
                }
            }
        }),
    ]
}

fn write_sqlite_db(db_path: &Path, rows: &[Value]) {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let script = format!(
        r#"import json, sqlite3
con = sqlite3.connect({db:?})
con.execute('CREATE TABLE IF NOT EXISTS message (id text, session_id text, time_created integer, time_updated integer, data text)')
for i, row in enumerate(json.loads({rows:?})):
    con.execute('INSERT INTO message VALUES (?, ?, ?, ?, ?)', (f'm{{i}}', row['sid'], row['ts'], row['ts'], json.dumps(row['info'])))
con.commit()
con.close()
"#,
        db = db_path.to_string_lossy(),
        rows = serde_json::to_string(rows).unwrap(),
    );
    let st = std::process::Command::new(python_bin())
        .args(["-c", &script])
        .status()
        .unwrap();
    assert!(st.success());
}

#[test]
fn opencode_stdin_prompt_unattended_flags_and_summed_usage() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_opencode(
        tmp.path(),
        &log,
        &jsonl(&sample_stream()),
        "",
        0,
        0,
        "",
        None,
    );
    clean_oc_env(&mut env, &real_home, Some(&cli));

    let mut ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    ctx.prompt = "Fix the bug".to_string();
    ctx.model = Some("a/b".to_string());

    let harness = get_harness("opencode", None, Some("low")).unwrap();
    assert_eq!(harness.name(), "opencode");
    assert!(harness.supports_mcp());
    assert!(harness.supports_history());
    assert!(harness.activation_tool_names().contains("skill"));
    assert_eq!(
        harness.login_command(),
        Some(vec![
            cli.to_string_lossy().into_owned(),
            "auth".to_string(),
            "login".to_string(),
        ])
    );

    let res = harness.run(&ctx).unwrap();

    let calls = read_calls(&log);
    assert_eq!(calls.len(), 1);
    let argv: Vec<String> = calls[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(argv[1], "run");
    assert_eq!(
        argv[argv.iter().position(|a| a == "--format").unwrap() + 1],
        "json"
    );
    assert_eq!(
        argv[argv.iter().position(|a| a == "--title").unwrap() + 1],
        "caliper"
    );
    assert!(argv.contains(&"--auto".to_string()));
    assert_eq!(
        argv[argv.iter().position(|a| a == "--model").unwrap() + 1],
        "a/b"
    );
    assert_eq!(
        argv[argv.iter().position(|a| a == "--variant").unwrap() + 1],
        "low"
    );
    assert!(!argv.contains(&"Fix the bug".to_string()));
    assert_eq!(calls[0]["stdin"], "Fix the bug");
    assert_eq!(calls[0]["HOME"], iso_home.to_string_lossy().as_ref());
    assert_eq!(calls[0]["OPENCODE_DISABLE_AUTOUPDATE"], "1");
    assert!(calls[0]["XDG_CONFIG_HOME"].is_null());

    // Transcript & summed usage (reasoning folded into output_tokens)
    let roles: Vec<&str> = res.transcript.iter().map(|t| t.role.as_str()).collect();
    assert_eq!(roles, vec!["tool_use", "tool_result", "assistant"]);
    assert_eq!(res.transcript[0].tool_name.as_deref(), Some("read"));
    assert_eq!(
        res.transcript[1].tool_output.as_deref(),
        Some("1: hello caliper")
    );
    assert_eq!(res.final_output, "hello caliper");
    let usage = res.usage.expect("usage");
    assert_eq!(usage.input_tokens, Some(23299 + 218));
    assert_eq!(usage.output_tokens, Some(105 + 5 + 3));
    assert_eq!(usage.cache_read_tokens, Some(1792 + 25088));
    assert_eq!(usage.cache_creation_tokens, Some(7));
    assert_eq!(res.effort.as_deref(), Some("low"));
    assert_eq!(res.effort_source, Some(EffortSource::Named));

    // Omitting model & effort
    let ctx2 = run_context(
        tmp.path().join("iso2").to_string_lossy(),
        work.to_string_lossy(),
    );
    get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx2)
        .unwrap();
    let calls2 = read_calls(&log);
    let argv2: Vec<String> = calls2[1]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(!argv2.contains(&"--model".to_string()));
    assert!(!argv2.contains(&"--variant".to_string()));
}

#[test]
fn opencode_mcp_staging_longest_prefix_and_disabled_user_server() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    let tool_events = vec![
        json!({"type": "tool_use", "part": {"tool": "mail_archive_read", "state": {"output": "ok"}}}),
        json!({"type": "tool_use", "part": {"tool": "mail_send", "state": {"output": "ok"}}}),
        json!({"type": "tool_use", "part": {"tool": "todowrite", "state": {"output": "ok"}}}),
    ];
    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_opencode(tmp.path(), &log, &jsonl(&tool_events), "", 0, 0, "", None);
    clean_oc_env(&mut env, &real_home, Some(&cli));

    let echo_py = echo_server_fixture();
    let echo_arg = echo_py.to_string_lossy().into_owned();
    let mut mail_srv = mcp_stdio(python_bin(), vec![&echo_arg]);
    mail_srv.env.insert("K".to_string(), "v".to_string());
    let mut archive_srv = McpServer::remote("http", "https://x/mcp");
    archive_srv.headers.insert("A".to_string(), "b".to_string());

    let mut servers = IndexMap::new();
    servers.insert("mail".to_string(), mail_srv);
    servers.insert("mail.archive".to_string(), archive_srv);

    let mut ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    ctx.mcp_servers = Some(servers);

    let res = get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx)
        .unwrap();

    let names: Vec<&str> = res
        .transcript
        .iter()
        .filter(|t| t.role == "tool_use")
        .map(|t| t.tool_name.as_deref().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["mcp__mail.archive__read", "mcp__mail__send", "todowrite"]
    );

    let cfg_path = iso_home.join(".config/opencode/opencode.json");
    let written: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(
        written["mcp"],
        json!({
            "mail": {
                "type": "local",
                "command": [python_bin(), echo_arg],
                "environment": {"K": "v"}
            },
            "mail.archive": {
                "type": "remote",
                "url": "https://x/mcp",
                "headers": {"A": "b"}
            }
        })
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Disabled user MCP server does NOT normalize prefixes and is omitted from loaded customizations
    let xdg_cfg = tmp.path().join("xdg-cfg");
    fs::create_dir_all(xdg_cfg.join("opencode")).unwrap();
    fs::write(
        xdg_cfg.join("opencode/opencode.json"),
        json!({
            "mcp": {
                "web": {"type": "local", "command": ["web-mcp"], "enabled": false},
                "mail": {"type": "local", "command": ["mail-mcp"], "enabled": true}
            }
        })
        .to_string(),
    )
    .unwrap();
    env.set("XDG_CONFIG_HOME", &xdg_cfg.to_string_lossy());

    let evs2 = vec![
        json!({"type": "tool_use", "part": {"tool": "web_fetch", "state": {"output": "ok"}}}),
        json!({"type": "tool_use", "part": {"tool": "mail_send", "state": {"output": "ok"}}}),
    ];
    let cli2 = make_fake_opencode(
        &tmp.path().join("c2"),
        &log,
        &jsonl(&evs2),
        "",
        0,
        0,
        "",
        None,
    );
    env.set("OPENCODE_CLI_PATH", &cli2.to_string_lossy());
    let mut ctx2 = run_context(
        tmp.path().join("iso2").to_string_lossy(),
        work.to_string_lossy(),
    );
    ctx2.user_customizations = true;
    let res2 = get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx2)
        .unwrap();
    let names2: Vec<&str> = res2
        .transcript
        .iter()
        .filter(|t| t.role == "tool_use")
        .map(|t| t.tool_name.as_deref().unwrap())
        .collect();
    assert_eq!(names2, vec!["web_fetch", "mcp__mail__send"]);
    assert_eq!(
        res2.loaded_user_customizations,
        Some(vec![
            "mcp:mail".to_string(),
            "settings:opencode.json".to_string(),
        ])
    );
}

#[test]
fn opencode_config_merging_jsonc_v2_and_isolated_allowlist() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let oc_dir = real_home.join(".config/opencode");
    let work = tmp.path().join("work");
    fs::create_dir_all(&oc_dir).unwrap();
    fs::create_dir_all(&work).unwrap();

    // 0-byte config.json + BOM + V2 shorthands in opencode.json + JSONC comments & trailing commas in opencode.jsonc
    fs::write(oc_dir.join("config.json"), "").unwrap();
    fs::write(
        oc_dir.join("opencode.json"),
        format!(
            "\u{feff}{}",
            json!({
                "model": {"providerID": "local", "model": "v2"},
                "provider": {"local": {"name": "Local", "options": {"baseURL": "http://old", "apiKey": "k"}}},
                "permission": "allow",
                "mcp": {
                    "servers": {
                        "echo": {"type": "local", "command": ["user-echo"]},
                        "keep": {"type": "local", "command": ["keep-cmd"]}
                    },
                    "timeout": {"catalog": 5000, "execution": 5000}
                },
                "agents": {
                    "reviewer": {"system": "Review carefully.", "model": {"providerID": "openai", "model": "gpt-6"}}
                }
            })
        ),
    )
    .unwrap();
    fs::write(
        oc_dir.join("opencode.jsonc"),
        r#"{
          // override baseURL and permission
          "provider": {"local": {"options": {"baseURL": "http://new"}}},
          "permission": {"bash": "deny"},
          "agent": {"reviewer": {"description": "Code reviewer"}},
        }"#,
    )
    .unwrap();

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_opencode(tmp.path(), &log, "", "", 0, 0, "", None);
    clean_oc_env(&mut env, &real_home, Some(&cli));

    // 1. Isolated keeps only allowlist keys
    let iso1 = tmp.path().join("iso-isolated");
    let res1 = get_harness("opencode", None, None)
        .unwrap()
        .run(&run_context(iso1.to_string_lossy(), work.to_string_lossy()))
        .unwrap();
    let cfg1: Value = serde_json::from_str(
        &fs::read_to_string(iso1.join(".config/opencode/opencode.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        cfg1,
        json!({
            "model": "local/v2",
            "provider": {"local": {"name": "Local", "options": {"baseURL": "http://new", "apiKey": "k"}}}
        })
    );
    assert_eq!(res1.loaded_user_customizations, None);

    // 2. User customizations keeps merged V2->V1 config and excludes ablated spec MCP server
    let iso2 = tmp.path().join("iso-user");
    let mut ctx2 = run_context(iso2.to_string_lossy(), work.to_string_lossy());
    ctx2.user_customizations = true;
    ctx2.mcp_servers = Some(IndexMap::new());
    ctx2.spec_mcp_names = BTreeSet::from(["echo".to_string()]);
    let res2 = get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx2)
        .unwrap();
    let cfg2: Value = serde_json::from_str(
        &fs::read_to_string(iso2.join(".config/opencode/opencode.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(cfg2["model"], "local/v2");
    assert_eq!(cfg2["permission"], json!({"*": "allow", "bash": "deny"}));
    assert_eq!(cfg2["experimental"]["mcp_timeout"], 5000);
    assert_eq!(
        cfg2["agent"]["reviewer"],
        json!({"prompt": "Review carefully.", "model": "openai/gpt-6", "description": "Code reviewer"})
    );
    assert!(!cfg2.as_object().unwrap().contains_key("agents"));
    let mcp_keys: Vec<&String> = cfg2["mcp"].as_object().unwrap().keys().collect();
    assert_eq!(mcp_keys, vec!["keep"]);
    let loaded = res2.loaded_user_customizations.unwrap();
    assert!(loaded.contains(&"mcp:keep".to_string()));
    assert!(!loaded.contains(&"mcp:echo".to_string()));
    assert!(loaded.contains(&"settings:config.json".to_string()));
    assert!(loaded.contains(&"settings:opencode.json".to_string()));
    assert!(loaded.contains(&"settings:opencode.jsonc".to_string()));
}

#[test]
fn opencode_wellknown_auth_guard_isolated_declared_and_allowed() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let xdg_data = tmp.path().join("user-data");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(xdg_data.join("opencode")).unwrap();
    fs::create_dir_all(&work).unwrap();

    // Include UTF-8 BOM on auth.json
    let auth_bytes = format!(
        "\u{feff}{}",
        json!({
            "provider": {"type": "oauth", "key": "normal-secret"},
            "https://private.example": {
                "type": "wellknown",
                "key": "PRIVATE_KEY",
                "token": "private-token"
            }
        })
    );
    fs::write(xdg_data.join("opencode/auth.json"), &auth_bytes).unwrap();

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_opencode(tmp.path(), &log, "", "", 0, 0, "", None);
    clean_oc_env(&mut env, &real_home, Some(&cli));
    env.set("XDG_DATA_HOME", &xdg_data.to_string_lossy());

    // 1. Isolated attempt refuses wellknown without leaking secrets
    let err_iso = get_harness("opencode", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso1").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    match err_iso {
        HarnessError::Configuration(m) => {
            assert!(m.contains("remote settings"), "{m}");
            assert!(m.contains("--user-customizations"), "{m}");
            for secret in [
                "private.example",
                "PRIVATE_KEY",
                "private-token",
                "normal-secret",
            ] {
                assert!(!m.contains(secret), "leaked {secret} in {m}");
            }
        }
        other => panic!("expected Configuration, got {other:?}"),
    }

    // 2. User customizations + ablated/declared MCP still refuses
    let mut ctx_ab = run_context(
        tmp.path().join("iso2").to_string_lossy(),
        work.to_string_lossy(),
    );
    ctx_ab.user_customizations = true;
    ctx_ab.mcp_servers = Some(IndexMap::new());
    ctx_ab.spec_mcp_names = BTreeSet::from(["echo".to_string()]);
    let err_mcp = get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx_ab)
        .unwrap_err();
    assert!(
        matches!(err_mcp, HarnessError::Configuration(ref m) if m.contains("declared or ablated"))
    );

    // 3. User customizations + NO declared MCP is allowed and records mcp:(not listed)
    let iso_ok = tmp.path().join("iso3");
    let mut ctx_ok = run_context(iso_ok.to_string_lossy(), work.to_string_lossy());
    ctx_ok.user_customizations = true;
    let res_ok = get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx_ok)
        .unwrap();
    assert_eq!(
        res_ok.loaded_user_customizations,
        Some(vec!["mcp:(not listed)".to_string()])
    );
    assert_eq!(
        fs::read_to_string(iso_ok.join(".local/share/opencode/auth.json")).unwrap(),
        auth_bytes
    );

    // 4. Normal api/oauth auth works isolated
    fs::write(
        xdg_data.join("opencode/auth.json"),
        r#"{"openai": {"type": "oauth"}}"#,
    )
    .unwrap();
    let iso_norm = tmp.path().join("iso4");
    let res_norm = get_harness("opencode", None, None)
        .unwrap()
        .run(&run_context(
            iso_norm.to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap();
    assert_eq!(res_norm.loaded_user_customizations, None);
    assert_eq!(
        fs::read_to_string(iso_norm.join(".local/share/opencode/auth.json")).unwrap(),
        r#"{"openai": {"type": "oauth"}}"#
    );
}

#[test]
fn opencode_user_directories_symlinks_rules_and_singular_skill() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let xdg_cfg = tmp.path().join("user-config");
    let real = xdg_cfg.join("opencode");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    fs::create_dir_all(real.join("plugins")).unwrap();
    fs::create_dir_all(real.join("agents")).unwrap();
    fs::create_dir_all(real.join("tools")).unwrap();
    fs::create_dir_all(real.join("modes/empty-subdir")).unwrap();
    fs::create_dir_all(real.join("skill/solo")).unwrap();
    fs::write(real.join("AGENTS.md"), "Follow rules.").unwrap();
    fs::write(
        real.join("skill/solo/SKILL.md"),
        "---\nname: solo\ndescription: singular\n---\nUse solo.",
    )
    .unwrap();
    fs::write(
        real.join("plugins/probe.js"),
        "export default async () => ({})",
    )
    .unwrap();
    fs::write(real.join("tools/.DS_Store"), b"\x00\x00").unwrap();

    #[cfg(unix)]
    {
        let shared = tmp.path().join("shared");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("review.md"), "Shared reviewer.").unwrap();
        std::os::unix::fs::symlink("../../../shared/review.md", real.join("agents/review.md"))
            .unwrap();
        std::os::unix::fs::symlink("missing.md", real.join("agents/dangling.md")).unwrap();
    }
    #[cfg(not(unix))]
    {
        fs::write(real.join("agents/review.md"), "Shared reviewer.").unwrap();
    }

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_opencode(tmp.path(), &log, "", "", 0, 0, "", None);
    clean_oc_env(&mut env, &real_home, Some(&cli));
    env.set("XDG_CONFIG_HOME", &xdg_cfg.to_string_lossy());

    let iso = tmp.path().join("iso");
    let mut ctx = run_context(iso.to_string_lossy(), work.to_string_lossy());
    ctx.user_customizations = true;
    let res = get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx)
        .unwrap();

    assert_eq!(
        res.loaded_user_customizations,
        Some(vec![
            "plugin:plugins/".to_string(),
            "rules:AGENTS.md".to_string(),
            "settings:agents/".to_string(),
            "skill:solo".to_string(),
        ])
    );
    let copied = iso.join(".config/opencode");
    assert_eq!(
        fs::read_to_string(copied.join("agents/review.md")).unwrap(),
        "Shared reviewer."
    );
    #[cfg(unix)]
    assert!(fs::symlink_metadata(copied.join("agents/dangling.md"))
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn opencode_refusals_xdg_validation_db_model_and_judge() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();
    let log = tmp.path().join("calls.jsonl");

    // 1. Invalid XDG_CONFIG_HOME
    let cli = make_fake_opencode(tmp.path(), &log, "", "", 0, 0, "", None);
    clean_oc_env(&mut env, &real_home, Some(&cli));
    env.set(
        "XDG_CONFIG_HOME",
        &tmp.path().join("missing").to_string_lossy(),
    );
    let xdg_err = get_harness("opencode", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso1").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    assert!(matches!(xdg_err, HarnessError::Configuration(ref m) if m.contains("XDG_CONFIG_HOME")));
    env.remove("XDG_CONFIG_HOME");

    // 2. Rejected 401 key -> LoginRequired with `opencode auth login`
    let auth_ev = json!({
        "type": "error",
        "error": {"name": "APIError", "data": {"message": "invalid x-api-key", "statusCode": 401}}
    });
    let cli_401 = make_fake_opencode(
        &tmp.path().join("c401"),
        &log,
        &serde_json::to_string(&auth_ev).unwrap(),
        "",
        1,
        0,
        "",
        None,
    );
    env.set("OPENCODE_CLI_PATH", &cli_401.to_string_lossy());
    let err_401 = get_harness("opencode", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso2").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    match err_401 {
        HarnessError::LoginRequired {
            message,
            backend,
            command,
        } => {
            assert_eq!(backend, "opencode");
            assert!(
                message.contains("APIError (401): invalid x-api-key"),
                "{message}"
            );
            assert_eq!(
                command,
                Some(vec![
                    cli_401.to_string_lossy().into_owned(),
                    "auth".to_string(),
                    "login".to_string(),
                ])
            );
        }
        other => panic!("expected LoginRequired, got {other:?}"),
    }

    // 3. Unknown model in stderr log -> Configuration
    let unk_stream = json!({
        "type": "error",
        "error": {"name": "UnknownError", "data": {"message": "Unexpected server error."}}
    });
    let unk_log =
        "level=ERROR error=\"ProviderModelNotFoundError: Model not found: opencode/bogus.\"";
    let cli_unk = make_fake_opencode(
        &tmp.path().join("cunk"),
        &log,
        &serde_json::to_string(&unk_stream).unwrap(),
        unk_log,
        1,
        0,
        "",
        None,
    );
    env.set("OPENCODE_CLI_PATH", &cli_unk.to_string_lossy());
    let err_unk = get_harness("opencode", Some("opencode/bogus"), None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso3").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    match err_unk {
        HarnessError::Configuration(m) => {
            assert!(m.contains("Model not found: opencode/bogus."), "{m}");
            assert!(m.contains("opencode models"), "{m}");
            assert!(m.contains("--model opencode:<provider>/<model>"), "{m}");
        }
        other => panic!("expected Configuration, got {other:?}"),
    }

    // 4. Attempt DB model filters by sessionID & ignores variant (effort stays Named / None)
    let db_rows = json!([
        {"sid": "ses_main", "ts": 10, "info": {"role": "assistant", "providerID": "openai", "modelID": "gpt-6.1-terra", "variant": "high"}},
        {"sid": "ses_subagent", "ts": 20, "info": {"role": "assistant", "providerID": "openai", "modelID": "small-helper", "variant": "low"}}
    ]);
    let main_stream = json!({"type": "text", "sessionID": "ses_main", "part": {"text": "OK"}});
    let cli_db = make_fake_opencode(
        &tmp.path().join("cdb"),
        &log,
        &serde_json::to_string(&main_stream).unwrap(),
        "",
        0,
        0,
        "",
        Some(&db_rows.to_string()),
    );
    env.set("OPENCODE_CLI_PATH", &cli_db.to_string_lossy());
    let res_no_eff = get_harness("opencode", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso4").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap();
    assert_eq!(
        res_no_eff.resolved_model.as_deref(),
        Some("openai/gpt-6.1-terra")
    );
    assert_eq!(res_no_eff.effort, None);
    assert_eq!(res_no_eff.effort_source, None);

    let res_named = get_harness("opencode", None, Some("low"))
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso5").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap();
    assert_eq!(res_named.effort.as_deref(), Some("low"));
    assert_eq!(res_named.effort_source, Some(EffortSource::Named));

    // 5. Judge omits --auto, runs in host env, filters user DB by sessionID
    let xdg_data = tmp.path().join("xdg-data");
    write_sqlite_db(
        &xdg_data.join("opencode/opencode.db"),
        &[
            json!({"sid": "ses_judge", "ts": 10, "info": {"role": "assistant", "providerID": "openai", "modelID": "gpt-5.6-terra-fast"}}),
            json!({"sid": "ses_other", "ts": 99, "info": {"role": "assistant", "providerID": "anthropic", "modelID": "other"}}),
        ],
    );
    env.set("XDG_DATA_HOME", &xdg_data.to_string_lossy());

    let j_stream = json!({"type": "text", "sessionID": "ses_judge", "part": {"text": "OK"}});
    let j_log = tmp.path().join("jcalls.jsonl");
    let cli_j = make_fake_opencode(
        &tmp.path().join("cj"),
        &j_log,
        &serde_json::to_string(&j_stream).unwrap(),
        "",
        0,
        0,
        "",
        None,
    );
    env.set("OPENCODE_CLI_PATH", &cli_j.to_string_lossy());
    let j_res = get_harness("opencode", None, None)
        .unwrap()
        .run_prompt("Grade this", &work, 30)
        .unwrap();
    assert_eq!(j_res.text, "OK");
    assert_eq!(
        j_res.resolved_model.as_deref(),
        Some("openai/gpt-5.6-terra-fast")
    );
    let jcalls = read_calls(&j_log);
    let jargv: Vec<String> = jcalls[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(!jargv.contains(&"--auto".to_string()));
    assert_eq!(jcalls[0]["stdin"], "Grade this");
    assert_eq!(jcalls[0]["HOME"], real_home.to_string_lossy().as_ref());
    assert_eq!(jcalls[0]["OPENCODE_DISABLE_AUTOUPDATE"], "1");

    // Without sessionID, judge does NOT read unrelated sessions from user DB
    let j_no_sid = json!({"type": "text", "part": {"text": "OK"}});
    let cli_jn = make_fake_opencode(
        &tmp.path().join("cjn"),
        &j_log,
        &serde_json::to_string(&j_no_sid).unwrap(),
        "",
        0,
        0,
        "",
        None,
    );
    env.set("OPENCODE_CLI_PATH", &cli_jn.to_string_lossy());
    let jn_res = get_harness("opencode", None, None)
        .unwrap()
        .run_prompt("Grade", &work, 30)
        .unwrap();
    assert_eq!(jn_res.resolved_model, None);
}

#[test]
fn opencode_planted_history_import_resume_model_and_agent_deferral() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    // 1. Full history export + import + resume
    let log = tmp.path().join("hcalls.jsonl");
    let cli = make_fake_opencode(&tmp.path().join("ch1"), &log, "", "", 0, 0, "", None);
    clean_oc_env(&mut env, &real_home, Some(&cli));

    let iso1 = tmp.path().join("iso1");
    let mut ctx1 = run_context(iso1.to_string_lossy(), work.to_string_lossy());
    ctx1.model = Some("local/test".to_string());
    ctx1.prompt = "Finish it.".to_string();
    ctx1.history = Some(vec![
        PlantedTurn {
            user: Some("What's in vault.txt?".to_string()),
            assistant: None,
            shell: Vec::new(),
        },
        PlantedTurn {
            user: None,
            assistant: Some("Reading it.".to_string()),
            shell: vec![PlantedShellCall {
                run: "cat vault.txt".to_string(),
                output: "PURPLE-OTTER-42".to_string(),
            }],
        },
    ]);
    get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx1)
        .unwrap();

    let calls = read_calls(&log);
    assert_eq!(calls.len(), 2);
    let imp_argv: Vec<String> = calls[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let run_argv: Vec<String> = calls[1]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(imp_argv[1], "import");
    assert_eq!(calls[0]["HOME"], iso1.to_string_lossy().as_ref());
    let exported: Value = serde_json::from_str(&fs::read_to_string(&imp_argv[2]).unwrap()).unwrap();
    assert_eq!(exported["info"]["version"], "1.19.5");
    assert!(exported["info"]["id"].as_str().unwrap().starts_with("ses_"));
    assert_eq!(
        run_argv[run_argv.iter().position(|a| a == "--session").unwrap() + 1],
        exported["info"]["id"].as_str().unwrap()
    );
    let msgs = exported["messages"].as_array().unwrap();
    assert_eq!(msgs[0]["info"]["role"], "user");
    assert_eq!(msgs[1]["info"]["parentID"], msgs[0]["info"]["id"]);
    assert!(msgs[0]["info"]["id"].as_str().unwrap() < msgs[1]["info"]["id"].as_str().unwrap());
    assert_eq!(msgs[1]["parts"][1]["tool"], "bash");
    assert_eq!(msgs[1]["parts"][1]["state"]["output"], "PURPLE-OTTER-42");

    // 2. Refused BEFORE import when no explicit or configured model
    let log2 = tmp.path().join("hcalls2.jsonl");
    let cli2 = make_fake_opencode(&tmp.path().join("ch2"), &log2, "", "", 0, 0, "", None);
    env.set("OPENCODE_CLI_PATH", &cli2.to_string_lossy());
    let mut ctx_nomodel = run_context(
        tmp.path().join("iso2").to_string_lossy(),
        work.to_string_lossy(),
    );
    ctx_nomodel.history = Some(vec![PlantedTurn {
        user: Some("Earlier".to_string()),
        assistant: None,
        shell: Vec::new(),
    }]);
    let err_no = get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx_nomodel)
        .unwrap_err();
    assert!(
        matches!(err_no, HarnessError::Configuration(ref m) if m.contains("history") && m.contains("requires a model"))
    );
    assert!(
        read_calls(&log2).is_empty(),
        "import must not have been invoked"
    );

    // 3. Configured top-level model in opencode.json is passed via --model
    let oc_dir = real_home.join(".config/opencode");
    fs::create_dir_all(&oc_dir).unwrap();
    fs::write(
        oc_dir.join("opencode.json"),
        r#"{"model": "local/default"}"#,
    )
    .unwrap();
    get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx_nomodel)
        .unwrap();
    let calls3 = read_calls(&log2);
    let run3: Vec<String> = calls3[1]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        run3[run3.iter().position(|a| a == "--model").unwrap() + 1],
        "local/default"
    );

    // 4. Agent-level model in markdown frontmatter (`name: build`) defers (omits --model)
    fs::remove_file(oc_dir.join("opencode.json")).unwrap();
    fs::create_dir_all(oc_dir.join("agents/sub")).unwrap();
    // Nested sub/build.md must NOT satisfy primary `build` agent
    fs::write(
        oc_dir.join("agents/sub/build.md"),
        "---\nmodel: local/sub\n---\nSubagent.",
    )
    .unwrap();
    let mut ctx_user = ctx_nomodel.clone();
    ctx_user.isolated_home = tmp.path().join("iso-sub").to_string_lossy().into_owned();
    ctx_user.user_customizations = true;
    let err_sub = get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx_user)
        .unwrap_err();
    assert!(
        matches!(err_sub, HarnessError::Configuration(ref m) if m.contains("requires a model"))
    );

    // Frontmatter `name: build` selects primary agent -> omits --model
    fs::write(
        oc_dir.join("agents/primary.md"),
        "---\nname: build\nmodel: local/named\n---\nPrimary.",
    )
    .unwrap();
    let log4 = tmp.path().join("hcalls4.jsonl");
    let cli4 = make_fake_opencode(&tmp.path().join("ch4"), &log4, "", "", 0, 0, "", None);
    env.set("OPENCODE_CLI_PATH", &cli4.to_string_lossy());
    ctx_user.isolated_home = tmp.path().join("iso-named").to_string_lossy().into_owned();
    get_harness("opencode", None, None)
        .unwrap()
        .run(&ctx_user)
        .unwrap();
    let calls4 = read_calls(&log4);
    let run4: Vec<String> = calls4[1]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(!run4.contains(&"--model".to_string()));

    // 5. Failed import strips ANSI and raises Configuration
    let cli_fail = make_fake_opencode(
        &tmp.path().join("chfail"),
        &log4,
        "",
        "",
        0,
        1,
        "\x1b[91mError: \x1b[0mMissing key",
        None,
    );
    env.set("OPENCODE_CLI_PATH", &cli_fail.to_string_lossy());
    let err_imp = get_harness("opencode", Some("local/test"), None)
        .unwrap()
        .run(&ctx1)
        .unwrap_err();
    assert!(
        matches!(err_imp, HarnessError::Configuration(ref m) if m.contains("Error: Missing key"))
    );
}
