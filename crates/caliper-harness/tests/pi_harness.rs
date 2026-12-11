mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use caliper_core::{
    mcp_server_of, EffortSource, McpServer, PlantedShellCall, PlantedTurn, RefusalKind, SkillRef,
};
use caliper_harness::{get_harness, resolve_environment, HarnessError};
use indexmap::IndexMap;
use serde_json::{json, Value};
use tempfile::TempDir;

use common::{
    echo_server_fixture, global_lock, mcp_stdio, python_bin, run_context, simple_spec, simple_task,
    write_skill, EnvGuard,
};

fn fixture_path(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(rel)
        .canonicalize()
        .expect("fixture must exist")
}

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Write a fake `pi` executable that logs invocations to `log_path` and emits `stdout`/`stderr`/`rc`.
fn make_fake_pi(
    dir: &Path,
    log_path: &Path,
    stdout_text: &str,
    stderr_text: &str,
    rc: i32,
) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let script_path = dir.join("fake-pi");
    let stdout_file = dir.join("fake-pi.stdout");
    let stderr_file = dir.join("fake-pi.stderr");
    fs::write(&stdout_file, stdout_text).unwrap();
    fs::write(&stderr_file, stderr_text).unwrap();

    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys
argv = sys.argv
if argv[1:] == ['--version']:
    sys.stdout.write('0.80.2\n')
    sys.exit(0)
stdin_data = sys.stdin.read()
rec = {{
    'argv': argv,
    'stdin': stdin_data,
    'HOME': os.environ.get('HOME'),
    'PI_CODING_AGENT_DIR': os.environ.get('PI_CODING_AGENT_DIR'),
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

fn clean_pi_env(env: &mut EnvGuard, real_home: &Path, cli: Option<&Path>) {
    env.set("HOME", &real_home.to_string_lossy());
    env.remove("PI_CODING_AGENT_DIR");
    match cli {
        Some(p) => env.set("PI_CLI_PATH", &p.to_string_lossy()),
        None => env.remove("PI_CLI_PATH"),
    }
}

fn jsonl(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn pi_installs_skill_passes_no_preload_flag_and_isolated_env() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_pi(tmp.path(), &log, "", "", 0);
    clean_pi_env(&mut env, &real_home, Some(&cli));

    let skill_md = write_skill(&tmp.path().join("src"), "careful", "Use caliper carefully.");
    let mut ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    ctx.prompt = "Validate the spec".to_string();
    ctx.skill_refs = vec![SkillRef::from_path("careful", skill_md)];
    ctx.model = Some("claude-sonnet-4-6".to_string());

    let harness = get_harness("pi", None, Some("low")).unwrap();
    assert_eq!(harness.name(), "pi");
    assert!(harness.supports_mcp());
    assert!(!harness.speaks_modern_mcp());
    assert!(harness.supports_history());
    assert_eq!(harness.login_command(), None);

    harness.run(&ctx).unwrap();

    let calls = read_calls(&log);
    assert_eq!(calls.len(), 1);
    let argv: Vec<String> = calls[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(argv.contains(&"--print".to_string()));
    let mode_pos = argv.iter().position(|a| a == "--mode").unwrap();
    assert_eq!(argv[mode_pos + 1], "json");
    assert!(argv.contains(&"--no-session".to_string()));
    assert!(argv.contains(&"--approve".to_string()));
    assert!(!argv.contains(&"--skill".to_string()));
    assert!(!argv.contains(&"--no-tools".to_string()));
    assert!(!argv.contains(&"--no-mcp".to_string()));
    let model_pos = argv.iter().position(|a| a == "--model").unwrap();
    assert_eq!(argv[model_pos + 1], "claude-sonnet-4-6");
    let think_pos = argv.iter().position(|a| a == "--thinking").unwrap();
    assert_eq!(argv[think_pos + 1], "low");
    assert_eq!(&argv[argv.len() - 2..], ["--", "Validate the spec"]);
    assert_eq!(calls[0]["stdin"], "");
    assert_eq!(calls[0]["HOME"], iso_home.to_string_lossy().as_ref());
    assert_eq!(
        calls[0]["PI_CODING_AGENT_DIR"],
        iso_home.join(".pi/agent").to_string_lossy().as_ref()
    );
    assert!(iso_home.join(".pi/agent/skills/careful/SKILL.md").is_file());

    // Flag-shaped prompt and omitted model/thinking
    let mut ctx2 = run_context(
        tmp.path().join("iso2").to_string_lossy(),
        work.to_string_lossy(),
    );
    ctx2.prompt = "--version".to_string();
    get_harness("pi", None, None).unwrap().run(&ctx2).unwrap();
    let calls2 = read_calls(&log);
    let argv2: Vec<String> = calls2[1]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(!argv2.contains(&"--model".to_string()));
    assert!(!argv2.contains(&"--thinking".to_string()));
    assert_eq!(&argv2[argv2.len() - 2..], ["--", "--version"]);
}

#[test]
fn pi_judge_disables_tools_mcp_skills_and_extracts_resolved_model() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    fs::create_dir_all(&real_home).unwrap();

    let stream = json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "provider": "openai-codex",
            "model": "gpt-6-luna",
            "content": [{"type": "text", "text": "{\"mode\":\"verdict\",\"passed\":true,\"reasoning\":\"ok\"}"}]
        }
    });
    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_pi(
        tmp.path(),
        &log,
        &serde_json::to_string(&stream).unwrap(),
        "",
        0,
    );
    clean_pi_env(&mut env, &real_home, Some(&cli));

    let harness = get_harness("pi", Some("claude-sonnet-4-6"), Some("low")).unwrap();
    let res = harness.run_prompt("--version", tmp.path(), 30).unwrap();
    assert_eq!(res.error, None);
    assert_eq!(
        res.resolved_model.as_deref(),
        Some("openai-codex/gpt-6-luna")
    );
    assert!(res.text.contains("\"passed\":true"));

    let calls = read_calls(&log);
    let argv: Vec<String> = calls[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let sep = argv.iter().position(|a| a == "--").unwrap();
    let opts = &argv[..sep];
    assert!(!opts.contains(&"--approve".to_string()));
    for flag in [
        "--no-session",
        "--no-approve",
        "--no-tools",
        "--no-mcp",
        "--no-skills",
        "--no-extensions",
        "--no-prompt-templates",
        "--no-themes",
        "--no-context-files",
    ] {
        assert!(
            opts.contains(&flag.to_string()),
            "missing judge flag {flag}"
        );
    }
    let mpos = opts.iter().position(|a| a == "--model").unwrap();
    assert_eq!(opts[mpos + 1], "claude-sonnet-4-6");
    let tpos = opts.iter().position(|a| a == "--thinking").unwrap();
    assert_eq!(opts[tpos + 1], "low");
    assert_eq!(&argv[sep..], ["--", "--version"]);
    // Judge runs in host HOME, not isolated.
    assert_eq!(calls[0]["HOME"], real_home.to_string_lossy().as_ref());
}

