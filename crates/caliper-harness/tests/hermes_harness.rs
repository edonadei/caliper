mod common;

use std::fs;
use std::path::{Path, PathBuf};

use caliper_core::{EffortSource, McpServer, RunContext};
use caliper_harness::{get_harness, HarnessError};
use indexmap::IndexMap;
use serde_json::Value;
use tempfile::TempDir;

use common::{
    echo_server_fixture, global_lock, python_bin, run_context, skill_ref, write_python_cli,
    write_skill, EnvGuard, FakeHttpMcp,
};

fn write_script(dir: &Path, name: &str, record: &Path, mode: &Path, body: &str) -> PathBuf {
    let path = dir.join(name);
    let header = format!(
        "#!/usr/bin/env python3\nimport pathlib\nRECORD_FILE = pathlib.Path({:?})\nMODE_FILE = pathlib.Path({:?})\ndef read_mode(default='ok'):\n    return MODE_FILE.read_text().strip() if MODE_FILE.exists() else default\n",
        record.to_string_lossy(),
        mode.to_string_lossy(),
    );
    write_python_cli(&path, &format!("{header}{body}"))
}

struct FakeHermesEnv {
    _tmp: TempDir,
    real_hermes: PathBuf,
    iso_home: PathBuf,
    workdir: PathBuf,
    cli_path: PathBuf,
    record_file: PathBuf,
    mode_file: PathBuf,
    _env: EnvGuard,
}

impl FakeHermesEnv {
    fn new(script_body: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        let real_home = tmp.path().join("real_home");
        let local_app_data = real_home.join("AppData").join("Local");
        let real_hermes = if cfg!(windows) {
            local_app_data.join("hermes")
        } else {
            real_home.join(".hermes")
        };
        let iso_home = tmp.path().join("iso_home");
        let workdir = tmp.path().join("work");
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&real_hermes).unwrap();
        fs::create_dir_all(&iso_home).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        fs::write(real_hermes.join("auth.json"), "{}").unwrap();
        fs::write(real_hermes.join(".env"), "SECRET=1\n").unwrap();
        fs::write(
            real_hermes.join("config.yaml"),
            "model:\n  provider: anthropic\nagent:\n  max_turns: 9\nmcp_servers:\n  personal:\n    command: my-private-server\n",
        )
        .unwrap();
        fs::write(real_hermes.join("SOUL.md"), "You are a quirky persona.").unwrap();
        fs::write(
            real_hermes.join("MEMORY.md"),
            "The user's cat is named Mochi.",
        )
        .unwrap();

        let record_file = tmp.path().join("record.json");
        let mode_file = tmp.path().join("mode.txt");
        let cli_path = write_script(&bin_dir, "hermes", &record_file, &mode_file, script_body);

        let mut env = EnvGuard::new();
        env.set("HOME", &real_home.to_string_lossy());
        #[cfg(windows)]
        env.set("LOCALAPPDATA", &local_app_data.to_string_lossy());
        env.set("HERMES_CLI_PATH", &cli_path.to_string_lossy());
        env.remove("HERMES_HOME");

        Self {
            _tmp: tmp,
            real_hermes,
            iso_home,
            workdir,
            cli_path,
            record_file,
            mode_file,
            _env: env,
        }
    }

    fn set_mode(&self, mode: &str) {
        fs::write(&self.mode_file, mode).unwrap();
    }

    fn ctx(&self) -> RunContext {
        run_context(
            self.iso_home.to_string_lossy(),
            self.workdir.to_string_lossy(),
        )
    }

    fn recorded(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(&self.record_file).unwrap()).unwrap()
    }
}

