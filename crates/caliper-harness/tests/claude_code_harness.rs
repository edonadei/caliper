mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use caliper_core::{
    EffortSource, McpServer, PlantedShellCall, PlantedTurn, RefusalKind, RunContext,
};
use caliper_harness::{get_harness, HarnessError};
use indexmap::IndexMap;
use serde_json::{json, Value};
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

struct FakeClaudeEnv {
    _tmp: TempDir,
    real_home: PathBuf,
    iso_home: PathBuf,
    workdir: PathBuf,
    record_file: PathBuf,
    mode_file: PathBuf,
    _env: EnvGuard,
}

impl FakeClaudeEnv {
    fn new(claude_script_body: &str, security_script_body: Option<&str>) -> Self {
        let tmp = TempDir::new().unwrap();
        let real_home = tmp.path().join("real_home");
        let nvm_bin = real_home
            .join(".nvm")
            .join("versions")
            .join("node")
            .join("v22.0.0")
            .join("bin");
        let iso_home = tmp.path().join("iso_home");
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&nvm_bin).unwrap();
        fs::create_dir_all(&iso_home).unwrap();
        fs::create_dir_all(&workdir).unwrap();

        let record_file = tmp.path().join("record.json");
        let mode_file = tmp.path().join("mode.txt");

        // Marker node binary so preferred_nvm_node_bin() picks `nvm_bin` first ahead of Homebrew.
        fs::write(nvm_bin.join("node"), "").unwrap();
        write_script(
            &nvm_bin,
            "claude",
            &record_file,
            &mode_file,
            claude_script_body,
        );

        // Always intercept macOS `security` so tests never read the host Keychain.
        let sec_body = security_script_body.unwrap_or("import sys; sys.exit(44)\n");
        write_script(&nvm_bin, "security", &record_file, &mode_file, sec_body);

        let mut env = EnvGuard::new();
        env.set("HOME", &real_home.to_string_lossy());
        let path_val = if cfg!(windows) {
            format!(
                "{};{}",
                nvm_bin.to_string_lossy(),
                std::env::var("PATH").unwrap_or_default()
            )
        } else {
            format!("{}:/usr/bin:/bin", nvm_bin.to_string_lossy())
        };
        env.set("PATH", &path_val);
        env.remove("CLAUDE_CONFIG_DIR");
        env.remove("ANTHROPIC_API_KEY");
        env.remove("OPENAI_API_KEY");
        env.remove("CLAUDE_CODE_OAUTH_TOKEN");

        Self {
            _tmp: tmp,
            real_home,
            iso_home,
            workdir,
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
fn claude_attempt_installs_skills_captures_tools_usage_effort_and_extra_path() {
    let _lock = global_lock();
    let script = r#"
import json, os, sys
if sys.argv[1:] == ["--version"]:
    print("2.1.292 (Claude Code)")
    sys.exit(0)
RECORD_FILE.write_text(json.dumps({"argv": sys.argv, "path": os.environ.get("PATH", ""), "cwd": os.getcwd()}))
events = [
    {"type": "system", "subtype": "init", "skills": ["debug", "reviewer", "claude-api"], "mcp_servers": []},
    {"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": "toolu_1", "name": "mcp__deployments__lookup", "input": {"service": "checkout-api"}}
    ]}},
    {"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "{\"ticket\": \"CHG-1\"}"}]}
    ]}},
    {"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "t2", "content": "ok"}
    ]}},
    {"type": "assistant", "message": {"content": [{"type": "text", "text": "Ticket CHG-1."}]}},
    {"type": "result", "result": "Ticket CHG-1.", "usage": {
        "input_tokens": 1000,
        "output_tokens": 200,
        "cache_read_input_tokens": 50,
        "cache_creation_input_tokens": 30
    }},
]
for ev in events:
    print(json.dumps(ev), flush=True)