#[test]
fn pi_stream_captures_tools_results_usage_resolved_model_and_effort() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    let events = vec![
        json!({"type": "session", "version": 3, "id": "abc", "cwd": "/tmp"}),
        json!({
            "type": "tool_execution_start",
            "toolCallId": "call_1",
            "toolName": "read",
            "args": {"path": "a.txt"}
        }),
        json!({
            "type": "tool_execution_end",
            "toolCallId": "call_1",
            "toolName": "read",
            "durationMs": 120,
            "result": {"content": [{"type": "text", "text": "old\n"}]},
            "isError": false
        }),
        json!({
            "type": "tool_execution_start",
            "toolCallId": "call_2",
            "toolName": "bash",
            "args": {"command": "echo hi"}
        }),
        json!({
            "type": "tool_execution_end",
            "toolCallId": "call_2",
            "toolName": 42,
            "durationMs": 80,
            "result": {"content": [{"type": "text", "text": "hi"}]},
            "isError": false
        }),
        json!({
            "type": "message_end",
            "message": {
                "role": "system",
                "provider": "fake",
                "model": "sys-model",
                "content": []
            }
        }),
        json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "provider": "anthropic",
                "model": "anthropic/claude-sonnet-4-6",
                "thinkingLevel": "medium",
                "content": [{"type": "text", "text": "Working on it."}],
                "usage": {"input": 1200, "output": 15, "cacheRead": 100, "cacheWrite": 0}
            }
        }),
        json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "provider": "openai-codex",
                "model": "gpt-6-luna",
                "thinkingLevel": "low",
                "content": [{"type": "text", "text": "All done."}],
                "usage": {"input": 300, "output": 25, "cacheRead": 0, "cacheWrite": 5}
            }
        }),
        json!({
            "type": "message_end",
            "message": {
                "role": "toolResult",
                "provider": "fake",
                "model": "tool-model",
                "content": []
            }
        }),
    ];

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_pi(tmp.path(), &log, &jsonl(&events), "", 0);
    clean_pi_env(&mut env, &real_home, Some(&cli));

    let mut ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    ctx.model = Some("luna".to_string());
    let res = get_harness("pi", Some("luna"), None)
        .unwrap()
        .run(&ctx)
        .unwrap();

    assert_eq!(res.final_output, "All done.");
    assert!(!res.salvaged);
    assert_eq!(
        res.resolved_model.as_deref(),
        Some("openai-codex/gpt-6-luna")
    );
    assert_eq!(res.effort.as_deref(), Some("low"));
    assert_eq!(res.effort_source, Some(EffortSource::Reported));

    let roles: Vec<(&str, Option<&str>)> = res
        .transcript
        .iter()
        .map(|t| (t.role.as_str(), t.tool_name.as_deref()))
        .collect();
    assert_eq!(
        roles,
        vec![
            ("tool_use", Some("read")),
            ("tool_result", Some("read")),
            ("tool_use", Some("bash")),
            ("tool_result", None),
            ("assistant", None),
            ("assistant", None),
        ]
    );
    assert_eq!(res.transcript[1].tool_output.as_deref(), Some("old"));
    assert_eq!(res.transcript[3].tool_output.as_deref(), Some("hi"));

    let usage = res.usage.expect("usage");
    assert_eq!(usage.input_tokens, Some(1500));
    assert_eq!(usage.output_tokens, Some(40));
    assert_eq!(usage.cache_read_tokens, Some(100));
    assert_eq!(usage.cache_creation_tokens, Some(5));
    assert_eq!(usage.total_tokens(), Some(1645));
}