#[test]
fn hermes_neutralization_never_copies_soul_or_memory_and_flags() {
    let _lock = global_lock();
    let script = r#"
import json, os, sys
if sys.argv[1:] == ["--version"]:
    print("Hermes Agent v0.21.4")
    sys.exit(0)
if sys.argv[1:3] == ["sessions", "export"]:
    print(json.dumps({
        "source": "oneshot",
        "model": "openrouter/some-model",
        "messages": [
            {"role": "user", "content": "Hello"},
            {"role": "assistant", "content": "Hi there"}
        ]
    }))
    sys.exit(0)
hhome = pathlib.Path(os.environ.get("HERMES_HOME", ""))
cfg_path = hhome / "config.yaml"
RECORD_FILE.write_text(json.dumps({
    "argv": sys.argv,
    "hermes_home": os.environ.get("HERMES_HOME"),
    "lazy": os.environ.get("HERMES_DISABLE_LAZY_INSTALLS"),
    "has_auth": (hhome / "auth.json").is_file(),
    "has_env": (hhome / ".env").is_file(),
    "has_cfg": cfg_path.is_file(),
    "has_soul": (hhome / "SOUL.md").exists(),
    "has_memory": (hhome / "MEMORY.md").exists(),
    "has_skill": (hhome / "skills" / "my-skill" / "SKILL.md").is_file(),
    "cfg_text": cfg_path.read_text() if cfg_path.is_file() else "",
}))
print("Hi there")
"#;
    let env = FakeHermesEnv::new(script);
    let skill_md = write_skill(&env._tmp.path().join("src"), "my-skill", "Do the thing.");

    // 1. Isolated attempt: auth/.env/config.yaml (connection keys only), NEVER SOUL.md/MEMORY.md
    let mut ctx = env.ctx();
    ctx.prompt = "Hello".to_string();
    ctx.skill_refs = vec![skill_ref("my-skill", skill_md)];

    let harness = get_harness("hermes", Some("openrouter/some-model"), Some("low")).unwrap();
    assert!(harness.supports_mcp());
    assert!(!harness.supports_history());
    assert!(harness.activation_tool_names().contains("skill_view"));
    let hint = harness.history_unsupported_hint().unwrap();
    for b in ["claude-code", "codex", "pi", "opencode"] {
        assert!(hint.contains(b), "history hint missing {b}");
    }
    assert_eq!(
        harness.cli_version(false).as_deref(),
        Some("Hermes Agent v0.21.4")
    );

    let res = harness.run(&ctx).unwrap();
    assert_eq!(res.exit_code, 0);
    assert_eq!(res.final_output, "Hi there");
    assert_eq!(res.error, None);
    assert_eq!(res.effort.as_deref(), Some("low"));
    assert_eq!(res.effort_source, Some(EffortSource::Named));

    let rec = env.recorded();
    assert_eq!(rec["has_auth"], true);
    assert_eq!(rec["has_env"], true);
    assert_eq!(rec["has_cfg"], true);
    assert_eq!(rec["has_soul"], false);
    assert_eq!(rec["has_memory"], false);
    assert_eq!(rec["has_skill"], true);

    let cfg_text = rec["cfg_text"].as_str().unwrap();
    assert!(!cfg_text.contains("max_turns"));
    assert!(!cfg_text.contains("mcp_servers"));

    assert_eq!(rec["lazy"], "1");
    let seeded = env.iso_home.join(".hermes");
    if cfg!(windows) {
        assert!(rec["hermes_home"].as_str().unwrap().contains("profiles"));
        // Windows profile junction is cleaned up when the attempt scope exits.
        assert!(!seeded.exists());
    } else {
        assert_eq!(rec["hermes_home"], seeded.to_string_lossy().as_ref());
    }
    let argv: Vec<&str> = rec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(argv.contains(&"--yolo"));
    assert!(argv.contains(&"--ignore-rules"));
    assert!(!argv.contains(&"--skills"));
    let m_idx = argv.iter().position(|&a| a == "--model").unwrap();
    assert_eq!(argv[m_idx + 1], "openrouter/some-model");
    let r_idx = argv.iter().position(|&a| a == "--reasoning").unwrap();
    assert_eq!(argv[r_idx + 1], "low");

    // 2. With user_customizations = true: full config.yaml loads, STILL excludes SOUL.md & MEMORY.md
    let iso2 = env._tmp.path().join("iso2");
    fs::create_dir_all(&iso2).unwrap();
    let mut ctx2 = env.ctx();
    ctx2.isolated_home = iso2.to_string_lossy().into_owned();
    ctx2.user_customizations = true;
    harness.run(&ctx2).unwrap();
    let rec2 = env.recorded();
    assert!(rec2["cfg_text"].as_str().unwrap().contains("max_turns"));
    assert_eq!(rec2["has_soul"], false);
    assert_eq!(rec2["has_memory"], false);
}