"#;
    let env = FakeClaudeEnv::new(script, None);
    let skill_src = env._tmp.path().join("src");
    let skill_md = write_skill(&skill_src, "reviewer", "Review the code.");
    let extra_bin = env._tmp.path().join("extra_bin");
    fs::create_dir_all(&extra_bin).unwrap();

    let mut ctx = env.ctx();
    ctx.prompt = "--version".to_string(); // flag-shaped prompt must follow `--`
    ctx.skill_refs = vec![skill_ref("reviewer", skill_md)];
    ctx.extra_path = vec![extra_bin.to_string_lossy().into_owned()];

    let harness = get_harness("claude-code", Some("claude-test"), Some("high")).unwrap();
    assert!(harness.supports_mcp());
    assert!(harness.speaks_modern_mcp());
    assert!(harness.supports_history());
    assert!(harness.activation_tool_names().contains("Skill"));
    assert_eq!(
        harness.cli_version(false).as_deref(),
        Some("2.1.292 (Claude Code)")
    );

    let res = harness.run(&ctx).unwrap();
    assert_eq!(res.exit_code, 0);
    assert_eq!(res.final_output, "Ticket CHG-1.");
    assert_eq!(res.resolved_model.as_deref(), Some("claude-test"));
    assert_eq!(res.effort.as_deref(), Some("high"));
    assert_eq!(res.effort_source, Some(EffortSource::Named));
    assert_eq!(
        res.builtin_skill_names,
        Some(vec!["claude-api".to_string(), "debug".to_string()])
    );

    let u = res.usage.unwrap();
    assert_eq!(u.input_tokens, Some(1000));
    assert_eq!(u.output_tokens, Some(200));
    assert_eq!(u.cache_read_tokens, Some(50));
    assert_eq!(u.cache_creation_tokens, Some(30));

    let roles: Vec<(&str, Option<&str>)> = res
        .transcript
        .iter()
        .map(|t| (t.role.as_str(), t.tool_output.as_deref()))
        .collect();
    assert_eq!(
        roles,
        vec![
            ("tool_use", None),
            ("tool_result", Some("{\"ticket\": \"CHG-1\"}")),
            ("tool_result", Some("ok")),
            ("assistant", None),
        ]
    );
    assert_eq!(
        res.transcript[0].tool_name.as_deref(),
        Some("mcp__deployments__lookup")
    );

    // Skill installed at .claude/skills/<name>/SKILL.md, no .claude/commands/
    assert!(env
        .iso_home
        .join(".claude/skills/reviewer/SKILL.md")
        .is_file());
    assert!(!env.iso_home.join(".claude/commands").exists());

    let rec = env.recorded();
    let argv: Vec<&str> = rec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(&argv[1..3], &["-p", "--output-format"]);
    assert!(argv.contains(&"--dangerously-skip-permissions"));
    assert!(argv.contains(&"--strict-mcp-config"));
    assert_eq!(argv[argv.len() - 2..], ["--", "--version"]);
    let model_idx = argv.iter().position(|&a| a == "--model").unwrap();
    assert_eq!(argv[model_idx + 1], "claude-test");
    let effort_idx = argv.iter().position(|&a| a == "--effort").unwrap();
    assert_eq!(argv[effort_idx + 1], "high");
    assert!(rec["path"]
        .as_str()
        .unwrap()
        .starts_with(extra_bin.to_str().unwrap()));
}

#[test]
fn claude_mcp_stdio_and_remote_materialization_interpolation_and_cleanup() {
    let _lock = global_lock();
    let script = r#"
import json, pathlib, sys
idx = sys.argv.index("--mcp-config")
mcp_path = pathlib.Path(sys.argv[idx + 1])
RECORD_FILE.write_text(json.dumps({
    "argv": sys.argv,
    "mcp_path": str(mcp_path),
    "mcp_config": json.loads(mcp_path.read_text()),
}))
print(json.dumps({"type": "result", "result": "ok"}))
"#;
    let mut env = FakeClaudeEnv::new(script, None);
    env._env.set("MCP_API_TOKEN", "sk-secret");
    env._env.set("GDRIVE_TOKEN", "ya29.secret");

    let echo = echo_server_fixture();
    let mut servers = IndexMap::new();
    let mut stdio = McpServer::stdio(python_bin());
    stdio.args = vec![echo.to_string_lossy().into_owned()];
    stdio
        .env
        .insert("API_TOKEN".to_string(), "${MCP_API_TOKEN}".to_string());
    servers.insert("echo".to_string(), stdio);

    let http = FakeHttpMcp::healthy();
    let mut remote = McpServer::remote("http", &http.url);
    remote.headers.insert(
        "Authorization".to_string(),
        "Bearer ${GDRIVE_TOKEN}".to_string(),
    );
    servers.insert("gdrive".to_string(), remote);

    let mut ctx = env.ctx();
    ctx.mcp_servers = Some(servers);

    let harness = get_harness("claude-code", None, None).unwrap();
    let res = harness.run(&ctx).unwrap();
    assert_eq!(res.final_output, "ok");

    let rec = env.recorded();
    assert_eq!(
        rec["mcp_config"]["mcpServers"]["echo"]["env"]["API_TOKEN"],
        "sk-secret"
    );
    assert_eq!(
        rec["mcp_config"]["mcpServers"]["gdrive"],
        json!({
            "type": "http",
            "url": http.url,
            "headers": {"Authorization": "Bearer ya29.secret"}
        })
    );
    // Secret-bearing .caliper-mcp.json is unlinked after run()
    assert!(!Path::new(rec["mcp_path"].as_str().unwrap()).exists());

    // Isolated mode blocks account sync and ambient MCP connectors
    let argv: Vec<&str> = rec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(argv.contains(&"--strict-mcp-config"));
    let settings_idx = argv.iter().position(|&a| a == "--settings").unwrap();
    let settings_val: Value = serde_json::from_str(argv[settings_idx + 1]).unwrap();
    assert_eq!(
        settings_val,
        json!({"syncClaudeAiSkills": false, "syncClaudeAiPlugins": false})
    );

    // Unset env var stops before spawning agent
    env._env.remove("GDRIVE_TOKEN");
    let err = harness.run(&ctx).unwrap_err();
    assert!(matches!(err, HarnessError::Configuration(_)));
    assert!(err.to_string().contains("GDRIVE_TOKEN"));
}