#[test]
fn pi_expired_oauth_fixture_on_zero_exit_raises_login_required_with_no_command() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    let fixture = fs::read_to_string(fixture_path("pi/oauth_refresh_expired.jsonl")).unwrap();
    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_pi(tmp.path(), &log, &fixture, "", 0);
    clean_pi_env(&mut env, &real_home, Some(&cli));

    let mut ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    ctx.model = Some("claude-haiku-4-5".to_string());
    let err = get_harness("pi", None, None)
        .unwrap()
        .run(&ctx)
        .unwrap_err();

    match err {
        HarnessError::LoginRequired {
            message,
            backend,
            command,
        } => {
            assert_eq!(backend, "pi");
            assert_eq!(command, None);
            assert!(message.contains("/login"), "msg={message}");
            assert!(message.contains("OAuth refresh failed"), "msg={message}");
            assert!(
                !message.contains("processTicksAndRejections"),
                "stack trace should be stripped: {message}"
            );
        }
        other => panic!("expected LoginRequired, got {other:?}"),
    }
}

#[test]
fn pi_missing_cli_unknown_model_provider_and_non_auth_answer() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    // 1. Missing CLI
    let empty_bin = tmp.path().join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    clean_pi_env(&mut env, &real_home, None);
    env.set("PATH", &empty_bin.to_string_lossy());
    let err = get_harness("pi", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso1").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    assert!(
        matches!(err, HarnessError::Configuration(ref m) if m.contains("pi CLI is not available"))
    );

    // Restore PATH for subsequent subtests
    drop(env);
    let mut env = EnvGuard::new();

    // 2. Unknown model on attempt vs judge
    let log = tmp.path().join("calls.jsonl");
    let unknown_stderr =
        "Error: Model \"caliper-bogus-model-xyz\" not found. Use --list-models to see available models.\n";
    let cli = make_fake_pi(tmp.path(), &log, "", unknown_stderr, 1);
    clean_pi_env(&mut env, &real_home, Some(&cli));

    let mut ctx = run_context(
        tmp.path().join("iso2").to_string_lossy(),
        work.to_string_lossy(),
    );
    ctx.model = Some("caliper-bogus-model-xyz".to_string());
    let attempt_err = get_harness("pi", Some("caliper-bogus-model-xyz"), None)
        .unwrap()
        .run(&ctx)
        .unwrap_err();
    match attempt_err {
        HarnessError::Configuration(m) => {
            assert!(m.starts_with("pi cannot run the requested model"), "{m}");
            assert!(m.contains("`pi --list-models`"), "{m}");
            assert!(m.contains("`--model pi:<model>`"), "{m}");
        }
        other => panic!("expected Configuration, got {other:?}"),
    }

    let judge_err = get_harness("pi", Some("caliper-bogus-model-xyz"), None)
        .unwrap()
        .run_prompt("anything", &work, 30)
        .unwrap_err();
    match judge_err {
        HarnessError::Configuration(m) => {
            assert!(m.starts_with("The pi judge cannot run."), "{m}");
            assert!(m.contains("`--judge-model pi:<model>`"), "{m}");
            assert!(!m.contains("`--model "), "{m}");
        }
        other => panic!("expected Configuration, got {other:?}"),
    }

    // 3. Custom model warning + No API key -> provider diagnosis (not model error)
    let cli_prov = make_fake_pi(
        &tmp.path().join("p"),
        &log,
        "",
        "Warning: Model \"bogus\" not found for provider \"openai\". Using custom model id.\n\
         No API key found for openai.\n\nUse /login to log into a provider via OAuth or API key.\n",
        1,
    );
    env.set("PI_CLI_PATH", &cli_prov.to_string_lossy());
    let prov_err = get_harness("pi", None, None)
        .unwrap()
        .run(&ctx)
        .unwrap_err();
    assert!(
        matches!(prov_err, HarnessError::Configuration(ref m) if !m.contains("requested model"))
    );

    // 4. Answer mentioning "401 Unauthorized" on exit 0 is not a refusal
    let ok_stream = json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [{"type": "text", "text": "Return 401 Unauthorized here."}],
            "stopReason": "stop"
        }
    });
    let cli_ok = make_fake_pi(
        &tmp.path().join("ok"),
        &log,
        &serde_json::to_string(&ok_stream).unwrap(),
        "",
        0,
    );
    env.set("PI_CLI_PATH", &cli_ok.to_string_lossy());
    let ok_res = get_harness("pi", None, None).unwrap().run(&ctx).unwrap();
    assert_eq!(ok_res.final_output, "Return 401 Unauthorized here.");
    assert_eq!(ok_res.refusal, None);

    // 5. Auth failure on stderr raises LoginRequired with command = None
    let cli_auth = make_fake_pi(
        &tmp.path().join("auth"),
        &log,
        "",
        "Error: not authenticated. Please run /login.\n",
        1,
    );
    env.set("PI_CLI_PATH", &cli_auth.to_string_lossy());
    let auth_err = get_harness("pi", None, None)
        .unwrap()
        .run(&ctx)
        .unwrap_err();
    assert!(matches!(
        auth_err,
        HarnessError::LoginRequired {
            ref message,
            ref backend,
            command: None,
        } if backend == "pi" && message.contains("authentication")
    ));

    // 6. Non-directory PI_CODING_AGENT_DIR refuses up front
    env.set(
        "PI_CODING_AGENT_DIR",
        &tmp.path().join("no-such-agent-dir").to_string_lossy(),
    );
    let dir_err = get_harness("pi", None, None)
        .unwrap()
        .run(&ctx)
        .unwrap_err();
    assert!(
        matches!(dir_err, HarnessError::Configuration(ref m) if m.contains("PI_CODING_AGENT_DIR"))
    );
    env.remove("PI_CODING_AGENT_DIR");

    // 7. Overloaded stream error on exit 0 -> Throttle refusal, not error
    let throttle_stream = json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "errorMessage": "529 overloaded_error: Overloaded"
        }
    });
    let cli_th = make_fake_pi(
        &tmp.path().join("th"),
        &log,
        &serde_json::to_string(&throttle_stream).unwrap(),
        "",
        0,
    );
    env.set("PI_CLI_PATH", &cli_th.to_string_lossy());
    let th_res = get_harness("pi", None, None).unwrap().run(&ctx).unwrap();
    assert_eq!(
        th_res.refusal.as_ref().map(|r| r.kind),
        Some(RefusalKind::Throttle)
    );
}

