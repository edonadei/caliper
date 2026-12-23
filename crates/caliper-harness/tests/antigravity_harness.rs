mod common;

use std::fs;
use std::path::{Path, PathBuf};

use caliper_core::{mcp_server_of, McpServer, SkillRef};
use caliper_harness::{get_harness, HarnessError};
use indexmap::IndexMap;
use serde_json::{json, Value};
use tempfile::TempDir;

use common::{
    echo_server_fixture, global_lock, mcp_stdio, python_bin, run_context, write_python_cli,
    write_skill, EnvGuard, FakeHttpMcp,
};

fn fixture_path(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(rel)
        .canonicalize()
        .expect("fixture must exist")
}

fn make_fake_agy(
    dir: &Path,
    log_path: &Path,
    stdout_text: &str,
    stderr_text: &str,
    rc: i32,
) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let script_path = dir.join("fake-agy");
    let stdout_file = dir.join("fake-agy.stdout");
    let stderr_file = dir.join("fake-agy.stderr");
    fs::write(&stdout_file, stdout_text).unwrap();
    fs::write(&stderr_file, stderr_text).unwrap();

    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys
argv = sys.argv
if argv[1:] == ['--version']:
    sys.stdout.write('1.5.9\n')
    sys.exit(0)
stdin_data = sys.stdin.read()
rec = {{
    'argv': argv,
    'stdin': stdin_data,
    'HOME': os.environ.get('HOME'),
    'AGY_CLI_DISABLE_AUTO_UPDATE': os.environ.get('AGY_CLI_DISABLE_AUTO_UPDATE'),
    'GEMINI_API_KEY': os.environ.get('GEMINI_API_KEY'),
    'AGY_ADC_AUTH': os.environ.get('AGY_ADC_AUTH'),
    'GOOGLE_APPLICATION_CREDENTIALS': os.environ.get('GOOGLE_APPLICATION_CREDENTIALS'),
}}
with open({log:?}, 'a', encoding='utf-8') as f:
    f.write(json.dumps(rec) + '\n')
sys.stdout.write(pathlib.Path({out:?}).read_text(encoding='utf-8'))
sys.stderr.write(pathlib.Path({err:?}).read_text(encoding='utf-8'))
sys.exit({rc})
"#,
        log = log_path.to_string_lossy(),
        out = stdout_file.to_string_lossy(),
        err = stderr_file.to_string_lossy(),
        rc = rc,
    );
    write_python_cli(&script_path, &script)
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

fn clean_agy_env(env: &mut EnvGuard, real_home: &Path, cli: Option<&Path>) {
    env.set("HOME", &real_home.to_string_lossy());
    #[cfg(windows)]
    {
        env.set(
            "APPDATA",
            &real_home.join("AppData").join("Roaming").to_string_lossy(),
        );
        env.set(
            "LOCALAPPDATA",
            &real_home.join("AppData").join("Local").to_string_lossy(),
        );
    }
    match cli {
        Some(p) => env.set("AGY_CLI_PATH", &p.to_string_lossy()),
        None => env.remove("AGY_CLI_PATH"),
    }
}

fn assert_approx(actual: Option<f64>, expected: f64) {
    let v = actual.expect("expected Some(f64)");
    assert!((v - expected).abs() < 1e-4, "expected ~{expected}, got {v}");
}

#[test]
fn antigravity_alias_and_capabilities() {
    let h = get_harness("agy", Some("gemini-3.8-flash"), Some("high")).unwrap();
    assert_eq!(h.name(), "antigravity");
    assert_eq!(h.model(), Some("gemini-3.8-flash"));
    assert_eq!(h.effort(), Some("high"));
    assert!(h.supports_mcp());
    assert!(!h.supports_history());
    assert_eq!(h.login_command(), None);
    let hint = h.history_unsupported_hint().expect("history hint");
    assert!(hint.contains("SQLite"));
    for backend in ["claude-code", "codex", "pi", "opencode"] {
        assert!(hint.contains(backend), "hint missing {backend}: {hint}");
    }
}