#[test]
fn hermes_mcp_stdio_and_remote_config_yaml_user_skills_and_bundled_manifest() {
    let _lock = global_lock();
    let script = r#"
import json, os, sys
if sys.argv[1:] == ["--version"]:
    print("Hermes Agent v0.21.4")
    sys.exit(0)
if sys.argv[1:3] == ["sessions", "export"]:
    print(json.dumps({"messages": [{"role": "assistant", "content": "ok"}]}))
    sys.exit(0)
hhome = pathlib.Path(os.environ.get("HERMES_HOME", ""))
cfg_path = hhome / "config.yaml"
RECORD_FILE.write_text(json.dumps({
    "cfg_text": cfg_path.read_text() if cfg_path.is_file() else "",
    "cfg_mode": (os.stat(cfg_path).st_mode & 0o077) if cfg_path.is_file() else None,
    "has_personal": (hhome / "skills" / "personal" / "SKILL.md").is_file(),
    "has_bundled": (hhome / "skills" / "apple-notes").exists(),
    "has_hidden": (hhome / "skills" / "secret").exists(),
}))
"#;
    let mut env = FakeHermesEnv::new(script);
    env._env.set("MCP_TOKEN", "s3cr3t");

    let skills_dir = env.real_hermes.join("skills");
    write_skill(&skills_dir.join("apple"), "apple-notes", "Bundled");
    write_skill(&skills_dir.join("notes"), "personal", "Personal");
    write_skill(&skills_dir.join(".hidden"), "secret", "Hidden");
    fs::write(skills_dir.join(".bundled_manifest"), "apple-notes:abc123\n").unwrap();

    let echo = echo_server_fixture();
    let mut servers = IndexMap::new();
    let mut stdio = McpServer::stdio(python_bin());
    stdio.args = vec![echo.to_string_lossy().into_owned()];
    servers.insert("echo".to_string(), stdio);

    let http = FakeHttpMcp::healthy();
    let mut remote = McpServer::remote("http", &http.url);
    remote.headers.insert(
        "Authorization".to_string(),
        "Bearer ${MCP_TOKEN}".to_string(),
    );
    servers.insert("gdrive".to_string(), remote);

    // Isolated: declared servers replace user's `personal` server, mode 0o600
    let mut ctx = env.ctx();
    ctx.mcp_servers = Some(servers.clone());
    let harness = get_harness("hermes", None, None).unwrap();
    harness.run(&ctx).unwrap();

    let rec = env.recorded();
    let cfg: serde_yaml::Value = serde_yaml::from_str(rec["cfg_text"].as_str().unwrap()).unwrap();
    assert!(cfg["mcp_servers"].get("personal").is_none());
    assert!(cfg["mcp_servers"].get("echo").is_some());
    assert_eq!(
        cfg["mcp_servers"]["gdrive"]["url"].as_str(),
        Some(http.url.as_str())
    );
    assert_eq!(
        cfg["mcp_servers"]["gdrive"]["headers"]["Authorization"].as_str(),
        Some("Bearer s3cr3t")
    );
    #[cfg(unix)]
    assert_eq!(rec["cfg_mode"], 0);

    // With user_customizations = true: merges user servers, skips bundled & hidden skills
    let iso2 = env._tmp.path().join("iso2");
    fs::create_dir_all(&iso2).unwrap();
    let mut ctx2 = env.ctx();
    ctx2.isolated_home = iso2.to_string_lossy().into_owned();
    ctx2.user_customizations = true;
    ctx2.mcp_servers = Some(servers);
    let res2 = harness.run(&ctx2).unwrap();
    assert_eq!(
        res2.loaded_user_customizations,
        Some(vec![
            "mcp:personal".to_string(),
            "settings:config.yaml".to_string(),
            "skill:personal".to_string(),
        ])
    );
    let rec2 = env.recorded();
    assert_eq!(rec2["has_personal"], true);
    assert_eq!(rec2["has_bundled"], false);
    assert_eq!(rec2["has_hidden"], false);
}

