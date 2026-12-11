mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use caliper_core::{EffortSource, McpServer, PlantedShellCall, PlantedTurn, RunContext};
use caliper_harness::{get_harness, user_layer::UNLISTED_MCP, HarnessError};
use caliper_runtime::chatgpt::PLAN_SCOPE;
use indexmap::IndexMap;
use serde_json::{json, Value};
use tempfile::TempDir;

use common::{
    echo_server_fixture, global_lock, python_bin, run_context, skill_ref, write_skill, EnvGuard,
};

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

fn write_script(dir: &Path, name: &str, record: &Path, mode: &Path, body: &str) -> PathBuf {
    let path = dir.join(name);
    let header = format!(
        "#!/usr/bin/env python3\nimport pathlib\nRECORD_FILE = pathlib.Path({:?})\nMODE_FILE = pathlib.Path({:?})\ndef read_mode(default='ok'):\n    return MODE_FILE.read_text().strip() if MODE_FILE.exists() else default\n",
        record.to_string_lossy(),
        mode.to_string_lossy(),
    );
    fs::write(&path, format!("{header}{body}")).unwrap();
    make_executable(&path);
    path
}

struct FakeCodexEnv {
    _tmp: TempDir,
    real_home: PathBuf,
    xdg_config: PathBuf,
    iso_home: PathBuf,
    workdir: PathBuf,
    cli_path: PathBuf,
    record_file: PathBuf,
    mode_file: PathBuf,
    _env: EnvGuard,
}