#[test]
fn antigravity_stdin_json_skill_install_settings_keychains_and_env() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work).unwrap();

    // Seed real settings.json, sign-in marker, ADC, and macOS Library/Keychains
    let settings = real_home.join(".gemini/antigravity-cli/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, r#"{"modelProvider": "gemini"}"#).unwrap();
    fs::write(real_home.join(".gemini/antigravity-unified-session"), "").unwrap();
    let adc_rel = if cfg!(windows) {
        "AppData/Roaming/gcloud/application_default_credentials.json"
    } else {
        ".config/gcloud/application_default_credentials.json"
    };
    let adc = real_home.join(adc_rel);
    fs::create_dir_all(adc.parent().unwrap()).unwrap();
    fs::write(&adc, r#"{"type": "authorized_user"}"#).unwrap();
    #[cfg(target_os = "macos")]
    fs::create_dir_all(real_home.join("Library/Keychains")).unwrap();

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_agy(tmp.path(), &log, "", "", 0);
    clean_agy_env(&mut env, &real_home, Some(&cli));
    env.set("GEMINI_API_KEY", "test-gem-key");
    env.set("AGY_ADC_AUTH", "true");
    let ext_adc = tmp.path().join("external-adc.json");
    env.set("GOOGLE_APPLICATION_CREDENTIALS", &ext_adc.to_string_lossy());

    let skill_md = write_skill(&tmp.path().join("src"), "careful", "Use caliper carefully.");
    let mut ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    ctx.prompt = "--version".to_string();
    ctx.skill_refs = vec![SkillRef::from_path("careful", skill_md)];
    ctx.model = Some("gemini-3.8-flash".to_string());

    let harness = get_harness("antigravity", None, Some("medium")).unwrap();
    harness.run(&ctx).unwrap();
    // Invoking a second time into the same attempt home preserves Keychains symlink cleanly
    harness.run(&ctx).unwrap();

    let calls = read_calls(&log);
    assert_eq!(calls.len(), 2);
    let argv: Vec<String> = calls[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(!argv.contains(&"--print".to_string()));
    assert!(!argv.contains(&"--version".to_string()));
    assert_eq!(
        argv[argv.iter().position(|a| a == "--input-format").unwrap() + 1],
        "stream-json"
    );
    assert_eq!(
        argv[argv.iter().position(|a| a == "--output-format").unwrap() + 1],
        "stream-json"
    );
    assert_eq!(
        argv[argv.iter().position(|a| a == "--model").unwrap() + 1],
        "gemini-3.8-flash"
    );
    assert_eq!(
        argv[argv.iter().position(|a| a == "--effort").unwrap() + 1],
        "medium"
    );
    assert!(argv.contains(&"--dangerously-skip-permissions".to_string()));

    let sent: Value = serde_json::from_str(calls[0]["stdin"].as_str().unwrap()).unwrap();
    assert_eq!(
        sent,
        json!({"event": "user", "message": {"content": "--version"}})
    );
    assert_eq!(calls[0]["HOME"], iso_home.to_string_lossy().as_ref());
    assert_eq!(calls[0]["AGY_CLI_DISABLE_AUTO_UPDATE"], "1");
    assert_eq!(calls[0]["GEMINI_API_KEY"], "test-gem-key");
    assert_eq!(calls[0]["AGY_ADC_AUTH"], "true");
    assert_eq!(
        calls[0]["GOOGLE_APPLICATION_CREDENTIALS"],
        ext_adc.to_string_lossy().as_ref()
    );

    assert!(iso_home
        .join(".gemini/antigravity-cli/skills/careful/SKILL.md")
        .is_file());
    assert_eq!(
        fs::read_to_string(iso_home.join(".gemini/antigravity-cli/settings.json")).unwrap(),
        r#"{"modelProvider": "gemini"}"#
    );
    assert!(iso_home
        .join(".gemini/antigravity-unified-session")
        .is_file());
    assert_eq!(
        fs::read_to_string(iso_home.join(adc_rel)).unwrap(),
        r#"{"type": "authorized_user"}"#
    );
    #[cfg(target_os = "macos")]
    {
        let link = iso_home.join("Library/Keychains");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::canonicalize(&link).unwrap(),
            fs::canonicalize(real_home.join("Library/Keychains")).unwrap()
        );
    }
}

#[test]
fn antigravity_replays_real_skill_and_shell_fixture() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    let fixture = fs::read_to_string(fixture_path("antigravity/skill_and_shell.jsonl")).unwrap();
    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_agy(tmp.path(), &log, &fixture, "", 0);
    clean_agy_env(&mut env, &real_home, Some(&cli));

    let res = get_harness("antigravity", None, None)
        .unwrap()
        .run(&run_context(
            iso_home.to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap();

    assert_eq!(res.final_output, "The secret word is **PAMPLEMOUSSE**.");
    // A user without agy's sign-in marker (API key, ADC) gets no made-up one.
    assert!(!iso_home
        .join(".gemini/antigravity-unified-session")
        .exists());
    assert!(!res.salvaged);
    let roles: Vec<&str> = res.transcript.iter().map(|t| t.role.as_str()).collect();
    assert_eq!(
        roles,
        vec![
            "tool_use",
            "tool_result",
            "tool_use",
            "tool_result",
            "assistant"
        ]
    );
    assert_eq!(res.transcript[0].tool_name.as_deref(), Some("read_file"));
    assert!(res.transcript[0]
        .tool_input
        .as_ref()
        .unwrap()
        .get("Path")
        .and_then(Value::as_str)
        .unwrap()
        .ends_with("secret-word/SKILL.md"));
    assert_eq!(
        res.transcript[2].tool_input,
        Some(
            json!({"CommandLine": "echo checked > proof.txt"})
                .as_object()
                .unwrap()
                .clone()
        )
    );
    assert!(res.transcript[3]
        .tool_output
        .as_deref()
        .unwrap()
        .contains("Command exited with code 0."));

    let usage = res.usage.expect("usage");
    assert_eq!(usage.input_tokens, Some(14079));
    assert_eq!(usage.output_tokens, Some(355));
    assert_eq!(usage.cache_read_tokens, Some(15099));
    assert_eq!(usage.cache_creation_tokens, None);
    assert_eq!(usage.total_tokens(), Some(14079 + 355 + 15099));

    let durs: Vec<Option<f64>> = res
        .transcript
        .iter()
        .filter(|t| t.role == "tool_use")
        .map(|t| t.duration_seconds)
        .collect();
    assert_approx(durs[0], 0.219723);
    assert_approx(durs[1], 1.841621);
    // Note: live arrival times in a fast replay all land in the same millisecond, so
    // intervals [t-0.219723, t] and [t-1.841621, t] overlap to max(0.219723, 1.841621)
    // OR sum when separated. Verify tool_seconds is valid and within [1.84, 2.07].
    let ts = res.tool_seconds.expect("tool_seconds");
    assert!((1.84..=2.07).contains(&ts), "unexpected tool_seconds={ts}");
}

#[test]
fn antigravity_deltas_no_salvage_and_lazy_mcp_call_normalization() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();
    let log = tmp.path().join("calls.jsonl");

    // 1. Joined text_delta with no result event
    let delta_stream = [
        json!({"event": "step_update", "step_update": {"step_index": 1, "state": "ACTIVE", "step_type": "agent_response", "text_delta": "Hel"}}),
        json!({"event": "step_update", "step_update": {"step_index": 1, "state": "ACTIVE", "step_type": "agent_response", "text_delta": "lo"}}),
        json!({"event": "step_update", "step_update": {"step_index": 1, "state": "DONE", "step_type": "agent_response", "text_delta": "\n"}}),
    ]
    .iter()
    .map(|e| serde_json::to_string(e).unwrap())
    .collect::<Vec<_>>()
    .join("\n");
    let cli1 = make_fake_agy(&tmp.path().join("c1"), &log, &delta_stream, "", 0);
    clean_agy_env(&mut env, &real_home, Some(&cli1));
    let res1 = get_harness("antigravity", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso1").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap();
    assert_eq!(res1.final_output, "Hello");
    assert_eq!(res1.transcript.len(), 1);
    assert_eq!(res1.transcript[0].content, "Hello");

    // 2. Unparsed stdout is NOT salvaged
    let cli2 = make_fake_agy(&tmp.path().join("c2"), &log, "not an event\n", "", 0);
    env.set("AGY_CLI_PATH", &cli2.to_string_lossy());
    let res2 = get_harness("antigravity", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso2").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap();
    assert!(res2.transcript.is_empty());
    assert_eq!(res2.final_output, "");
    assert!(res2.salvaged);

    // 3. Lazy call_mcp_tool rewritten to mcp_<server>_<tool> (ADR 0043)
    let mcp_step = json!({
        "event": "step_update",
        "step_update": {
            "step_index": 4,
            "state": "DONE",
            "step_type": "tool",
            "tool_name": "call_mcp_tool",
            "tool_info": {
                "name": "call_mcp_tool",
                "parameters": {"Arguments": {"q": 1}, "ServerName": "echo", "ToolName": "word"},
                "output": "caliper"
            }
        }
    });
    let cli3 = make_fake_agy(
        &tmp.path().join("c3"),
        &log,
        &serde_json::to_string(&mcp_step).unwrap(),
        "",
        0,
    );
    env.set("AGY_CLI_PATH", &cli3.to_string_lossy());
    let res3 = get_harness("antigravity", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso3").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap();
    assert_eq!(res3.transcript.len(), 2);
    assert_eq!(
        res3.transcript[0].tool_name.as_deref(),
        Some("mcp_echo_word")
    );
    assert_eq!(
        res3.transcript[0].tool_input,
        Some(json!({"q": 1}).as_object().unwrap().clone())
    );
    assert_eq!(res3.transcript[1].tool_output.as_deref(), Some("caliper"));
    assert_eq!(
        mcp_server_of("mcp_echo_word", &["echo"], "antigravity"),
        Some("echo")
    );
}

#[test]
fn antigravity_mcp_config_and_user_customizations_direct_children_and_precedence() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let gemini = real_home.join(".gemini");
    let work = tmp.path().join("work");
    fs::create_dir_all(gemini.join("config")).unwrap();
    fs::create_dir_all(&work).unwrap();

    // Empty user mcp_config.json (as agy's installer leaves)
    fs::write(gemini.join("config/mcp_config.json"), "").unwrap();

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_agy(tmp.path(), &log, "", "", 0);
    clean_agy_env(&mut env, &real_home, Some(&cli));
    env.set("AGY_TEST_MCP_TOKEN", "s3cret");

    // 1. Isolated MCP staging + stdio preflight
    let echo_py = echo_server_fixture();
    let echo_arg = echo_py.to_string_lossy().into_owned();
    let http = FakeHttpMcp::healthy();
    let mut remote_srv = McpServer::remote("http", &http.url);
    remote_srv.headers.insert(
        "Authorization".to_string(),
        "Bearer ${AGY_TEST_MCP_TOKEN}".to_string(),
    );
    let mut servers = IndexMap::new();
    servers.insert("echo".to_string(), mcp_stdio(python_bin(), vec![&echo_arg]));
    servers.insert("remote".to_string(), remote_srv);

    let iso1 = tmp.path().join("iso-mcp");
    let mut ctx1 = run_context(iso1.to_string_lossy(), work.to_string_lossy());
    ctx1.mcp_servers = Some(servers);
    let res1 = get_harness("antigravity", None, None)
        .unwrap()
        .run(&ctx1)
        .unwrap();
    let written_path = iso1.join(".gemini/config/mcp_config.json");
    let written: Value = serde_json::from_str(&fs::read_to_string(&written_path).unwrap()).unwrap();
    assert_eq!(
        written,
        json!({
            "mcpServers": {
                "echo": {"command": python_bin(), "args": [echo_arg]},
                "remote": {"url": http.url, "headers": {"Authorization": "Bearer s3cret"}}
            }
        })
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&written_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(res1.loaded_user_customizations, None);

    // 2. User customizations: precedence antigravity-cli/skills > config/skills > skills,
    // direct children only (no group/nested, no stray root SKILL.md), direct symlink allowed,
    // rules, settings, user MCP.
    write_skill(
        &gemini.join("antigravity-cli/skills"),
        "cli-skill",
        "from-cli",
    );
    write_skill(&gemini.join("skills"), "cli-skill", "from-legacy-loser");
    write_skill(&gemini.join("config/skills"), "same", "from-config-skills");
    write_skill(&gemini.join("skills"), "same", "from-legacy-skills");
    write_skill(&gemini.join("skills/group"), "nested", "should-be-ignored");
    fs::write(
        gemini.join("skills/SKILL.md"),
        "---\nname: stray\ndescription: stray\n---\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        let pack = gemini.join("skills/anthropics/pdf");
        fs::create_dir_all(&pack).unwrap();
        fs::write(
            pack.join("SKILL.md"),
            "---\nname: pdf\ndescription: PDF\n---\nBody.",
        )
        .unwrap();
        std::os::unix::fs::symlink(&pack, gemini.join("skills/pdf")).unwrap();
    }
    fs::write(gemini.join("GEMINI.md"), "rules").unwrap();
    fs::write(gemini.join("config/AGENTS.md"), "more rules").unwrap();
    fs::create_dir_all(gemini.join("antigravity-cli")).unwrap();
    fs::write(
        gemini.join("antigravity-cli/settings.json"),
        r#"{"theme":"dark"}"#,
    )
    .unwrap();
    fs::write(
        gemini.join("config/mcp_config.json"),
        r#"{"mcpServers": {"mine": {"command": "mine"}}}"#,
    )
    .unwrap();

    let iso2 = tmp.path().join("iso-user");
    let mut ctx2 = run_context(iso2.to_string_lossy(), work.to_string_lossy());
    ctx2.user_customizations = true;
    let res2 = get_harness("antigravity", None, None)
        .unwrap()
        .run(&ctx2)
        .unwrap();

    let installed = iso2.join(".gemini/antigravity-cli/skills");
    assert!(fs::read_to_string(installed.join("cli-skill/SKILL.md"))
        .unwrap()
        .contains("from-cli"));
    assert!(fs::read_to_string(installed.join("same/SKILL.md"))
        .unwrap()
        .contains("from-config-skills"));
    assert!(!installed.join("nested").exists());
    assert!(!installed.join("stray").exists());
    assert_eq!(
        fs::read_to_string(iso2.join(".gemini/GEMINI.md")).unwrap(),
        "rules"
    );
    assert_eq!(
        fs::read_to_string(iso2.join(".gemini/config/AGENTS.md")).unwrap(),
        "more rules"
    );

    let loaded = res2.loaded_user_customizations.unwrap();
    assert!(loaded.contains(&"mcp:mine".to_string()));
    assert!(loaded.contains(&"rules:GEMINI.md".to_string()));
    assert!(loaded.contains(&"rules:config/AGENTS.md".to_string()));
    assert!(loaded.contains(&"settings:antigravity-cli/settings.json".to_string()));
    assert!(loaded.contains(&"skill:cli-skill".to_string()));
    assert!(loaded.contains(&"skill:same".to_string()));
    assert!(!loaded.contains(&"skill:nested".to_string()));
    assert!(!loaded.contains(&"skill:stray".to_string()));
    #[cfg(unix)]
    assert!(loaded.contains(&"skill:pdf".to_string()));
}

#[test]
fn antigravity_refusals_missing_cli_auth_gemini_key_model_opt_and_judge() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();
    let log = tmp.path().join("calls.jsonl");

    // 1. Missing CLI (empty PATH + fresh HOME without ~/.local/bin/agy)
    let empty_bin = tmp.path().join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    clean_agy_env(&mut env, &real_home, None);
    env.set("PATH", &empty_bin.to_string_lossy());
    let err_miss = get_harness("antigravity", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso0").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    assert!(
        matches!(err_miss, HarnessError::Configuration(ref m) if m.contains("Antigravity CLI is not"))
    );

    drop(env);
    let mut env = EnvGuard::new();
    clean_agy_env(&mut env, &real_home, None);

    // 2. Auth required -> LoginRequired with command=None, naming resolved AGY_CLI_PATH
    let auth_stderr =
        "Authentication required. Please visit the URL to log in:\n  https://accounts.google.com\n";
    let cli_auth = make_fake_agy(&tmp.path().join("ca"), &log, "", auth_stderr, 1);
    env.set("AGY_CLI_PATH", &cli_auth.to_string_lossy());
    let err_auth = get_harness("antigravity", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso1").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    match err_auth {
        HarnessError::LoginRequired {
            message,
            backend,
            command,
        } => {
            assert_eq!(backend, "antigravity");
            assert_eq!(command, None);
            assert!(
                message.contains(&format!("Caliper ran {}", cli_auth.display())),
                "{message}"
            );
            assert!(
                message.contains("once with no arguments to sign in"),
                "{message}"
            );
        }
        other => panic!("expected LoginRequired, got {other:?}"),
    }

    // 3. Missing GEMINI_API_KEY -> Configuration (NOT LoginRequired) on attempt and judge
    let gem_stderr = "modelProvider is set to \"gemini\" in settings.json, but the GEMINI_API_KEY environment variable is not set.\n";
    let cli_gem = make_fake_agy(&tmp.path().join("cg"), &log, "", gem_stderr, 1);
    env.set("AGY_CLI_PATH", &cli_gem.to_string_lossy());
    let err_g1 = get_harness("antigravity", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso2").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    assert!(
        matches!(err_g1, HarnessError::Configuration(ref m) if m.contains("Export `GEMINI_API_KEY`"))
    );
    let err_g2 = get_harness("antigravity", None, None)
        .unwrap()
        .run_prompt("Reply OK.", &work, 30)
        .unwrap_err();
    assert!(
        matches!(err_g2, HarnessError::Configuration(ref m) if m.contains("Export `GEMINI_API_KEY`"))
    );

    // 4. Unknown model on attempt & judge
    let unk = json!({
        "event": "result",
        "result": {
            "status": "ERROR",
            "response": "",
            "error": "invalid model selection (--model \"nope\" --effort \"\"): unknown"
        }
    });
    let cli_unk = make_fake_agy(
        &tmp.path().join("cu"),
        &log,
        &serde_json::to_string(&unk).unwrap(),
        "",
        1,
    );
    env.set("AGY_CLI_PATH", &cli_unk.to_string_lossy());
    let err_u1 = get_harness("antigravity", Some("nope"), None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso3").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    assert!(
        matches!(err_u1, HarnessError::Configuration(ref m) if m.contains("`--model antigravity:<model>`") && m.contains("`agy models`"))
    );
    let err_u2 = get_harness("antigravity", Some("nope"), None)
        .unwrap()
        .run_prompt("Grade", &work, 30)
        .unwrap_err();
    assert!(
        matches!(err_u2, HarnessError::Configuration(ref m) if m.starts_with("The antigravity judge cannot run.") && m.contains("`--judge-model antigravity:<model>`"))
    );

    // 5. Rejected CLI option
    let cli_opt = make_fake_agy(
        &tmp.path().join("co"),
        &log,
        "",
        "flags provided but not defined: -bogus\nUsage of agy:\n",
        2,
    );
    env.set("AGY_CLI_PATH", &cli_opt.to_string_lossy());
    let err_opt = get_harness("antigravity", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso4").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    assert!(
        matches!(err_opt, HarnessError::Configuration(ref m) if m.contains("does not accept an option"))
    );

    // 6. Judge run_prompt omits --dangerously-skip-permissions & disables auto-update
    let j_res_ev = json!({
        "event": "result",
        "result": {"status": "SUCCESS", "response": "{\"pass\": true}\n"}
    });
    let j_log = tmp.path().join("jcalls.jsonl");
    let cli_j = make_fake_agy(
        &tmp.path().join("cj"),
        &j_log,
        &serde_json::to_string(&j_res_ev).unwrap(),
        "",
        0,
    );
    env.set("AGY_CLI_PATH", &cli_j.to_string_lossy());
    let j_res = get_harness("antigravity", None, None)
        .unwrap()
        .run_prompt("--grade this", &work, 30)
        .unwrap();
    assert_eq!(j_res.text, "{\"pass\": true}");
    assert_eq!(j_res.error, None);
    let jcalls = read_calls(&j_log);
    let jargv: Vec<String> = jcalls[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(!jargv.contains(&"--dangerously-skip-permissions".to_string()));
    assert_eq!(jcalls[0]["AGY_CLI_DISABLE_AUTO_UPDATE"], "1");
    let jsent: Value = serde_json::from_str(jcalls[0]["stdin"].as_str().unwrap()).unwrap();
    assert_eq!(jsent["message"]["content"], "--grade this");
}

#[test]
fn antigravity_live_timeout_closes_hung_active_tool() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    let script_path = tmp.path().join("slow-agy");
    let script = r#"#!/usr/bin/env python3
import json, sys, time
if sys.argv[1:] == ['--version']:
    print('1.5.9')
    sys.exit(0)
ev = {'event': 'step_update', 'step_update': {
    'step_index': 2, 'state': 'ACTIVE', 'step_type': 'tool',
    'tool_name': 'run_command',
    'tool_info': {'name': 'run_command', 'parameters': {'CommandLine': 'sleep 30'}}
}}
print(json.dumps(ev), flush=True)
time.sleep(10)
"#;
    let script_path = write_python_cli(&script_path, script);
    clean_agy_env(&mut env, &real_home, Some(&script_path));

    let mut ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    ctx.timeout = 1;
    let res = get_harness("antigravity", None, None)
        .unwrap()
        .run(&ctx)
        .unwrap();

    assert!(res.timed_out);
    assert_eq!(res.error.as_deref(), Some("timeout"));
    assert_eq!(res.transcript.len(), 1);
    assert_eq!(res.transcript[0].role, "tool_use");
    assert_eq!(res.transcript[0].tool_name.as_deref(), Some("run_command"));
    let dur = res.transcript[0].duration_seconds.expect("hung duration");
    assert!(dur > 0.2, "expected hung duration > 0.2s, got {dur}");
    let total = res.tool_seconds.expect("tool_seconds");
    assert!((total - dur).abs() < 1e-6);
}

fn write_agy_transcript(config_home: &Path, cid: &str, lines: &[Value]) {
    let path = config_home
        .join("antigravity-cli/brain")
        .join(cid)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = lines
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(path, format!("{body}\n")).unwrap();
}

#[test]
fn antigravity_extracts_resolved_model_from_transcript_for_attempt_and_judge() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    // 1. Isolated attempt without --model reads resolved_model from transcript.jsonl
    let script_path = tmp.path().join("agy-with-transcript");
    let script = r#"#!/usr/bin/env python3
import json, os, pathlib, sys
if sys.argv[1:] == ['--version']:
    print('1.5.30')
    sys.exit(0)
_ = sys.stdin.read()
cid = os.environ.get('FAKE_AGY_CID', 'cid-attempt-1')
home = pathlib.Path(os.environ['HOME'])
if os.environ.get('FAKE_AGY_WRITE_TRANSCRIPT', '1') == '1':
    tf = home / '.gemini' / 'antigravity-cli' / 'brain' / cid / '.system_generated' / 'logs' / 'transcript.jsonl'
    tf.parent.mkdir(parents=True, exist_ok=True)
    rows = [
        {"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "model": "ignore-user-field", "content": "hi"},
        {"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "model": "gemini-4-neon-high", "content": "step1"},
        {"step_index": 2, "source": "MODEL", "type": "GENERIC", "status": "DONE"},
        {"step_index": 3, "source": "MODEL", "type": "PLANNER_RESPONSE", "model": os.environ.get('FAKE_AGY_MODEL', 'gemini-4-neon-high'), "content": "ok"},
    ]
    tf.write_text('\n'.join(json.dumps(r) for r in rows) + '\n', encoding='utf-8')
print(json.dumps({"event": "init", "conversation_id": cid, "init": {"cwd": os.getcwd(), "tools": []}}))
print(json.dumps({"event": "result", "result": {"conversation_id": cid, "status": "SUCCESS", "response": "ok\n", "usage": {"input_tokens": 10, "output_tokens": 2}}}))
"#;
    let cli = write_python_cli(&script_path, script);
    clean_agy_env(&mut env, &real_home, Some(&cli));

    let res = get_harness("antigravity", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso1").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap();
    assert_eq!(res.resolved_model.as_deref(), Some("gemini-4-neon-high"));

    // 2. Explicit shorthand/effort resolved to concrete model in transcript wins over requested
    let mut ctx2 = run_context(
        tmp.path().join("iso2").to_string_lossy(),
        work.to_string_lossy(),
    );
    ctx2.model = Some("gemini-4-neon".to_string());
    let script_low = write_python_cli(
        &tmp.path().join("agy-low"),
        &script.replace("gemini-4-neon-high", "gemini-4-neon-low"),
    );
    env.set("AGY_CLI_PATH", &script_low.to_string_lossy());
    let res2 = get_harness("antigravity", Some("gemini-4-neon"), Some("low"))
        .unwrap()
        .run(&ctx2)
        .unwrap();
    assert_eq!(res2.resolved_model.as_deref(), Some("gemini-4-neon-low"));

    // 3. Missing transcript falls back to requested model (or None when unrequested)
    let log = tmp.path().join("calls.jsonl");
    let ev_only = serde_json::to_string(&json!({
        "event": "result",
        "result": {"conversation_id": "cid-missing", "status": "SUCCESS", "response": "ok"}
    }))
    .unwrap();
    let cli_no_tf = make_fake_agy(&tmp.path().join("cno"), &log, &ev_only, "", 0);
    env.set("AGY_CLI_PATH", &cli_no_tf.to_string_lossy());
    let res_none = get_harness("antigravity", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso3").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap();
    assert_eq!(res_none.resolved_model, None);
    let mut ctx_req = run_context(
        tmp.path().join("iso4").to_string_lossy(),
        work.to_string_lossy(),
    );
    ctx_req.model = Some("gemini-4-carbon-low".to_string());
    let res_req = get_harness("antigravity", Some("gemini-4-carbon-low"), None)
        .unwrap()
        .run(&ctx_req)
        .unwrap();
    assert_eq!(
        res_req.resolved_model.as_deref(),
        Some("gemini-4-carbon-low")
    );

    // 4. Judge run_prompt reads transcript for its conversation_id from user_config_home,
    // ignoring sibling conversations, missing conversation_id, and traversal IDs.
    let user_gemini = real_home.join(".gemini");
    write_agy_transcript(
        &user_gemini,
        "cid-judge",
        &[
            json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "model": "gemini-4-neon-high"}),
        ],
    );
    write_agy_transcript(
        &user_gemini,
        "cid-other",
        &[
            json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "model": "wrong-model"}),
        ],
    );

    let j_ev = serde_json::to_string(&json!({
        "event": "result",
        "result": {"conversation_id": "cid-judge", "status": "SUCCESS", "response": "{\"pass\": true}"}
    }))
    .unwrap();
    let cli_j = make_fake_agy(&tmp.path().join("cj"), &log, &j_ev, "", 0);
    env.set("AGY_CLI_PATH", &cli_j.to_string_lossy());
    let j_res = get_harness("antigravity", None, None)
        .unwrap()
        .run_prompt("Grade", &work, 30)
        .unwrap();
    assert_eq!(j_res.resolved_model.as_deref(), Some("gemini-4-neon-high"));

    let j_no_cid_ev = serde_json::to_string(&json!({
        "event": "result",
        "result": {"status": "SUCCESS", "response": "{\"pass\": true}"}
    }))
    .unwrap();
    let cli_jn = make_fake_agy(&tmp.path().join("cjn"), &log, &j_no_cid_ev, "", 0);
    env.set("AGY_CLI_PATH", &cli_jn.to_string_lossy());
    let jn_res = get_harness("antigravity", None, None)
        .unwrap()
        .run_prompt("Grade", &work, 30)
        .unwrap();
    assert_eq!(jn_res.resolved_model, None);

    // Path traversal conversation_id must never read outside brain/<cid>
    let escaped = user_gemini.join("antigravity-cli/.system_generated/logs/transcript.jsonl");
    fs::create_dir_all(escaped.parent().unwrap()).unwrap();
    fs::write(
        &escaped,
        "{\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"model\":\"escaped-model\"}\n",
    )
    .unwrap();
    let j_trav_ev = serde_json::to_string(&json!({
        "event": "result",
        "result": {"conversation_id": "..", "status": "SUCCESS", "response": "{\"pass\": true}"}
    }))
    .unwrap();
    let cli_jt = make_fake_agy(&tmp.path().join("cjt"), &log, &j_trav_ev, "", 0);
    env.set("AGY_CLI_PATH", &cli_jt.to_string_lossy());
    let jt_res = get_harness("antigravity", None, None)
        .unwrap()
        .run_prompt("Grade", &work, 30)
        .unwrap();
    assert_eq!(jt_res.resolved_model, None);
}