#[test]
fn hermes_export_parsing_deferred_tool_call_mcp_normalization_usage_effort_and_timings() {
    let _lock = global_lock();
    let script = r#"
import json, sys
if sys.argv[1:] == ["--version"]:
    print("Hermes Agent v0.22.5")
    sys.exit(0)
if sys.argv[1:3] == ["sessions", "export"]:
    legacy = read_mode() == "legacy"
    export = {
        "id": "20260704_000000_xyz",
        "source": "oneshot",
        "model": "claude-sonnet-4-6",
        "model_config": json.dumps({"reasoning_config": {"effort": "high"}}),
        "input_tokens": 800,
        "output_tokens": 60,
        "cache_read_tokens": 25,
        "cache_write_tokens": 10,
        "reasoning_tokens": 5,
        "messages": [
            {"role": "user", "content": "Call echo.", "timestamp": 1.0},
            {
                "role": "assistant",
                "content": "",
                "timestamp": 2.0,
                "tool_calls": [{
                    "id": "c1",
                    "type": "function",
                    "function": {
                        "name": "tool_call",
                        "arguments": json.dumps({"calls": [{"name": "mcp__my_echo__secret_word", "arguments": {"a": 1}}]})
                    }
                }]
            },
            {"role": "tool", "tool_name": "mcp__my_echo__secret_word", "content": "{\"result\":\"caliper\"}", "timestamp": 3.25},
            {
                "role": "assistant",
                "content": "",
                "timestamp": 5.0,
                "tool_calls": [{
                    "id": "c2",
                    "type": "function",
                    "function": {
                        "name": "tool_call",
                        "arguments": json.dumps({"calls": [
                            {"name": "skill_view", "arguments": {"name": "demo"}},
                            {"name": "terminal", "arguments": "{\"command\": \"pwd\"}"}
                        ]})
                    }
                }]
            },
            {"role": "tool", "tool_name": "skill_view", "content": "ok", "timestamp": 6.0},
            {"role": "tool", "tool_name": "terminal", "content": "/work", "timestamp": 7.5},
            {"role": "assistant", "content": "caliper", "timestamp": 8.0},
        ],
    }
    if not legacy:
        export["timings"] = {"source": "message_timestamps", "available": True}
    print(json.dumps(export))
    sys.exit(0)
"#;
    let env = FakeHermesEnv::new(script);
    let echo = echo_server_fixture();
    let mut servers = IndexMap::new();
    let mut stdio = McpServer::stdio(python_bin());
    stdio.args = vec![echo.to_string_lossy().into_owned()];
    servers.insert("my-echo".to_string(), stdio);

    let mut ctx = env.ctx();
    ctx.mcp_servers = Some(servers);

    let harness = get_harness("hermes", None, None).unwrap();
    let res = harness.run(&ctx).unwrap();

    assert_eq!(res.final_output, "caliper");
    assert_eq!(res.resolved_model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(res.effort.as_deref(), Some("high"));
    assert_eq!(res.effort_source, Some(EffortSource::Reported));

    let u = res.usage.unwrap();
    assert_eq!(u.input_tokens, Some(800));
    assert_eq!(u.output_tokens, Some(60));
    assert_eq!(u.cache_read_tokens, Some(25));
    assert_eq!(u.cache_creation_tokens, Some(10));

    let uses: Vec<_> = res
        .transcript
        .iter()
        .filter(|t| t.role == "tool_use")
        .collect();
    assert_eq!(
        uses.iter()
            .map(|t| t.tool_name.as_deref())
            .collect::<Vec<_>>(),
        vec![
            Some("mcp__my-echo__secret_word"),
            Some("skill_view"),
            Some("terminal"),
        ]
    );
    assert_eq!(
        uses.iter().map(|t| t.duration_seconds).collect::<Vec<_>>(),
        vec![Some(1.25), None, None]
    );
    // Total round union: [2.0, 3.25] + [5.0, 7.5] = 3.75
    assert!((res.tool_seconds.unwrap() - 3.75).abs() < 1e-9);

    // Tool result also normalized to hyphenated declared server name
    let first_res = res
        .transcript
        .iter()
        .find(|t| t.role == "tool_result")
        .unwrap();
    assert_eq!(
        first_res.tool_name.as_deref(),
        Some("mcp__my-echo__secret_word")
    );

    // Legacy batch-flushed export (no timings.available) leaves tool_seconds None
    env.set_mode("legacy");
    let legacy = harness.run(&ctx).unwrap();
    assert_eq!(legacy.tool_seconds, None);
    assert!(legacy
        .transcript
        .iter()
        .all(|t| t.duration_seconds.is_none()));
}

#[test]
fn hermes_timeout_recovery_exports_partial_session() {
    let _lock = global_lock();
    let script = r#"
import json, os, sys, time
if sys.argv[1:] == ["--version"]:
    print("Hermes Agent v0.22.5")
    sys.exit(0)
home = pathlib.Path(os.environ["HERMES_HOME"])
partial_path = home / "partial.json"
if sys.argv[1:3] == ["sessions", "export"]:
    if partial_path.exists():
        print(partial_path.read_text())
    sys.exit(0)
partial = {
    "timings": {"source": "message_timestamps", "available": True},
    "messages": [
        {"role": "user", "content": "Load slowpoke", "timestamp": 1.0},
        {"role": "assistant", "content": "Loaded slowpoke; waiting.", "timestamp": 1.5, "tool_calls": [{"function": {"name": "skill_view", "arguments": "{\"name\": \"slowpoke\"}"}}]},
        {"role": "tool", "tool_name": "skill_view", "content": "loaded", "timestamp": 2.9},
        {"role": "assistant", "content": "", "timestamp": 3.0, "tool_calls": [{"function": {"name": "terminal", "arguments": "{}"}}]},
    ]
}
partial_path.write_text(json.dumps(partial))
time.sleep(10)
"#;
    let env = FakeHermesEnv::new(script);
    let mut ctx = env.ctx();
    ctx.timeout = 1;

    let harness = get_harness("hermes", None, None).unwrap();
    let res = harness.run(&ctx).unwrap();
    assert!(res.timed_out);
    assert_eq!(res.error.as_deref(), Some("timeout"));
    assert_eq!(res.final_output, "Loaded slowpoke; waiting.");
    assert!((res.tool_seconds.unwrap() - 1.4).abs() < 1e-9);
    let uses: Vec<_> = res
        .transcript
        .iter()
        .filter(|t| t.role == "tool_use")
        .collect();
    assert_eq!(uses.len(), 2);
    assert_eq!(uses[0].tool_name.as_deref(), Some("skill_view"));
    assert!((uses[0].duration_seconds.unwrap() - 1.4).abs() < 1e-9);
    assert_eq!(uses[1].duration_seconds, None);
}

#[test]
fn hermes_refusals_unknown_model_login_credits_and_judge_prompt() {
    let _lock = global_lock();
    let script = r#"
import json, sys
if sys.argv[1:] == ["--version"]:
    print("Hermes Agent v0.21.4")
    sys.exit(0)
mode = read_mode()
if sys.argv[1:3] == ["sessions", "export"]:
    if mode == "unknown_zero":
        print(json.dumps({"source": "cli", "model": "openrouter/bogus", "messages": [{"role": "user", "content": "Hello"}]}))
    elif mode == "unknown_nonzero":
        print(json.dumps({
            "source": "oneshot",
            "model": "openrouter/bogus",
            "messages": [
                {"role": "user", "content": "Hello"},
                {"role": "assistant", "content": "Your request was not processed. Send it again if you still want me to carry it out."}
            ]
        }))
    sys.exit(0)
if mode == "unknown_zero":
    sys.stderr.write("HTTP 404: Model 'openrouter/bogus' not found.\n")
    sys.exit(0)
elif mode == "unknown_nonzero":
    sys.stderr.write("Provider said: HTTP 404: Model 'openrouter/bogus' not found.\n")
    sys.exit(2)
elif mode == "login":
    sys.stderr.write("hermes -z: agent failed: No access token found for Nous Portal login.\n")
    sys.exit(1)
elif mode == "credits":
    sys.stderr.write("HTTP 400: You're out of extra usage.\n")
    sys.exit(1)
elif mode == "judge_ok":
    RECORD_FILE.write_text(json.dumps({"argv": sys.argv}))
    print("verdict: pass")
    sys.exit(0)
"#;
    let env = FakeHermesEnv::new(script);
    let harness = get_harness("hermes", Some("openrouter/bogus"), Some("low")).unwrap();

    // 1. Unknown model exiting 0 still stops run (model_error_on_zero = true)
    env.set_mode("unknown_zero");
    let err0 = harness.run(&env.ctx()).unwrap_err();
    assert!(matches!(err0, HarnessError::Configuration(_)));
    assert!(err0.to_string().contains("Hermes Agent v0.21.4"));
    assert!(err0.to_string().contains("openrouter/bogus"));

    // 2. Unknown model exiting 2 with synthetic assistant turn still stops run
    env.set_mode("unknown_nonzero");
    let err2 = harness.run(&env.ctx()).unwrap_err();
    assert!(matches!(err2, HarnessError::Configuration(_)));
    assert!(err2
        .to_string()
        .contains("could not run the requested model"));

    // 3. Missing login -> LoginRequired with [hermes, "model"]
    env.set_mode("login");
    let err_login = harness.run(&env.ctx()).unwrap_err();
    match err_login {
        HarnessError::LoginRequired {
            backend, command, ..
        } => {
            assert_eq!(backend, "hermes");
            assert_eq!(
                command,
                Some(vec![
                    env.cli_path.to_string_lossy().into_owned(),
                    "model".to_string()
                ])
            );
        }
        other => panic!("expected LoginRequired, got {other:?}"),
    }

    // 4. Out of credits -> Configuration (NOT LoginRequired)
    env.set_mode("credits");
    let err_cred = harness.run(&env.ctx()).unwrap_err();
    assert!(matches!(err_cred, HarnessError::Configuration(_)));
    assert!(err_cred.to_string().contains("provider/credential"));

    // 5. Judge run_prompt puts --model and --reasoning AFTER `-z <prompt>`
    env.set_mode("judge_ok");
    let jres = harness.run_prompt("Grade this", &env.workdir, 10).unwrap();
    assert_eq!(jres.error, None);
    assert_eq!(jres.text, "verdict: pass");
    let rec = env.recorded();
    let argv: Vec<&str> = rec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        Path::new(argv[0]).file_stem().and_then(|s| s.to_str()),
        Some("hermes")
    );
    assert_eq!(
        &argv[1..],
        &[
            "-z",
            "Grade this",
            "--model",
            "openrouter/bogus",
            "--reasoning",
            "low",
            "--ignore-rules",
        ]
    );
}