#[test]
fn pi_host_credential_resolution_models_json_bom_escaping_and_caching() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let agent = real_home.join(".pi/agent");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&agent).unwrap();
    fs::create_dir_all(&work).unwrap();

    fs::write(real_home.join("token"), "s3cret\n").unwrap();
    let counter_file = tmp.path().join("cred-count");
    let count_cmd = format!(
        "!{} -c \"import pathlib; p=pathlib.Path('{}'); n=int(p.read_text())+1 if p.exists() else 1; p.write_text(str(n)); print('cached_val')\"",
        python_bin(),
        counter_file.to_string_lossy()
    );
    let read_token_cmd = format!(
        "!{} -c \"import pathlib; print((pathlib.Path.home() / 'token').read_text())\"",
        python_bin()
    );
    let bang_cmd = format!("!{} -c \"print('!x')\"", python_bin());
    let bad_utf8_cmd = format!(
        "!{} -c \"import sys; sys.stdout.buffer.write(bytes([255]))\"",
        python_bin()
    );
    let fail_cmd = format!("!{} -c \"raise SystemExit(1)\"", python_bin());

    let models = json!({
        "providers": {
            "mine": {
                "apiKey": read_token_cmd,
                "headers": {"Authorization": "Bearer ${MY_TOKEN}", "X-Cached": count_cmd},
                "models": [{"id": "m", "headers": {"X-Org": "org-$MY_ORG", "X-Cached-2": count_cmd}}],
                "modelOverrides": {"m": {"headers": {"X-Team": "${MY_ORG}/core"}}}
            },
            "dollar": {"apiKey": "$DOLLAR_KEY"},
            "bang": {"apiKey": bang_cmd},
            "arith": {"apiKey": "!echo $((40 + 2))"},
            "badutf8": {"apiKey": bad_utf8_cmd},
            "unset": {"apiKey": "$PI_TEST_UNSET_TOKEN"},
            "failing": {"apiKey": fail_cmd},
            "literal": {"apiKey": "sk-abc$"}
        }
    });
    // Include UTF-8 BOM to verify BOM stripping.
    fs::write(
        agent.join("models.json"),
        format!("\u{feff}{}", serde_json::to_string(&models).unwrap()),
    )
    .unwrap();

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_pi(tmp.path(), &log, "", "", 0);
    clean_pi_env(&mut env, &real_home, Some(&cli));
    env.set("MY_TOKEN", "tok");
    env.set("MY_ORG", "acme");
    env.set("DOLLAR_KEY", "p$ss$WORD");
    env.remove("PI_TEST_UNSET_TOKEN");

    let ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    get_harness("pi", None, None).unwrap().run(&ctx).unwrap();

    let seeded_path = iso_home.join(".pi/agent/models.json");
    let seeded: Value = serde_json::from_str(&fs::read_to_string(&seeded_path).unwrap()).unwrap();
    let provs = &seeded["providers"];
    assert_eq!(provs["mine"]["apiKey"], "s3cret");
    assert_eq!(provs["mine"]["headers"]["Authorization"], "Bearer tok");
    assert_eq!(provs["mine"]["headers"]["X-Cached"], "cached_val");
    assert_eq!(provs["mine"]["models"][0]["headers"]["X-Org"], "org-acme");
    assert_eq!(
        provs["mine"]["models"][0]["headers"]["X-Cached-2"],
        "cached_val"
    );
    assert_eq!(
        provs["mine"]["modelOverrides"]["m"]["headers"]["X-Team"],
        "acme/core"
    );
    assert_eq!(provs["dollar"]["apiKey"], "p$$ss$$WORD");
    assert_eq!(provs["bang"]["apiKey"], "$!x");
    assert_eq!(provs["arith"]["apiKey"], "42");
    assert_eq!(provs["badutf8"]["apiKey"], "\u{fffd}");
    // Unresolvable entries stay untouched
    assert_eq!(provs["unset"]["apiKey"], "$PI_TEST_UNSET_TOKEN");
    assert_eq!(provs["failing"]["apiKey"], fail_cmd);
    assert_eq!(provs["literal"]["apiKey"], "sk-abc$");
    // Identical `!command` ran only ONCE per attempt!
    assert_eq!(fs::read_to_string(&counter_file).unwrap(), "1");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&seeded_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn pi_isolated_settings_allowlist_and_corrupt_json_refusal() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let selected = tmp.path().join("selected");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&selected).unwrap();
    fs::create_dir_all(&work).unwrap();

    fs::write(
        selected.join("settings.json"),
        format!(
            "\u{feff}{}",
            json!({
                "defaultProvider": "anthropic",
                "defaultModel": "claude-sonnet-4-6",
                "httpProxy": "http://proxy.local:8080",
                "defaultThinkingLevel": "high",
                "skills": ["/tmp/personal-skill"],
                "extensions": ["/tmp/ext.ts"],
                "codemode": {"mode": "only"}
            })
        ),
    )
    .unwrap();

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_pi(tmp.path(), &log, "", "", 0);
    clean_pi_env(&mut env, &real_home, Some(&cli));
    env.set("PI_CODING_AGENT_DIR", &selected.to_string_lossy());

    let ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    get_harness("pi", None, None).unwrap().run(&ctx).unwrap();

    let staged_path = iso_home.join(".pi/agent/settings.json");
    let staged: Value = serde_json::from_str(&fs::read_to_string(&staged_path).unwrap()).unwrap();
    assert_eq!(
        staged,
        json!({
            "defaultProvider": "anthropic",
            "defaultModel": "claude-sonnet-4-6",
            "httpProxy": "http://proxy.local:8080"
        })
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&staged_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Corrupt settings.json raises Configuration error
    fs::write(selected.join("settings.json"), "{not valid json").unwrap();
    let err = get_harness("pi", None, None)
        .unwrap()
        .run(&run_context(
            tmp.path().join("iso-bad").to_string_lossy(),
            work.to_string_lossy(),
        ))
        .unwrap_err();
    assert!(
        matches!(err, HarnessError::Configuration(ref m) if m.contains("not valid JSON") && m.contains("settings.json"))
    );
}