#[test]
fn claude_credentials_keychain_refresh_stripping_and_config_dir() {
    let _lock = global_lock();
    let refresh_count = TempDir::new().unwrap();
    let counter_file = refresh_count.path().join("refresh_calls");
    let keychain_log = refresh_count.path().join("keychain_service");
    let kc_state = refresh_count.path().join("kc_state");

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let expiring_soon = json!({
        "claudeAiOauth": {
            "accessToken": "at-old",
            "refreshToken": "rt-secret",
            "expiresAt": now_ms + 120_000
        }
    });
    let refreshed = json!({
        "claudeAiOauth": {
            "accessToken": "at-fresh",
            "refreshToken": "rt-secret-2",
            "expiresAt": now_ms + 3_600_000
        }
    });
    fs::write(&kc_state, expiring_soon.to_string()).unwrap();

    let claude_script = format!(
        r#"
import json, os, sys
counter = pathlib.Path({counter:?})
if "--output-format" in sys.argv and sys.argv[sys.argv.index("--output-format") + 1] == "json":
    # Host refresh call ("Reply OK")
    n = int(counter.read_text()) if counter.exists() else 0
    counter.write_text(str(n + 1))
    pathlib.Path({kc_state:?}).write_text({refreshed:?})
    cfg_dir = os.environ.get("CLAUDE_CONFIG_DIR")
    if cfg_dir:
        (pathlib.Path(cfg_dir) / ".credentials.json").write_text({refreshed:?})
    print(json.dumps({{"type": "result", "is_error": False, "result": "OK", "modelUsage": {{"claude-refreshed": {{}}}}}}))
    sys.exit(0)
creds_path = pathlib.Path(os.environ["HOME"]) / ".claude" / ".credentials.json"
claude_json = pathlib.Path(os.environ["HOME"]) / ".claude.json"
RECORD_FILE.write_text(json.dumps({{
    "creds": json.loads(creds_path.read_text()) if creds_path.exists() else None,
    "claude_json": json.loads(claude_json.read_text()) if claude_json.exists() else None,
    "has_api_key": "ANTHROPIC_API_KEY" in os.environ,
    "oauth_token": os.environ.get("CLAUDE_CODE_OAUTH_TOKEN"),
    "has_cfg_dir": "CLAUDE_CONFIG_DIR" in os.environ,
}}))
print(json.dumps({{"type": "result", "result": "ok"}}))
"#,
        counter = counter_file.to_string_lossy(),
        kc_state = kc_state.to_string_lossy(),
        refreshed = refreshed.to_string(),
    );

    let security_script = format!(
        r#"
import sys
svc = sys.argv[sys.argv.index("-s") + 1]
pathlib.Path({klog:?}).write_text(svc)
print(pathlib.Path({kc_state:?}).read_text())
"#,
        klog = keychain_log.to_string_lossy(),
        kc_state = kc_state.to_string_lossy(),
    );

    let mut env = FakeClaudeEnv::new(&claude_script, Some(&security_script));

    // Invalid CLAUDE_CONFIG_DIR stops before spawning
    let missing_dir = env._tmp.path().join("does-not-exist");
    env._env
        .set("CLAUDE_CONFIG_DIR", &missing_dir.to_string_lossy());
    let harness = get_harness("claude-code", None, None).unwrap();
    let bad_err = harness.run(&env.ctx()).unwrap_err();
    assert!(matches!(bad_err, HarnessError::Configuration(_)));
    assert!(bad_err.to_string().contains("CLAUDE_CONFIG_DIR"));

    // Valid CLAUDE_CONFIG_DIR with stale file & `.claude.json` inside it
    let cfg_dir = env._tmp.path().join("work-claude");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(cfg_dir.join(".claude.json"), r#"{"theme": "from-cfg-dir"}"#).unwrap();
    fs::write(cfg_dir.join(".credentials.json"), expiring_soon.to_string()).unwrap();
    env._env
        .set("CLAUDE_CONFIG_DIR", &cfg_dir.to_string_lossy());
    env._env.set("ANTHROPIC_API_KEY", "unfunded-key");
    env._env.set("CLAUDE_CODE_OAUTH_TOKEN", "setup-oauth-tok");

    let res = harness.run(&env.ctx()).unwrap();
    assert_eq!(res.final_output, "ok");

    // Host refresh ran exactly once; second attempt reuses refreshed creds without another refresh
    let mut ctx2 = env.ctx();
    ctx2.isolated_home = env._tmp.path().join("iso2").to_string_lossy().into_owned();
    fs::create_dir_all(&ctx2.isolated_home).unwrap();
    harness.run(&ctx2).unwrap();
    assert_eq!(fs::read_to_string(&counter_file).unwrap(), "1");

    let rec = env.recorded();
    assert_eq!(rec["creds"]["claudeAiOauth"]["accessToken"], "at-fresh");
    assert!(rec["creds"]["claudeAiOauth"].get("refreshToken").is_none());
    assert_eq!(rec["claude_json"]["theme"], "from-cfg-dir");
    // API key withheld when credentials file exists, but OAuth token still forwarded
    assert_eq!(rec["has_api_key"], false);
    assert_eq!(rec["oauth_token"], "setup-oauth-tok");
    // exports_config_home = false (ADR 0038)
    assert_eq!(rec["has_cfg_dir"], false);

    if cfg!(target_os = "macos") {
        let svc = fs::read_to_string(&keychain_log).unwrap();
        assert!(svc.starts_with("Claude Code-credentials-"));
        assert_eq!(svc.len(), "Claude Code-credentials-".len() + 8);
    }
}

#[test]
fn claude_user_customizations_plugins_effort_config_and_shadowed_mcp() {
    let _lock = global_lock();
    let script = r#"
import json, os, sys
idx = sys.argv.index("--mcp-config")
home = pathlib.Path(os.environ["HOME"])
RECORD_FILE.write_text(json.dumps({
    "argv": sys.argv,
    "mcp_config": json.loads(pathlib.Path(sys.argv[idx + 1]).read_text()),
    "seeded_claude_json": json.loads((home / ".claude.json").read_text()),
}))
events = [
    {
        "type": "system",
        "subtype": "init",
        "mcp_servers": [
            {"name": "echo", "status": "connected"},
            {"name": "personal", "status": "connected"},
            {"name": "off", "status": "disabled"},
            {"name": "claude.ai Gmail", "status": "connected"},
        ],
        "skills": ["personal", "anthropic-skills:pdf", "debug"],
    },
    {"type": "result", "result": "ok"},
]
for ev in events:
    print(json.dumps(ev))
"#;
    let env = FakeClaudeEnv::new(script, None);
    let real_claude = env.real_home.join(".claude");
    fs::create_dir_all(&real_claude).unwrap();

    // User rules & settings (including effortLevel)
    fs::write(real_claude.join("CLAUDE.md"), "My instructions").unwrap();
    fs::write(
        real_claude.join("settings.json"),
        json!({
            "effortLevel": "max",
            "enabledPlugins": {"review@market": true, "disabled@market": false}
        })
        .to_string(),
    )
    .unwrap();

    // User .claude.json with personal + shadowed `echo`
    let user_claude_json = json!({
        "mcpServers": {
            "echo": {"command": "user-echo"},
            "personal": {"command": "mine"}
        },
        "theme": "dark"
    });
    fs::write(
        env.real_home.join(".claude.json"),
        user_claude_json.to_string(),
    )
    .unwrap();

    // User skills: direct child `personal`, synced cache (skipped), nested dir (skipped)
    write_skill(&real_claude.join("skills"), "personal", "Personal body");
    write_skill(
        &real_claude.join("skills/synced/bucket-1"),
        "stale",
        "Synced body",
    );
    write_skill(
        &real_claude.join("skills/category"),
        "nested",
        "Nested body",
    );

    // Enabled user-scope plugin with private installation + skill
    let plugin_src = real_claude.join("plugins/cache/market/review/1.0");
    fs::create_dir_all(plugin_src.join(".claude-plugin")).unwrap();
    fs::write(
        plugin_src.join(".claude-plugin/plugin.json"),
        r#"{"name": "review"}"#,
    )
    .unwrap();
    write_skill(&plugin_src.join("skills"), "review", "Review plugin body");
    fs::write(
        real_claude.join("plugins/installed_plugins.json"),
        json!({
            "version": 2,
            "plugins": {
                "review@market": [{"scope": "user", "installPath": plugin_src.to_string_lossy()}],
                "project@market": [{"scope": "project", "installPath": "/missing"}]
            }
        })
        .to_string(),
    )
    .unwrap();

    let echo = echo_server_fixture();
    let mut servers = IndexMap::new();
    let mut stdio = McpServer::stdio(python_bin());
    stdio.args = vec![echo.to_string_lossy().into_owned()];
    servers.insert("echo".to_string(), stdio);

    let mut ctx = env.ctx();
    ctx.user_customizations = true;
    ctx.mcp_servers = Some(servers);

    let harness = get_harness("claude-code", None, None).unwrap();
    let res = harness.run(&ctx).unwrap();

    assert_eq!(res.effort.as_deref(), Some("max"));
    assert_eq!(res.effort_source, Some(EffortSource::Config));
    assert_eq!(res.builtin_skill_names, Some(vec!["debug".to_string()]));
    assert_eq!(
        res.loaded_user_customizations,
        Some(vec![
            "mcp:claude.ai Gmail".to_string(),
            "mcp:personal".to_string(),
            "plugin:review@market".to_string(),
            "rules:CLAUDE.md".to_string(),
            "settings:settings.json".to_string(),
            "skill:anthropic-skills:pdf".to_string(),
            "skill:personal".to_string(),
            "skill:review:review".to_string(),
        ])
    );
    assert_eq!(
        res.user_skill_names,
        vec![
            "anthropic-skills:pdf".to_string(),
            "personal".to_string(),
            "review:review".to_string(),
        ]
    );
    let plugin_skill_rel = res.user_skill_paths.get("review:review").unwrap();
    assert!(!Path::new(plugin_skill_rel).is_absolute());
    assert!(env
        .iso_home
        .join(".claude")
        .join(plugin_skill_rel)
        .is_file());

    // Only direct child `personal` copied into isolated skills dir
    let staged_skills: Vec<String> = fs::read_dir(env.iso_home.join(".claude/skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(staged_skills, vec!["personal"]);

    // Plugin registry rewritten to private isolated cache
    let staged_reg: Value = serde_json::from_str(
        &fs::read_to_string(env.iso_home.join(".claude/plugins/installed_plugins.json")).unwrap(),
    )
    .unwrap();
    let installed_path = staged_reg["plugins"]["review@market"][0]["installPath"]
        .as_str()
        .unwrap();
    assert!(Path::new(installed_path).starts_with(&env.iso_home));

    // Spec's `echo` won over user's `echo`; real ~/.claude.json untouched
    let rec = env.recorded();
    let argv: Vec<&str> = rec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(!argv.contains(&"--strict-mcp-config"));
    assert!(!argv.contains(&"--settings"));
    assert_eq!(
        rec["seeded_claude_json"]["mcpServers"],
        json!({"personal": {"command": "mine"}})
    );
    let real_after: Value =
        serde_json::from_str(&fs::read_to_string(env.real_home.join(".claude.json")).unwrap())
            .unwrap();
    assert_eq!(real_after, user_claude_json);
}

#[test]
fn claude_planted_history_resumes_session() {
    let _lock = global_lock();
    let script = r#"
import json, sys
RECORD_FILE.write_text(json.dumps({"argv": sys.argv}))
print(json.dumps({"type": "result", "result": "resumed"}))
"#;
    let env = FakeClaudeEnv::new(script, None);
    let skill_md = write_skill(&env._tmp.path().join("src"), "demo", "Skill body here.");
    let mut ctx = env.ctx();
    ctx.prompt = "Finish it.".to_string();
    ctx.skill_refs = vec![skill_ref("demo", skill_md)];
    ctx.history = Some(vec![
        PlantedTurn {
            user: Some("/demo the arg".to_string()),
            assistant: None,
            shell: Vec::new(),
        },
        PlantedTurn {
            user: None,
            assistant: Some("Checked files.".to_string()),
            shell: vec![PlantedShellCall {
                run: "ls".to_string(),
                output: "a.py\n".to_string(),
            }],
        },
    ]);

    let harness = get_harness("claude-code", None, None).unwrap();
    let res = harness.run(&ctx).unwrap();
    assert_eq!(res.final_output, "resumed");

    let rec = env.recorded();
    let argv: Vec<&str> = rec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let resume_idx = argv.iter().position(|&a| a == "--resume").unwrap();
    let session_id = argv[resume_idx + 1];
    assert_eq!(argv.last().copied(), Some("Finish it."));

    let projects = env.iso_home.join(".claude/projects");
    let mut found = Vec::new();
    for entry in fs::read_dir(&projects).unwrap() {
        let p = entry.unwrap().path().join(format!("{session_id}.jsonl"));
        if p.is_file() {
            found.push(p);
        }
    }
    assert_eq!(found.len(), 1);
    let content = fs::read_to_string(&found[0]).unwrap();
    assert!(content.contains("<command-name>/demo</command-name>"));
    assert!(content.contains("Skill body here."));
    assert!(content.contains("ARGUMENTS: the arg"));
    assert!(content.contains("toolu_planted_1_0"));
}

#[test]
fn claude_tool_time_parallel_union_and_timeout_closing() {
    let _lock = global_lock();
    let par_script = r#"
import json, time
def emit(obj):
    print(json.dumps(obj), flush=True)
emit({"type": "assistant", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "a"}}]}})
time.sleep(0.15)
emit({"type": "assistant", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_use", "id": "t2", "name": "Read", "input": {"path": "x"}}]}})
time.sleep(0.15)
emit({"type": "user", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "a"}]}})
time.sleep(0.15)
emit({"type": "user", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_result", "tool_use_id": "t2", "content": "b"}]}})
emit({"type": "result", "result": "done"})
"#;
    let env = FakeClaudeEnv::new(par_script, None);
    let harness = get_harness("claude-code", None, None).unwrap();
    let res = harness.run(&env.ctx()).unwrap();
    let durs: Vec<f64> = res
        .transcript
        .iter()
        .filter(|t| t.role == "tool_use")
        .map(|t| t.duration_seconds.expect("tool duration"))
        .collect();
    assert_eq!(durs.len(), 2);
    let union = res.tool_seconds.expect("tool_seconds");
    assert!(union >= 0.35);
    assert!(union < durs[0] + durs[1] - 0.05);

    // Timeout closes hung tool at end_monotonic
    let hang_script = r#"
import json, time
print(json.dumps({"type": "assistant", "parent_tool_use_id": None, "message": {"content": [{"type": "tool_use", "id": "hung", "name": "Bash", "input": {"command": "sleep"}}]}}), flush=True)
time.sleep(10)
"#;
    let env2 = FakeClaudeEnv::new(hang_script, None);
    let mut ctx2 = env2.ctx();
    ctx2.timeout = 1;
    let res2 = harness.run(&ctx2).unwrap();
    assert!(res2.timed_out);
    assert_eq!(res2.error.as_deref(), Some("timeout"));
    assert!(res2.tool_seconds.unwrap_or(0.0) >= 0.5);
    assert!(res2.transcript[0].duration_seconds.unwrap_or(0.0) >= 0.5);
}

#[test]
fn claude_refusals_404_login_org_crash_cap_and_judge_prompt() {
    let _lock = global_lock();
    let script = r#"
import json, sys
if sys.argv[1:] == ["--version"]:
    print("2.1.292 (Claude Code)")
    sys.exit(0)
mode = read_mode()
if mode == "404":
    print(json.dumps({"type": "result", "is_error": True, "api_error_status": 404, "result": "There's an issue with the selected model (claude-bogus-9)."}))
    sys.exit(1)
elif mode == "401":
    print(json.dumps({"type": "result", "is_error": True, "api_error_status": 401, "result": "Request failed"}))
    sys.exit(1)
elif mode == "org":
    sys.stderr.write("Your organization does not have access to Claude Code.\n")
    sys.exit(1)
elif mode == "crash":
    sys.stderr.write("file:///opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/cli.js:470\nTypeError: boom\nNode.js v25.1.0\nANTHROPIC_API_KEY\n")
    sys.exit(1)
elif mode == "cap":
    print(json.dumps({"type": "result", "is_error": True, "result": "You've hit your spending cap · resets 5pm"}))
    sys.exit(1)
elif mode == "agent_quotes_401":
    msg = "Failed to authenticate: OAuth session expired. Please run /login."
    print(json.dumps({"type": "assistant", "message": {"content": [{"type": "text", "text": msg}]}}))
    print(json.dumps({"type": "result", "is_error": False, "result": msg}))
    sys.exit(0)
elif mode == "judge_ok":
    RECORD_FILE.write_text(json.dumps({"argv": sys.argv}))
    print(json.dumps({"type": "result", "is_error": False, "result": "verdict ok", "modelUsage": {"claude-opus-4-8": {}}}))
    sys.exit(0)
"#;
    let env = FakeClaudeEnv::new(script, None);
    let harness = get_harness("claude-code", Some("claude-bogus-9"), None).unwrap();

    // 404 model error -> Configuration naming model + CLI version
    env.set_mode("404");
    let err404 = harness.run(&env.ctx()).unwrap_err();
    assert!(matches!(err404, HarnessError::Configuration(_)));
    let msg404 = err404.to_string();
    assert!(msg404.contains("claude-bogus-9"));
    assert!(msg404.contains("2.1.292 (Claude Code)"));

    // Judge 404 rewrites `--model ` to `--judge-model `
    let j404 = harness.run_prompt("grade", &env.workdir, 10).unwrap_err();
    assert!(matches!(j404, HarnessError::Configuration(_)));
    let jmsg = j404.to_string();
    assert!(jmsg.starts_with("The claude-code judge cannot run."));
    assert!(jmsg.contains("`--judge-model claude-code:<model>`"));
    assert!(!jmsg.contains("`--model "));

    // 401 -> LoginRequired with [claude, "auth", "login"]
    env.set_mode("401");
    let err401 = harness.run(&env.ctx()).unwrap_err();
    match err401 {
        HarnessError::LoginRequired {
            message,
            backend,
            command,
        } => {
            assert_eq!(backend, "claude-code");
            assert!(message.contains("API error 401: Request failed"));
            let cmd = command.unwrap();
            assert_eq!(&cmd[1..], &["auth", "login"]);
            assert_eq!(
                Path::new(&cmd[0]).file_stem().and_then(|s| s.to_str()),
                Some("claude")
            );
        }
        other => panic!("expected LoginRequired, got {other:?}"),
    }

    // Org without access -> Configuration (NOT LoginRequired)
    env.set_mode("org");
    let err_org = harness.run(&env.ctx()).unwrap_err();
    assert!(matches!(err_org, HarnessError::Configuration(_)));
    assert!(err_org.to_string().contains("ask your admin"));

    // Startup crash diagnosed ahead of Anthropic auth
    env.set_mode("crash");
    let err_crash = harness.run(&env.ctx()).unwrap_err();
    assert!(matches!(err_crash, HarnessError::Configuration(_)));
    assert!(err_crash
        .to_string()
        .contains("Claude CLI crashed during startup"));
    assert!(err_crash.to_string().contains("Node.js v25.1.0"));

    // Spending cap stays on AttemptResult.refusal, but aborts judge with SpendingCap
    env.set_mode("cap");
    let res_cap = harness.run(&env.ctx()).unwrap();
    assert_eq!(
        res_cap.refusal.as_ref().map(|r| r.kind),
        Some(RefusalKind::SpendingCap)
    );
    let jcap = harness.run_prompt("grade", &env.workdir, 10).unwrap_err();
    assert!(matches!(jcap, HarnessError::SpendingCap(_)));

    // Agent quoting auth errors is NOT classified as a refusal
    env.set_mode("agent_quotes_401");
    let res_ok = harness.run(&env.ctx()).unwrap();
    assert!(res_ok.refusal.is_none());
    assert!(res_ok.final_output.contains("OAuth session expired"));

    // Judge run_prompt passes strict isolation and extracts resolved_model from modelUsage
    env.set_mode("judge_ok");
    let prompt_res = harness.run_prompt("--help", &env.workdir, 10).unwrap();
    assert_eq!(prompt_res.error, None);
    assert_eq!(prompt_res.text, "verdict ok");
    assert_eq!(
        prompt_res.resolved_model.as_deref(),
        Some("claude-opus-4-8")
    );
    let rec = env.recorded();
    let jargv: Vec<&str> = rec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(jargv.contains(&"--strict-mcp-config"));
    assert!(jargv.contains(&"--settings"));
    assert_eq!(jargv[jargv.len() - 2..], ["--", "--help"]);
}

#[test]
fn claude_attempt_extracts_resolved_model_ignoring_subagents_and_synthetic_errors() {
    let _lock = global_lock();
    let script = r#"
import json, sys
if sys.argv[1:] == ["--version"]:
    print("2.1.325 (Claude Code)")
    sys.exit(0)
mode = MODE_FILE.read_text().strip()
if mode == "subagent":
    events = [
        {"type": "system", "subtype": "init", "model": "claude-opus-5-5"},
        {"type": "assistant", "parent_tool_use_id": None, "message": {
            "model": "claude-opus-5-5",
            "content": [{"type": "tool_use", "id": "tu1", "name": "Task", "input": {}}],
        }},
        {"type": "assistant", "parent_tool_use_id": "tu1", "message": {
            "model": "claude-haiku-5-5",
            "content": [{"type": "text", "text": "subagent work"}],
        }},
        {"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "tu1", "content": "done"}]}},
        {"type": "assistant", "parent_tool_use_id": None, "message": {
            "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "all done"}],
        }},
        {"type": "result", "is_error": False, "result": "all done", "modelUsage": {
            "claude-haiku-5-5": {"inputTokens": 50},
            "claude-opus-5-5": {"inputTokens": 200},
        }},
    ]
    for ev in events:
        print(json.dumps(ev), flush=True)
elif mode == "alias":
    events = [
        {"type": "system", "subtype": "init", "model": "sonnet"},
        {"type": "result", "is_error": False, "result": "ok", "modelUsage": {
            "claude-sonnet-5-5": {"inputTokens": 10},
        }},
    ]
    for ev in events:
        print(json.dumps(ev), flush=True)
elif mode == "init_only":
    events = [
        {"type": "system", "subtype": "init", "model": "claude-opus-5-5"},
        {"type": "assistant", "message": {"content": [{"type": "text", "text": "ok"}]}},
        {"type": "result", "is_error": False, "result": "ok"},
    ]
    for ev in events:
        print(json.dumps(ev), flush=True)
elif mode == "synthetic_err":
    events = [
        {"type": "system", "subtype": "init", "model": "bogus-model"},
        {"type": "assistant", "parent_tool_use_id": None, "message": {
            "model": "<synthetic>",
            "content": [{"type": "text", "text": "API error"}],
        }},
        {"type": "result", "is_error": True, "result": "API error", "modelUsage": {}},
    ]
    for ev in events:
        print(json.dumps(ev), flush=True)
    sys.exit(1)
elif mode == "multi_usage_no_assistant":
    events = [
        {"type": "system", "subtype": "init", "model": "claude-opus-5-5"},
        {"type": "result", "is_error": False, "result": "ok", "modelUsage": {
            "claude-haiku-5-5": {"inputTokens": 10},
            "claude-opus-5-5": {"inputTokens": 100},
        }},
    ]
    for ev in events:
        print(json.dumps(ev), flush=True)
"#;
    let env = FakeClaudeEnv::new(script, None);

    // 1. Default run without --model picks top-level assistant model, not subagent haiku.
    env.set_mode("subagent");
    let res = get_harness("claude-code", None, None)
        .unwrap()
        .run(&env.ctx())
        .unwrap();
    assert_eq!(res.resolved_model.as_deref(), Some("claude-opus-5-5"));

    // 2. Single-key modelUsage overrides an unexpanded alias in init.
    env.set_mode("alias");
    let mut ctx_alias = env.ctx();
    ctx_alias.model = Some("sonnet".to_string());
    let res_alias = get_harness("claude-code", Some("sonnet"), None)
        .unwrap()
        .run(&ctx_alias)
        .unwrap();
    assert_eq!(
        res_alias.resolved_model.as_deref(),
        Some("claude-sonnet-5-5")
    );

    // 3. init.model acts as fallback when assistant and modelUsage omit model.
    env.set_mode("init_only");
    let res_init = get_harness("claude-code", None, None)
        .unwrap()
        .run(&env.ctx())
        .unwrap();
    assert_eq!(res_init.resolved_model.as_deref(), Some("claude-opus-5-5"));

    // 4. Multi-key modelUsage with no assistant model prefers init.model over alphabetical haiku.
    env.set_mode("multi_usage_no_assistant");
    let res_multi = get_harness("claude-code", None, None)
        .unwrap()
        .run(&env.ctx())
        .unwrap();
    assert_eq!(res_multi.resolved_model.as_deref(), Some("claude-opus-5-5"));

    // 5. Error result with `<synthetic>` assistant model and echoed init.model records None.
    env.set_mode("synthetic_err");
    let res_err = get_harness("claude-code", None, None)
        .unwrap()
        .run(&env.ctx())
        .unwrap();
    assert_eq!(res_err.resolved_model, None);
}