#[test]
fn hermes_leading_dash_prompts_use_oneshot_equals_for_attempts_and_judge() {
    let _lock = global_lock();
    // Parse with real Python argparse so `-z --version` would fail just like real Hermes.
    let script = r#"
import argparse, json, sys
if sys.argv[1:] == ["--version"]:
    print("Hermes Agent v0.21.4")
    sys.exit(0)
if sys.argv[1:3] == ["sessions", "export"]:
    rec = json.loads(RECORD_FILE.read_text()) if RECORD_FILE.exists() else {}
    print(json.dumps({
        "source": "oneshot",
        "model": "openai-codex/gpt-5",
        "messages": [
            {"role": "user", "content": rec.get("prompt", "")},
            {"role": "assistant", "content": "ECHO:" + rec.get("prompt", "")}
        ]
    }))
    sys.exit(0)
p = argparse.ArgumentParser()
p.add_argument("-z", "--oneshot", required=True)
p.add_argument("--model")
p.add_argument("--reasoning")
p.add_argument("--yolo", action="store_true")
p.add_argument("--ignore-rules", action="store_true")
ns = p.parse_args()
RECORD_FILE.write_text(json.dumps({"argv": sys.argv[1:], "prompt": ns.oneshot}))
print("JUDGE:" + ns.oneshot)
"#;
    let env = FakeHermesEnv::new(script);
    let harness = get_harness("hermes", None, None).unwrap();

    for prompt in ["--version", "- item 1\n- item 2", "--model=bogus"] {
        let mut ctx = env.ctx();
        ctx.prompt = prompt.to_string();
        let res = harness.run(&ctx).unwrap();
        assert_eq!(res.exit_code, 0, "attempt failed for prompt {prompt:?}");
        assert_eq!(res.final_output, format!("ECHO:{prompt}"));
        let rec = env.recorded();
        assert_eq!(rec["prompt"].as_str(), Some(prompt));
        assert_eq!(
            rec["argv"].as_array().unwrap()[0].as_str(),
            Some(format!("--oneshot={prompt}").as_str())
        );

        let jres = harness.run_prompt(prompt, &env.workdir, 10).unwrap();
        assert_eq!(jres.error, None, "judge failed for prompt {prompt:?}");
        assert_eq!(jres.text, format!("JUDGE:{prompt}"));
        let jrec = env.recorded();
        assert_eq!(jrec["prompt"].as_str(), Some(prompt));
        assert_eq!(
            jrec["argv"].as_array().unwrap()[0].as_str(),
            Some(format!("--oneshot={prompt}").as_str())
        );
    }
}