impl FakeCodexEnv {
    fn new(script_body: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        let real_home = tmp.path().join("real_home");
        let xdg_config = tmp.path().join("xdg_config");
        let iso_home = tmp.path().join("iso_home");
        let workdir = tmp.path().join("work");
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(real_home.join(".codex")).unwrap();
        fs::create_dir_all(&xdg_config).unwrap();
        fs::create_dir_all(&iso_home).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        let record_file = tmp.path().join("record.json");
        let mode_file = tmp.path().join("mode.txt");
        let cli_path = write_script(&bin_dir, "codex", &record_file, &mode_file, script_body);

        let mut env = EnvGuard::new();
        env.set("HOME", &real_home.to_string_lossy());
        env.set("XDG_CONFIG_HOME", &xdg_config.to_string_lossy());
        env.set("CODEX_CLI_PATH", &cli_path.to_string_lossy());
        env.remove("CODEX_HOME");

        Self {
            _tmp: tmp,
            real_home,
            xdg_config,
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
fn codex_attempt_flags_stdin_tools_usage_cache_subtraction_and_rollout_context() {
    let _lock = global_lock();
    let script = r#"
import json, os, sys
if sys.argv[1:] == ["--version"]:
    print("codex-cli 0.164.0")
    sys.exit(0)
prompt_in = sys.stdin.read()
codex_home = pathlib.Path(os.environ["CODEX_HOME"])
RECORD_FILE.write_text(json.dumps({"argv": sys.argv, "stdin": prompt_in, "cwd": os.getcwd(), "codex_home": str(codex_home)}))
day = codex_home / "sessions" / "2026" / "12" / "05"
day.mkdir(parents=True, exist_ok=True)
(day / "rollout-2026-12-05T01-00-00-s1.jsonl").write_text("\n".join([
    json.dumps({"type": "session_meta", "payload": {"id": "s1"}}),
    json.dumps({"type": "turn_context", "payload": {"model": "gpt-6.1-sol", "effort": "high"}}),
]) + "\n")
events = [
    {"type": "thread.started", "thread_id": "t1"},
    {"type": "item.started", "item": {"id": "r1", "type": "reasoning"}},
    {"type": "item.completed", "item": {"id": "r1", "type": "reasoning", "text": "thinking"}},
    {"type": "item.started", "item": {"id": "i0", "type": "command_execution", "command": "ls -la"}},
    {"type": "item.completed", "item": {"id": "i0", "type": "command_execution", "command": "ls -la", "aggregated_output": "README.md\n", "exit_code": 0, "status": "completed"}},
    {"type": "item.started", "item": {"id": "i1", "type": "mcp_tool_call", "server": "echo", "tool": "secret_word", "arguments": {"q": 1}}},
    {"type": "item.completed", "item": {"id": "i1", "type": "mcp_tool_call", "server": "echo", "tool": "secret_word", "arguments": {"q": 1}, "result": {"content": [{"type": "text", "text": "caliper"}]}, "status": "completed"}},
    {"type": "item.completed", "item": {"id": "m1", "type": "agent_message", "text": "VALID"}},
    {"type": "turn.completed", "usage": {"input_tokens": 16882, "cached_input_tokens": 1920, "output_tokens": 17, "reasoning_output_tokens": 10}},
]
for ev in events:
    print(json.dumps(ev), flush=True)
"#;
    let env = FakeCodexEnv::new(script);
    let skill_md = write_skill(&env._tmp.path().join("src"), "careful", "Use carefully.");

    let mut ctx = env.ctx();
    ctx.prompt = "Validate the spec".to_string();
    ctx.skill_refs = vec![skill_ref("careful", skill_md)];

    let harness = get_harness("codex", Some("gpt-5.6"), Some("high")).unwrap();
    assert!(harness.supports_mcp());
    assert!(!harness.speaks_modern_mcp());
    assert!(harness.supports_history());
    assert_eq!(
        harness.cli_version(false).as_deref(),
        Some("codex-cli 0.164.0")
    );

    let res = harness.run(&ctx).unwrap();
    assert_eq!(res.exit_code, 0);
    assert_eq!(res.final_output, "VALID");
    assert_eq!(res.resolved_model.as_deref(), Some("gpt-6.1-sol"));
    assert_eq!(res.effort.as_deref(), Some("high"));
    assert_eq!(res.effort_source, Some(EffortSource::Reported));

    // OpenAI input_tokens subtracts cached_input_tokens
    let u = res.usage.unwrap();
    assert_eq!(u.input_tokens, Some(16882 - 1920));
    assert_eq!(u.cache_read_tokens, Some(1920));
    assert_eq!(u.output_tokens, Some(17));
    assert_eq!(u.cache_creation_tokens, None);

    // Skill installed at .codex/skills/careful/SKILL.md
    assert!(env
        .iso_home
        .join(".codex/skills/careful/SKILL.md")
        .is_file());

    // Transcript captures shell + MCP tool call, skipping reasoning
    let tool_names: Vec<&str> = res
        .transcript
        .iter()
        .filter(|t| t.role == "tool_use")
        .map(|t| t.tool_name.as_deref().unwrap())
        .collect();
    assert_eq!(tool_names, vec!["shell", "mcp__echo__secret_word"]);
    assert!(res.transcript[1]
        .tool_output
        .as_deref()
        .unwrap()
        .contains("exit_code=0"));
    assert!(res.transcript[3]
        .tool_output
        .as_deref()
        .unwrap()
        .contains("caliper"));

    let rec = env.recorded();
    assert_eq!(rec["stdin"], "Validate the spec");
    let argv: Vec<&str> = rec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(argv[1], "exec");
    assert_eq!(argv.last().copied(), Some("-"));
    assert!(argv.contains(&"--json"));
    assert!(argv.contains(&"--skip-git-repo-check"));
    assert!(argv.contains(&"--dangerously-bypass-approvals-and-sandbox"));
    assert!(argv.contains(&"features.apps=false"));
    assert!(argv.contains(&"features.plugins=false"));
    assert!(argv.contains(&r#"model_reasoning_effort="high""#));
    let m_idx = argv.iter().position(|&a| a == "--model").unwrap();
    assert_eq!(argv[m_idx + 1], "gpt-5.6");
}

#[test]
fn codex_mcp_stdio_and_remote_config_toml_and_model_stripping() {
    let _lock = global_lock();
    let script = r#"
import sys
if sys.argv[1:] == ["--version"]:
    print("codex-cli 0.145.0")
    sys.exit(0)
print("OK")
"#;
    let mut env = FakeCodexEnv::new(script);
    env._env.set("MCP_TOKEN", "s3cr3t");

    // Operator config.toml carries top-level model pin, behavioral settings, connection keys, and personal server
    fs::write(env.real_home.join(".codex/auth.json"), "{}").unwrap();
    fs::write(
        env.real_home.join(".codex/config.toml"),
        "model = \"gpt-5.5\"\n\
         approval_policy = \"never\"\n\
         model_provider = \"custom\"\n\
         \n\
         [mcp_servers.personal]\n\
         command = \"my-private-server\"\n\
         \n\
         [history]\n\
         persistence = \"none\"\n",
    )
    .unwrap();

    let echo = echo_server_fixture();
    let mut servers = IndexMap::new();
    let mut stdio = McpServer::stdio(python_bin());
    stdio.args = vec![echo.to_string_lossy().into_owned()];
    stdio.env.insert("DEBUG".to_string(), "1".to_string());
    servers.insert("echo".to_string(), stdio);

    let mut remote = McpServer::remote("http", "https://mcp.example.com/gdrive");
    remote.headers.insert(
        "Authorization".to_string(),
        "Bearer ${MCP_TOKEN}".to_string(),
    );
    servers.insert("gdrive".to_string(), remote);

    let mut ctx = env.ctx();
    ctx.mcp_servers = Some(servers);

    let harness = get_harness("codex", None, None).unwrap();
    harness.run(&ctx).unwrap();

    let cfg_path = env.iso_home.join(".codex/config.toml");
    let cfg: toml::Value = toml::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert!(cfg.get("model").is_none());
    assert!(cfg.get("approval_policy").is_none());
    assert!(cfg.get("history").is_none());
    assert_eq!(cfg["model_provider"].as_str(), Some("custom"));
    assert!(cfg["mcp_servers"].get("personal").is_none());
    assert_eq!(
        cfg["mcp_servers"]["echo"]["env"]["DEBUG"].as_str(),
        Some("1")
    );
    assert_eq!(
        cfg["mcp_servers"]["gdrive"]["url"].as_str(),
        Some("https://mcp.example.com/gdrive")
    );
    assert_eq!(
        cfg["mcp_servers"]["gdrive"]["http_headers"]["Authorization"].as_str(),
        Some("Bearer s3cr3t")
    );
    assert!(env.iso_home.join(".codex/auth.json").is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o077,
            0
        );
    }

    // Missing MCP env var stops before spawning
    env._env.remove("MCP_TOKEN");
    let err = harness.run(&ctx).unwrap_err();
    assert!(matches!(err, HarnessError::Configuration(_)));
    assert!(err.to_string().contains("MCP_TOKEN"));

    // Invalid host TOML refuses clearly
    env._env.set("MCP_TOKEN", "s3cr3t");
    fs::write(env.real_home.join(".codex/config.toml"), "this is = = bad").unwrap();
    let bad = harness.run(&ctx).unwrap_err();
    assert!(matches!(bad, HarnessError::Configuration(_)));
    assert!(bad.to_string().contains("not valid TOML"));
}

#[test]
fn codex_user_customizations_plugins_symlinks_codex_apps_and_ablation() {
    let _lock = global_lock();
    let script = r#"
import json, sys
if sys.argv[1:] == ["--version"]:
    print("codex-cli 0.145.0")
    sys.exit(0)
RECORD_FILE.write_text(json.dumps({"argv": sys.argv}))
print("OK")
"#;
    let env = FakeCodexEnv::new(script);
    let real_codex = env.real_home.join(".codex");
    fs::write(
        real_codex.join("auth.json"),
        r#"{"tokens": {"access_token": "t"}}"#,
    )
    .unwrap();
    fs::write(real_codex.join("AGENTS.md"), "Agent rules").unwrap();
    fs::write(real_codex.join("AGENTS.override.md"), "Override rules").unwrap();
    fs::write(
        real_codex.join("config.toml"),
        "model = \"pinned\"\n\
         developer_instructions = \"mine\"\n\
         \n\
         [features]\n\
         plugins = false\n\
         \n\
         [mcp_servers.personal]\n\
         command = \"my-server\"\n\
         \n\
         [mcp_servers.ablated]\n\
         command = \"ablated-server\"\n",
    )
    .unwrap();

    // User skill + hidden .system skill (skipped)
    write_skill(&real_codex.join("skills"), "personal", "User skill");
    write_skill(&real_codex.join("skills/.system"), "imagegen", "Built-in");

    // Plugins with internal + escaping symlinks
    let shared = real_codex.join("shared");
    let plugin_dir = real_codex.join("plugins/cache/cua");
    fs::create_dir_all(&shared).unwrap();
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(shared.join("asset.txt"), "shared").unwrap();
    fs::write(plugin_dir.join("local.txt"), "local").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("local.txt", plugin_dir.join("inside")).unwrap();
        std::os::unix::fs::symlink("../../../shared/asset.txt", plugin_dir.join("outside"))
            .unwrap();
    }

    let mut ctx = env.ctx();
    ctx.user_customizations = true;
    ctx.spec_mcp_names.insert("ablated".to_string());

    let harness = get_harness("codex", None, None).unwrap();
    let res = harness.run(&ctx).unwrap();

    // Model pin still stripped even with user_customizations; developer_instructions kept; ablated excluded
    let cfg: toml::Value =
        toml::from_str(&fs::read_to_string(env.iso_home.join(".codex/config.toml")).unwrap())
            .unwrap();
    assert!(cfg.get("model").is_none());
    assert_eq!(cfg["developer_instructions"].as_str(), Some("mine"));
    assert!(cfg["mcp_servers"].get("personal").is_some());
    assert!(cfg["mcp_servers"].get("ablated").is_none());

    assert!(env.iso_home.join(".codex/AGENTS.md").is_file());
    assert!(env.iso_home.join(".codex/AGENTS.override.md").is_file());
    assert!(env
        .iso_home
        .join(".codex/skills/personal/SKILL.md")
        .is_file());
    assert!(!env.iso_home.join(".codex/skills/imagegen").exists());

    #[cfg(unix)]
    {
        let copied = env.iso_home.join(".codex/plugins/cache/cua");
        assert_eq!(
            fs::read_link(copied.join("inside")).unwrap(),
            PathBuf::from("local.txt")
        );
        assert_eq!(
            fs::read_to_string(copied.join("outside")).unwrap(),
            "shared"
        );
    }

    assert_eq!(
        res.loaded_user_customizations,
        Some(vec![
            "mcp:codex_apps".to_string(),
            "mcp:personal".to_string(),
            "rules:AGENTS.md".to_string(),
            "rules:AGENTS.override.md".to_string(),
            "settings:config.toml".to_string(),
            "skill:personal".to_string(),
        ])
    );

    // Without `plugins = false`, ChatGPT auth marks MCP inventory as unlisted (`mcp:(not listed)`)
    fs::write(
        real_codex.join("config.toml"),
        "[mcp_servers.personal]\ncommand = \"my-server\"\n",
    )
    .unwrap();
    let iso2 = env._tmp.path().join("iso2");
    fs::create_dir_all(&iso2).unwrap();
    let mut ctx2 = env.ctx();
    ctx2.isolated_home = iso2.to_string_lossy().into_owned();
    ctx2.user_customizations = true;
    let res2 = harness.run(&ctx2).unwrap();
    assert!(res2
        .loaded_user_customizations
        .as_ref()
        .unwrap()
        .contains(&UNLISTED_MCP.to_string()));
}

#[test]
fn codex_chatgpt_plan_login_auth_env_provider_flags_lapsed_and_judge() {
    let _lock = global_lock();
    let script = r#"
import json, os, sys
if sys.argv[1:] == ["--version"]:
    print("codex-cli 0.164.0")
    sys.exit(0)
if "--output-last-message" in sys.argv:
    out_path = pathlib.Path(sys.argv[sys.argv.index("--output-last-message") + 1])
    out_path.write_text("judge ok\n")
RECORD_FILE.write_text(json.dumps({
    "argv": sys.argv,
    "token": os.environ.get("CALIPER_CHATGPT_ACCESS_TOKEN"),
    "codex_home": os.environ.get("CODEX_HOME"),
}))
mode = read_mode()
if mode == "plan_err":
    sys.stderr.write("ERROR: subscription_sharing_user_not_eligible\n")
    sys.exit(1)
print("OK")
"#;
    let env = FakeCodexEnv::new(script);
    fs::write(
        env.real_home.join(".codex/auth.json"),
        r#"{"should_not": "copy"}"#,
    )
    .unwrap();

    // Seed valid ChatGPT plan login in XDG_CONFIG_HOME/caliper/chatgpt.json
    let cal_dir = env.xdg_config.join("caliper");
    fs::create_dir_all(&cal_dir).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    fs::write(
        cal_dir.join("chatgpt.json"),
        json!({
            "client_id": "cid-1",
            "access_token": "plan-access-tok",
            "refresh_token": "plan-refresh-tok",
            "scope": format!("openid {PLAN_SCOPE}"),
            "expires_at": now + 3600.0,
            "lifetime": 3600.0,
        })
        .to_string(),
    )
    .unwrap();

    let harness = get_harness("codex", None, None).unwrap();
    assert_eq!(
        harness.login_command(),
        Some(vec![
            "caliper".to_string(),
            "login".to_string(),
            "chatgpt".to_string()
        ])
    );

    // Attempt gets plan provider flags + access token env, never copies ~/.codex/auth.json
    let res = harness.run(&env.ctx()).unwrap();
    assert_eq!(res.final_output, "OK");
    assert!(!env.iso_home.join(".codex/auth.json").exists());
    let rec = env.recorded();
    assert_eq!(rec["token"], "plan-access-tok");
    let argv: Vec<&str> = rec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(argv.contains(&r#"model_provider="caliper_chatgpt_plan""#));
    assert!(argv.contains(
        &r#"model_providers.caliper_chatgpt_plan.env_key="CALIPER_CHATGPT_ACCESS_TOKEN""#
    ));

    // Judge also receives ChatGPT plan provider flags + token
    let jres = harness.run_prompt("grade", &env.workdir, 10).unwrap();
    assert_eq!(jres.text, "judge ok");
    let jrec = env.recorded();
    assert_eq!(jrec["token"], "plan-access-tok");

    // Plan eligibility error -> Configuration telling user to logout chatgpt (not LoginRequired)
    env.set_mode("plan_err");
    let elig_err = harness.run(&env.ctx()).unwrap_err();
    assert!(matches!(elig_err, HarnessError::Configuration(_)));
    assert!(elig_err.to_string().contains("caliper logout chatgpt"));
    env.set_mode("ok");

    // Lapsed ChatGPT login aborts BOTH attempt and judge with LoginRequired(caliper login chatgpt)
    fs::write(
        cal_dir.join("chatgpt.json"),
        json!({
            "client_id": "cid-1",
            "access_token": "old",
            "scope": PLAN_SCOPE,
            "lapsed": "refresh_token_reused",
            "expires_at": now - 10.0,
            "lifetime": 3600.0,
        })
        .to_string(),
    )
    .unwrap();
    let lapsed_att = harness.run(&env.ctx()).unwrap_err();
    match lapsed_att {
        HarnessError::LoginRequired {
            backend, command, ..
        } => {
            assert_eq!(backend, "codex");
            assert_eq!(
                command,
                Some(vec![
                    "caliper".to_string(),
                    "login".to_string(),
                    "chatgpt".to_string()
                ])
            );
        }
        other => panic!("expected LoginRequired, got {other:?}"),
    }
    let lapsed_judge = harness.run_prompt("grade", &env.workdir, 10).unwrap_err();
    assert!(lapsed_judge.is_login_required());
}

#[test]
fn codex_planted_history_tool_time_timeout_refusals_and_judge() {
    let _lock = global_lock();
    let script = r#"
import json, sys, time
if sys.argv[1:] == ["--version"]:
    print("codex-cli 0.46.0")
    sys.exit(0)
mode = read_mode()
prompt_in = sys.stdin.read()
RECORD_FILE.write_text(json.dumps({"argv": sys.argv, "stdin": prompt_in}))
if mode == "history":
    print(json.dumps({"type": "item.completed", "item": {"id": "m1", "type": "agent_message", "text": "resumed"}}))
elif mode == "hang":
    print(json.dumps({"type": "item.started", "item": {"id": "i0", "type": "command_execution", "command": "sleep 10"}}), flush=True)
    time.sleep(10)
elif mode == "bad_model":
    sys.stderr.write('ERROR: unexpected status 400 Bad Request: {"detail":"The \'gpt-5.4-mini\' model requires a newer version of Codex. Please upgrade to the latest app or CLI and try again."}\n')
    sys.exit(1)
elif mode == "lapsed":
    sys.stderr.write("ERROR: Your access token could not be refreshed. Please log out and sign in again.\n")
    sys.exit(1)
elif mode == "judge_ok":
    out_path = pathlib.Path(sys.argv[sys.argv.index("--output-last-message") + 1])
    out_path.write_text("Verdict: OK\n", encoding="utf-8")
    sys.stderr.write("OpenAI Codex v0.164.0\n--------\nworkdir: /w\nmodel: gpt-6.1-sol\n--------\n")
elif mode == "judge_cap":
    sys.stderr.write("ERROR: You've hit your usage limit.\n")
    sys.exit(1)
"#;
    let env = FakeCodexEnv::new(script);
    let harness = get_harness("codex", None, None).unwrap();

    // 1. Planted history resume
    env.set_mode("history");
    let mut ctx = env.ctx();
    ctx.prompt = "Finish it.".to_string();
    ctx.history = Some(vec![
        PlantedTurn {
            user: Some("hi".to_string()),
            assistant: None,
            shell: Vec::new(),
        },
        PlantedTurn {
            user: None,
            assistant: Some("hello".to_string()),
            shell: vec![PlantedShellCall {
                run: "ls".to_string(),
                output: "a.py\n".to_string(),
            }],
        },
    ]);
    let res = harness.run(&ctx).unwrap();
    assert_eq!(res.final_output, "resumed");
    let rec = env.recorded();
    let argv: Vec<&str> = rec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let resume_idx = argv.iter().position(|&a| a == "resume").unwrap();
    let json_idx = argv.iter().position(|&a| a == "--json").unwrap();
    assert!(json_idx < resume_idx);
    assert_eq!(argv[resume_idx + 2], "-");
    assert_eq!(rec["stdin"], "Finish it.");

    // 2. Timeout closes hung tool
    env.set_mode("hang");
    let mut hctx = env.ctx();
    hctx.timeout = 1;
    let hres = harness.run(&hctx).unwrap();
    assert!(hres.timed_out);
    assert!(hres.tool_seconds.unwrap_or(0.0) >= 0.5);
    assert_eq!(hres.transcript[0].tool_name.as_deref(), Some("shell"));
    assert!(hres.transcript[0].duration_seconds.unwrap_or(0.0) >= 0.5);

    // 3. Unavailable model -> Configuration naming version & CODEX_CLI_PATH
    env.set_mode("bad_model");
    let m_err = harness.run(&env.ctx()).unwrap_err();
    assert!(matches!(m_err, HarnessError::Configuration(_)));
    let m_msg = m_err.to_string();
    assert!(m_msg.contains("codex-cli 0.46.0"));
    assert!(m_msg.contains("CODEX_CLI_PATH"));

    // 4. Lapsed login -> LoginRequired with [codex, "login"]
    env.set_mode("lapsed");
    let l_err = harness.run(&env.ctx()).unwrap_err();
    match l_err {
        HarnessError::LoginRequired {
            backend, command, ..
        } => {
            assert_eq!(backend, "codex");
            assert_eq!(
                command,
                Some(vec![
                    env.cli_path.to_string_lossy().into_owned(),
                    "login".to_string()
                ])
            );
        }
        other => panic!("expected LoginRequired, got {other:?}"),
    }

    // 5. Judge reads --output-last-message, extracts stderr header model, cleans up temp file
    env.set_mode("judge_ok");
    let jres = harness.run_prompt("grade this", &env.workdir, 10).unwrap();
    assert_eq!(jres.error, None);
    assert_eq!(jres.text, "Verdict: OK");
    assert_eq!(jres.resolved_model.as_deref(), Some("gpt-6.1-sol"));
    let jrec = env.recorded();
    let jargv: Vec<&str> = jrec["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let out_idx = jargv
        .iter()
        .position(|&a| a == "--output-last-message")
        .unwrap();
    assert!(!Path::new(jargv[out_idx + 1]).exists());

    // 6. Judge spending cap stops the run
    env.set_mode("judge_cap");
    let jcap = harness
        .run_prompt("grade this", &env.workdir, 10)
        .unwrap_err();
    assert!(matches!(jcap, HarnessError::SpendingCap(_)));
}