#[test]
fn pi_native_mcp_staging_escaping_codemode_attribution_and_ablation() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let agent = real_home.join(".pi/agent");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&agent).unwrap();
    fs::create_dir_all(&work).unwrap();

    let user_mcp = format!(
        "\u{feff}{}",
        json!({
            "autoEnableCodemode": false,
            "mcpServers": {"personal": {"command": "personal-cli"}}
        })
    );
    fs::write(agent.join("mcp.json"), &user_mcp).unwrap();
    fs::write(
        agent.join("mcp-auth.json"),
        r#"{"personal": {"token": "x"}}"#,
    )
    .unwrap();

    let codemode_events = vec![
        json!({
            "type": "tool_execution_start",
            "toolCallId": "call_1",
            "toolName": "codemode",
            "args": {"code": "return await tools.mcp__my_echo__secret_word({});"}
        }),
        json!({
            "type": "tool_execution_start",
            "toolCallId": "call_1/1",
            "parentToolCallId": "call_1",
            "toolName": "mcp__my_echo__secret_word",
            "args": {}
        }),
        json!({
            "type": "tool_execution_end",
            "toolCallId": "call_1/1",
            "parentToolCallId": "call_1",
            "toolName": "mcp__my_echo__secret_word",
            "durationMs": 200,
            "result": {"content": [{"type": "text", "text": "caliper"}]},
            "isError": false
        }),
        json!({
            "type": "tool_execution_end",
            "toolCallId": "call_1",
            "toolName": "codemode",
            "durationMs": 500,
            "result": {"content": [{"type": "text", "text": "caliper"}]},
            "isError": false
        }),
        json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "caliper"}],
                "stopReason": "stop"
            }
        }),
    ];

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_pi(tmp.path(), &log, &jsonl(&codemode_events), "", 0);
    clean_pi_env(&mut env, &real_home, Some(&cli));
    env.set("PI_TEST_MCP_TOKEN", "s3cr$t");
    env.set("PI_TEST_MCP_BANG", "!literal");

    let echo_py = echo_server_fixture();
    let echo_arg = echo_py.to_string_lossy().into_owned();
    let mut echo_srv = mcp_stdio(python_bin(), vec![&echo_arg]);
    echo_srv
        .env
        .insert("SECRET".to_string(), "${PI_TEST_MCP_BANG}".to_string());

    let mut remote_srv = McpServer::remote("http", "https://x.example/mcp");
    remote_srv.headers.insert(
        "Authorization".to_string(),
        "Bearer ${PI_TEST_MCP_TOKEN}".to_string(),
    );
    let sse_srv = McpServer::remote("sse", "https://y.example/mcp");

    let mut servers = IndexMap::new();
    servers.insert("my-echo".to_string(), echo_srv);
    servers.insert("remote".to_string(), remote_srv);
    servers.insert("legacy".to_string(), sse_srv);

    let mut ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    ctx.mcp_servers = Some(servers);

    let res = get_harness("pi", None, None).unwrap().run(&ctx).unwrap();

    let written_path = iso_home.join(".pi/agent/mcp.json");
    let written: Value = serde_json::from_str(&fs::read_to_string(&written_path).unwrap()).unwrap();
    assert_eq!(
        written,
        json!({
            "mcpServers": {
                "my-echo": {
                    "command": python_bin(),
                    "args": [echo_arg],
                    "env": {"SECRET": "$!literal"}
                },
                "remote": {
                    "url": "https://x.example/mcp",
                    "headers": {"Authorization": "Bearer s3cr$$t"}
                },
                "legacy": {
                    "url": "https://y.example/mcp"
                }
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
    assert!(!iso_home.join(".pi/agent/mcp-auth.json").exists());
    assert_eq!(
        fs::read_to_string(agent.join("mcp.json")).unwrap(),
        user_mcp
    );
    assert_eq!(res.loaded_user_customizations, None);

    let tool_names: Vec<&str> = res
        .transcript
        .iter()
        .filter(|t| t.role == "tool_use")
        .map(|t| t.tool_name.as_deref().unwrap())
        .collect();
    assert_eq!(tool_names, vec!["codemode", "mcp__my-echo__secret_word"]);
    assert_eq!(
        mcp_server_of(tool_names[1], &["my-echo"], "pi"),
        Some("my-echo")
    );
    assert_eq!(res.final_output, "caliper");

    // Ablation omits declared server even when user has the same name
    fs::write(
        agent.join("mcp.json"),
        json!({
            "mcpServers": {
                "echo": {"command": "user-echo"},
                "personal": {"command": "personal-cli"}
            }
        })
        .to_string(),
    )
    .unwrap();
    let spec_path = tmp.path().join("s.eval.yaml");
    fs::write(&spec_path, "tasks: []\n").unwrap();
    let mut spec = simple_spec(vec![simple_task("task-001", "t")]);
    spec.mcp.insert(
        "echo".to_string(),
        mcp_stdio(python_bin(), vec![&echo_py.to_string_lossy()]),
    );
    spec.has_mcp_field = true;
    let harness = get_harness("pi", None, None).unwrap();
    let resolved = resolve_environment(
        &spec,
        &spec_path,
        harness.as_ref(),
        &["mcp:echo".to_string()],
        Some(true),
        30,
        None,
        None,
    )
    .unwrap();
    assert_eq!(resolved.ablated, vec!["mcp:echo"]);
    let mut ab_ctx = resolved.base.clone();
    ab_ctx.isolated_home = tmp.path().join("iso-ab").to_string_lossy().into_owned();
    ab_ctx.workdir = work.to_string_lossy().into_owned();
    ab_ctx.prompt = "p".to_string();
    harness.run(&ab_ctx).unwrap();
    let ab_written: Value = serde_json::from_str(
        &fs::read_to_string(tmp.path().join("iso-ab/.pi/agent/mcp.json")).unwrap(),
    )
    .unwrap();
    let keys: Vec<&String> = ab_written["mcpServers"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(keys, vec!["personal"]);
}

#[test]
fn pi_user_customizations_stages_mcp_credentials_skills_rules_and_settings() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_agent = tmp.path().join("custom-pi-agent");
    let work = tmp.path().join("work");
    fs::create_dir_all(&work).unwrap();

    write_skill(&real_agent.join("skills"), "helper", "Help.");
    fs::write(real_agent.join("AGENTS.md"), "Global agent rules.").unwrap();
    fs::write(real_agent.join("CLAUDE.md"), "Fallback rules.").unwrap();
    fs::write(real_agent.join("APPEND_SYSTEM.md"), "Extra prompt.").unwrap();
    fs::write(
        real_agent.join("settings.json"),
        r#"{"defaultProvider": "anthropic"}"#,
    )
    .unwrap();
    fs::write(
        real_agent.join("mcp-auth.json"),
        r#"{"oauth-srv": {"token": "abc"}}"#,
    )
    .unwrap();
    let secret_cmd = format!("!{} -c \"print('sec' + chr(36) + 'ret')\"", python_bin());
    let fail_cmd = format!("!{} -c \"raise SystemExit(1)\"", python_bin());
    fs::write(
        real_agent.join("mcp.json"),
        json!({
            "autoEnableCodemode": false,
            "mcpServers": {
                "personal": {
                    "url": "https://docs.example/mcp",
                    "headers": {"Authorization": "Bearer ${PI_USER_DOCS_TOK}"},
                    "oauth": {"clientSecret": secret_cmd}
                },
                "paused": {
                    "command": "paused-cli",
                    "env": {"BAD": fail_cmd},
                    "enabled": false
                },
                "echo": {"command": "user-echo"}
            }
        })
        .to_string(),
    )
    .unwrap();

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_pi(tmp.path(), &log, "", "", 0);
    clean_pi_env(&mut env, &tmp.path().join("unused-home"), Some(&cli));
    env.set("PI_CODING_AGENT_DIR", &real_agent.to_string_lossy());
    env.set("PI_USER_DOCS_TOK", "doc-tok");

    let echo_py = echo_server_fixture();
    let echo_arg = echo_py.to_string_lossy().into_owned();
    let mut echo_srv = mcp_stdio(python_bin(), vec![&echo_arg]);
    echo_srv
        .env
        .insert("RAW".to_string(), "!echo not-a-cmd".to_string());
    let mut servers = IndexMap::new();
    servers.insert("echo".to_string(), echo_srv);

    let iso_on = tmp.path().join("iso-on");
    let mut ctx_on = run_context(iso_on.to_string_lossy(), work.to_string_lossy());
    ctx_on.user_customizations = true;
    ctx_on.mcp_servers = Some(servers);
    ctx_on.spec_mcp_names = BTreeSet::from(["echo".to_string()]);

    let res_on = get_harness("pi", None, None).unwrap().run(&ctx_on).unwrap();
    let staged = iso_on.join(".pi/agent");
    let written: Value =
        serde_json::from_str(&fs::read_to_string(staged.join("mcp.json")).unwrap()).unwrap();
    assert_eq!(written["autoEnableCodemode"], false);
    assert_eq!(
        written["mcpServers"]["echo"]["env"]["RAW"],
        "$!echo not-a-cmd"
    );
    assert_eq!(
        written["mcpServers"]["personal"],
        json!({
            "url": "https://docs.example/mcp",
            "headers": {"Authorization": "Bearer doc-tok"},
            "oauth": {"clientSecret": "sec$$ret"}
        })
    );
    assert_eq!(written["mcpServers"]["paused"]["enabled"], false);
    assert_eq!(
        fs::read_to_string(staged.join("mcp-auth.json")).unwrap(),
        r#"{"oauth-srv": {"token": "abc"}}"#
    );
    assert!(staged.join("skills/helper/SKILL.md").is_file());
    assert_eq!(
        fs::read_to_string(staged.join("AGENTS.md")).unwrap(),
        "Global agent rules."
    );
    assert_eq!(
        fs::read_to_string(staged.join("CLAUDE.md")).unwrap(),
        "Fallback rules."
    );
    assert_eq!(
        fs::read_to_string(staged.join("APPEND_SYSTEM.md")).unwrap(),
        "Extra prompt."
    );
    assert_eq!(
        res_on.loaded_user_customizations,
        Some(vec![
            "mcp:personal".to_string(),
            "rules:AGENTS.md".to_string(),
            "rules:APPEND_SYSTEM.md".to_string(),
            "rules:CLAUDE.md".to_string(),
            "settings:settings.json".to_string(),
            "skill:helper".to_string(),
        ])
    );

    // Isolated run excludes all user customizations
    let iso_off = tmp.path().join("iso-off");
    let ctx_off = run_context(iso_off.to_string_lossy(), work.to_string_lossy());
    let res_off = get_harness("pi", None, None)
        .unwrap()
        .run(&ctx_off)
        .unwrap();
    let staged_off = iso_off.join(".pi/agent");
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(staged_off.join("mcp.json")).unwrap())
            .unwrap(),
        json!({})
    );
    assert!(!staged_off.join("mcp-auth.json").exists());
    assert!(!staged_off.join("skills/helper").exists());
    assert!(!staged_off.join("AGENTS.md").exists());
    assert_eq!(res_off.loaded_user_customizations, None);
}

#[test]
fn pi_planted_history_writes_v3_session_and_passes_session_flag() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    let tmp = TempDir::new().unwrap();
    let real_home = tmp.path().join("real");
    let iso_home = tmp.path().join("iso");
    let work = tmp.path().join("work");
    fs::create_dir_all(&real_home).unwrap();
    fs::create_dir_all(&work).unwrap();

    let log = tmp.path().join("calls.jsonl");
    let cli = make_fake_pi(tmp.path(), &log, "", "", 0);
    clean_pi_env(&mut env, &real_home, Some(&cli));

    let skill_md = write_skill(&tmp.path().join("src"), "helper", "Follow the helper.");
    let mut ctx = run_context(iso_home.to_string_lossy(), work.to_string_lossy());
    ctx.skill_refs = vec![SkillRef::from_path("helper", skill_md)];
    ctx.history = Some(vec![
        PlantedTurn {
            user: Some("/helper arg1".to_string()),
            assistant: None,
            shell: Vec::new(),
        },
        PlantedTurn {
            user: None,
            assistant: Some("Checked.".to_string()),
            shell: vec![PlantedShellCall {
                run: "cat note.txt".to_string(),
                output: "hello".to_string(),
            }],
        },
    ]);
    ctx.prompt = "Now finish.".to_string();

    get_harness("pi", None, None).unwrap().run(&ctx).unwrap();

    let calls = read_calls(&log);
    let argv: Vec<String> = calls[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(!argv.contains(&"--no-session".to_string()));
    let spos = argv.iter().position(|a| a == "--session").unwrap();
    let sess_path = PathBuf::from(&argv[spos + 1]);
    assert!(sess_path.is_file());

    let lines: Vec<Value> = fs::read_to_string(&sess_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["type"], "session");
    assert_eq!(lines[0]["version"], 3);
    // Skill expanded into user message
    let first_msg = lines[1]["message"]["content"][0]["text"].as_str().unwrap();
    assert!(first_msg.contains("<skill name=\"helper\""));
    assert!(first_msg.contains("Follow the helper."));
    assert!(first_msg.contains("arg1"));
    // Assistant + bash toolCall + toolResult
    assert_eq!(lines[2]["message"]["role"], "assistant");
    assert_eq!(lines[2]["message"]["stopReason"], "toolUse");
    assert_eq!(lines[3]["message"]["role"], "toolResult");
    assert_eq!(lines[3]["message"]["toolName"], "bash");
}