#[test]
fn hermes_unsupported_codex_model_reports_configuration_not_login_required() {
    let _lock = global_lock();
    let script = r#"
import sys
if sys.argv[1:] == ["--version"]:
    print("Hermes Agent v0.21.4")
    sys.exit(0)
if sys.argv[1:3] == ["sessions", "export"]:
    sys.exit(0)
sys.stderr.write(
    "ChatGPT or Codex Subscription rejected the request and retrying won't help. "
    "Pick another model with /model, or check the details in `~/.hermes/logs/agent.log`.\n\n"
    "Provider said: HTTP 400: The 'bogus-nonexistent-999' model is not supported "
    "when using Codex with a ChatGPT account.\n"
)
sys.exit(2)
"#;
    let env = FakeHermesEnv::new(script);
    let harness = get_harness("hermes", Some("openai-codex/bogus-nonexistent-999"), None).unwrap();

    let err = harness.run(&env.ctx()).unwrap_err();
    match err {
        HarnessError::Configuration(msg) => {
            assert!(
                msg.contains("hermes could not run the requested model"),
                "{msg}"
            );
            assert!(msg.contains("bogus-nonexistent-999"), "{msg}");
        }
        other => panic!("expected Configuration (not LoginRequired), got {other:?}"),
    }

    let jerr = harness
        .run_prompt("Grade this", &env.workdir, 10)
        .unwrap_err();
    match jerr {
        HarnessError::Configuration(msg) => {
            assert!(msg.contains("The hermes judge cannot run"), "{msg}");
            assert!(msg.contains("--judge-model hermes:"), "{msg}");
            assert!(msg.contains("bogus-nonexistent-999"), "{msg}");
        }
        other => panic!("expected judge Configuration (not LoginRequired), got {other:?}"),
    }
}
