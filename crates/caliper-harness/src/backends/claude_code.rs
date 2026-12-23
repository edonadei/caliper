//! Claude Code CLI harness backend (docs/adr/0020, 0026, 0035, 0036, 0038, 0050).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use caliper_core::{
    finite_number, finite_number_json, json_dict, json_dict_file, AttemptResult, ConfigSignal,
    ProcessResult, PromptResult, RunContext, ToolTimer,
};
use caliper_runtime::{frontmatter_name, write_private};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::base::{
    capture_output, default_model_flags, format_cli_error, isolated_env, run_cli_prompt,
    set_env_path, sum_usage, timed_stream_events, AgentReport, CliHarness, CliHarnessHooks,
    CommandSpec, HarnessBackend, HarnessError, PromptCall, StderrMode, DEFAULT_ENV_PASSTHROUGH,
};
use crate::history::{ClaudeSessionFormat, PlantedSession, SessionFormat};
use crate::mcp::{merge_user_servers, resolve_servers, SseMcp};
use crate::path_util::{home_dir, truncate_chars};

const REFRESH_MS: f64 = 5.0 * 60.0 * 1000.0;
const JS_ERRORS: &[&str] = &["TypeError:", "SyntaxError:", "ReferenceError:"];

/// Blocks claude.ai connectors/sync in isolated and judge runs (docs/adr/0026).
const NO_ACCOUNT_CONTENT: &[&str] = &[
    "--strict-mcp-config",
    "--settings",
    r#"{"syncClaudeAiSkills":false,"syncClaudeAiPlugins":false}"#,
];

static HOST_REFRESH: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn crash_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"typeerror:|syntaxerror:|referenceerror:|node\.js v|file:///opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/",
        )
        .expect("valid claude crash regex")
    })
}

fn nvm_version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^v(\d+)\.(\d+)\.(\d+)$").expect("valid nvm version regex"))
}

fn whitespace_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").expect("valid whitespace regex"))
}

/// Highest installed even-major (LTS) Node `bin` directory under `~/.nvm/versions/node`.
pub(crate) fn preferred_nvm_node_bin() -> Option<String> {
    let nvm = home_dir().join(".nvm").join("versions").join("node");
    let entries = fs::read_dir(&nvm).ok()?;
    let re = nvm_version_re();
    let mut best: Option<((u64, u64, u64), PathBuf)> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        let node = dir.join("bin").join("node");
        if !node.exists() {
            continue;
        }
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(caps) = re.captures(name) else {
            continue;
        };
        let (Ok(maj), Ok(min), Ok(pat)) = (
            caps[1].parse::<u64>(),
            caps[2].parse::<u64>(),
            caps[3].parse::<u64>(),
        ) else {
            continue;
        };
        if maj % 2 != 0 {
            continue;
        }
        let ver = (maj, min, pat);
        if best.as_ref().is_none_or(|(b, _)| ver > *b) {
            best = Some((ver, dir.join("bin")));
        }
    }
    best.map(|(_, bin)| bin.to_string_lossy().into_owned())
}

fn keychain_service_name(config_dir: Option<&str>) -> String {
    let base = "Claude Code-credentials";
    match config_dir {
        Some(dir) if !dir.is_empty() => {
            let digest = hex::encode(Sha256::digest(dir.as_bytes()));
            format!("{base}-{}", &digest[..8])
        }
        _ => base.to_string(),
    }
}

fn is_truthy_json(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn now_millis() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::metadata(&src_path)?;
        if meta.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn relative_posix(path: &Path, base: &Path) -> Option<String> {
    let rel = path.strip_prefix(base).ok()?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    Some(parts.join("/"))
}

fn load_json_object(path: &Path) -> Result<Map<String, Value>, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let val: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    val.as_object()
        .cloned()
        .ok_or_else(|| "expected JSON object".to_string())
}

fn claude_argv(
    fmt: &str,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    extra: &[String],
) -> Vec<String> {
    let mut argv = vec![
        "claude".to_string(),
        "-p".to_string(),
        "--output-format".to_string(),
        fmt.to_string(),
    ];
    argv.extend(extra.iter().cloned());
    argv.extend(default_model_flags(model, effort, "--effort"));
    argv.push("--".to_string());
    argv.push(prompt.to_string());
    argv
}

fn valid_claude_model(raw: Option<&Value>) -> Option<String> {
    let model = raw?.as_str()?.trim();
    if model.is_empty() || model == "<synthetic>" {
        None
    } else {
        Some(model.to_string())
    }
}

fn model_usage_models(obj: &Map<String, Value>) -> Vec<String> {
    let Some(usage) = obj.get("modelUsage").and_then(Value::as_object) else {
        return Vec::new();
    };
    usage
        .keys()
        .map(|k| k.trim())
        .filter(|k| !k.is_empty() && *k != "<synthetic>")
        .map(str::to_string)
        .collect()
}

fn read_claude_stream(proc: &ProcessResult) -> AgentReport {
    let mut report = AgentReport::new();
    let mut init: Option<Map<String, Value>> = None;
    let mut first_result: Option<Map<String, Value>> = None;
    let mut assistant_model: Option<String> = None;
    let mut timer = ToolTimer::new();

    for (ts, ev) in timed_stream_events(proc) {
        let ts_f = ts.and_then(finite_number);
        let etype = ev.get("type").and_then(Value::as_str).unwrap_or("");
        let is_top = ev.get("parent_tool_use_id").is_none_or(Value::is_null);

        if etype == "system" && ev.get("subtype").and_then(Value::as_str) == Some("init") {
            if init.is_none() {
                init = Some(ev);
            }
        } else if etype == "assistant" {
            if let Some(msg) = ev.get("message").and_then(Value::as_object) {
                if is_top {
                    if let Some(m) = valid_claude_model(msg.get("model")) {
                        assistant_model = Some(m);
                    }
                }
                if let Some(content) = msg.get("content").and_then(Value::as_array) {
                    for blk in content {
                        let Some(blk_obj) = blk.as_object() else {
                            continue;
                        };
                        match blk_obj.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(text) = blk_obj.get("text").and_then(Value::as_str) {
                                    report.say_part(text);
                                }
                            }
                            Some("tool_use") => {
                                let name = blk_obj
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                let input =
                                    blk_obj.get("input").and_then(Value::as_object).cloned();
                                let idx = report.tool(name, input, None, None, None);
                                let tid = blk_obj.get("id").and_then(Value::as_str).unwrap_or("");
                                timer.start(tid, ts_f, Some(idx), is_top);
                            }
                            _ => {}
                        }
                    }
                }
            }
        } else if etype == "user" || etype == "tool_result" {
            let blocks: Vec<&Map<String, Value>> = if etype == "tool_result" {
                vec![&ev]
            } else {
                ev.get("message")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_object).collect())
                    .unwrap_or_default()
            };
            for blk in blocks {
                if blk.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let out: Option<String> = match blk.get("content") {
                    Some(Value::Array(parts)) => {
                        let joined: Vec<&str> = parts
                            .iter()
                            .filter_map(|p| {
                                let obj = p.as_object()?;
                                Some(obj.get("text").and_then(Value::as_str).unwrap_or(""))
                            })
                            .collect();
                        Some(joined.join(" "))
                    }
                    Some(Value::String(s)) => Some(s.clone()),
                    _ => None,
                };
                report.tool_result(out.as_deref(), None);
                if let Some(tid) = blk.get("tool_use_id").and_then(Value::as_str) {
                    if let Some((Some(idx), dur)) = timer.finish(tid, ts_f) {
                        report.transcript[idx].duration_seconds = Some(dur);
                    }
                }
            }
        } else if etype == "result" {
            let res_str = ev.get("result").and_then(Value::as_str).unwrap_or("");
            report.final_output = res_str.to_string();
            let is_err = ev.get("is_error").is_some_and(is_truthy_json);
            let status = ev
                .get("api_error_status")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok());
            let code = if is_err { status } else { None };
            report.api_error_status = code;
            if is_err {
                let mut msg = res_str.trim().to_string();
                if let Some(c) = code {
                    msg = format!("API error {c}: {msg}").trim().to_string();
                }
                if !msg.is_empty() {
                    report.cli_errors.push(msg);
                }
            }
            if first_result.is_none() {
                first_result = Some(ev);
            }
        }
    }

    if proc.timed_out {
        if let Some(end) = proc.end_monotonic.and_then(finite_number) {
            for (turn_idx, dur) in timer.close_pending(end) {
                if let Some(idx) = turn_idx {
                    report.transcript[idx].duration_seconds = Some(dur);
                }
            }
        }
    }

    let ok = !report.transcript.is_empty()
        || first_result
            .as_ref()
            .is_some_and(|r| !r.get("is_error").is_some_and(is_truthy_json));
    report.set_tool_seconds(timer.finalize(proc.stdout_lines.is_some(), ok));

    if let Some(u) = first_result
        .as_ref()
        .and_then(|r| r.get("usage"))
        .and_then(Value::as_object)
    {
        report.usage = sum_usage(
            std::slice::from_ref(u),
            "input_tokens",
            &["output_tokens"],
            (
                Some("cache_read_input_tokens"),
                Some("cache_creation_input_tokens"),
            ),
            None,
            false,
        );
    }

    let result_is_error = first_result
        .as_ref()
        .is_some_and(|r| r.get("is_error").is_some_and(is_truthy_json));
    let usage_models = first_result
        .as_ref()
        .map(model_usage_models)
        .unwrap_or_default();
    let init_model = if result_is_error {
        None
    } else {
        init.as_ref()
            .and_then(|ev| valid_claude_model(ev.get("model")))
    };
    // Prefer top-level assistant model, then single-key modelUsage, then init.model.
    report.resolved_model = assistant_model
        .or_else(|| (usage_models.len() == 1).then(|| usage_models[0].clone()))
        .or(init_model)
        .or_else(|| usage_models.into_iter().next());

    if let Some(init_ev) = init {
        if let Some(srvs) = init_ev.get("mcp_servers").and_then(Value::as_array) {
            let names: Vec<String> = srvs
                .iter()
                .filter_map(|s| {
                    let obj = s.as_object()?;
                    let name = obj.get("name")?.as_str()?;
                    if obj.get("status").and_then(Value::as_str) == Some("disabled") {
                        return None;
                    }
                    Some(name.to_string())
                })
                .collect();
            report.mcp_servers = Some(names);
        }
        if let Some(skills) = init_ev.get("skills").and_then(Value::as_array) {
            report.exposed_skills = Some(
                skills
                    .iter()
                    .filter_map(|s| s.as_str().map(str::to_string))
                    .collect(),
            );
        }
    }

    report
}

struct ClaudeCodeHooks {
    model: Option<String>,
    effort: Option<String>,
    host_refresh_tried: AtomicBool,
}

impl ClaudeCodeHooks {
    fn new(model: Option<&str>, effort: Option<&str>) -> Self {
        Self {
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            host_refresh_tried: AtomicBool::new(false),
        }
    }

    fn credentials_file(&self, ctx: &RunContext) -> PathBuf {
        self.attempt_config_home(ctx).join(".credentials.json")
    }

    fn seed_credentials_from_keychain(&self, dst: &Path) -> bool {
        let cfg_dir = self
            .config_home_env()
            .and_then(|var| std::env::var(var).ok());
        let service = keychain_service_name(cfg_dir.as_deref());
        let cmd = vec![
            "security".to_string(),
            "find-generic-password".to_string(),
            "-s".to_string(),
            service,
            "-w".to_string(),
        ];
        if let Some(out) = capture_output(&cmd, 5) {
            if write_private(dst, &out).is_ok() {
                return true;
            }
        }
        false
    }

    fn drop_shadowed_user_servers(&self, ctx: &RunContext) {
        let path = Path::new(&ctx.isolated_home).join(".claude.json");
        let Some(mut cfg) = json_dict_file(&path) else {
            return;
        };
        let Some(srvs_val) = cfg.get("mcpServers") else {
            return;
        };
        if !srvs_val.is_object() {
            return;
        }
        let empty = Map::new();
        let kept = merge_user_servers(Some(srvs_val), &empty, ctx);
        if Value::Object(kept.clone()) != *srvs_val {
            cfg.insert("mcpServers".to_string(), Value::Object(kept));
            if let Ok(rendered) = serde_json::to_string_pretty(&Value::Object(cfg)) {
                let _ = fs::write(&path, rendered);
            }
        }
    }
}

impl CliHarnessHooks for ClaudeCodeHooks {
    fn name(&self) -> &str {
        "claude-code"
    }

    fn config_home(&self) -> &str {
        ".claude"
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    fn supports_mcp(&self) -> bool {
        true
    }

    fn speaks_modern_mcp(&self) -> bool {
        true
    }

    fn sse_mcp(&self) -> SseMcp {
        SseMcp::ByType
    }

    fn signs_in_to_mcp(&self, _ctx: &RunContext) -> bool {
        true
    }

    fn salvages_raw_stdout(&self) -> bool {
        false
    }

    fn user_rules(&self) -> &[&str] {
        &["CLAUDE.md"]
    }

    fn user_settings_files(&self) -> &[&str] {
        &["settings.json"]
    }

    // Direct children only; skips ~/.claude/skills/synced/ cache (matches claude).
    fn recursive_user_skills(&self) -> bool {
        false
    }

    fn skill_name_from_dir(&self) -> bool {
        true
    }

    fn effort_setting(&self) -> Option<(&str, &str)> {
        Some(("settings.json", "effortLevel"))
    }

    fn stderr_mode(&self) -> StderrMode {
        StderrMode::NonZeroEmpty
    }

    fn synced_skill_prefix(&self) -> Option<&str> {
        Some("anthropic-skills:")
    }

    fn cli_name(&self) -> Option<&str> {
        Some("claude")
    }

    fn login_args(&self) -> &[&str] {
        &["auth", "login"]
    }

    fn activation_tool_names(&self) -> HashSet<String> {
        HashSet::from(["Skill".to_string()])
    }

    fn env_passthrough(&self) -> Vec<&str> {
        let mut vars = DEFAULT_ENV_PASSTHROUGH.to_vec();
        vars.push("CLAUDE_CODE_OAUTH_TOKEN");
        vars
    }

    fn config_home_env(&self) -> Option<&str> {
        Some("CLAUDE_CONFIG_DIR")
    }

    fn exports_config_home(&self) -> bool {
        false
    }

    fn session_format(&self) -> Option<Box<dyn SessionFormat>> {
        Some(Box::new(ClaudeSessionFormat))
    }

    fn config_signals(&self) -> Vec<ConfigSignal> {
        vec![
            ConfigSignal::regex(
                r"not logged in|please run /login|failed to authenticate|oauth session expired|invalid api key|api error 401",
                "Claude Code is not logged in for the evaluation harness.\n\n\
                 caliper runs Claude Code in an isolated HOME so each attempt has no \
                 session history. The Claude CLI returned:\n  {text}\n\n\
                 Run `{login}` and retry the eval. If `claude -p 'Reply OK'` works in \
                 your normal shell but caliper still fails, the harness is not finding \
                 or copying the credential store that your Claude Code install uses.",
                true,
            ),
            ConfigSignal::regex(
                r"does not have access to claude code|disabled claude subscription access|use an anthropic api key instead",
                "Claude Code cannot run with the current account or organization \
                 configuration.\n\nThe Claude CLI returned:\n  {text}\n\n\
                 Your organization may have disabled Claude subscription access for \
                 Claude Code, or this account may not have Claude Code access. Use an \
                 Anthropic API key for eval runs, or ask your admin to enable Claude \
                 Code access for the account, then rerun caliper.",
                false,
            ),
        ]
    }

    fn seed_files(&self, ctx: &RunContext) -> Vec<PathBuf> {
        let mut files = vec![
            Path::new(&ctx.isolated_home).join(".claude.json"),
            self.credentials_file(ctx),
        ];
        if ctx.user_customizations {
            files.push(self.attempt_config_home(ctx).join("settings.json"));
        }
        files
    }

    fn user_path(&self, isolated: &Path, ctx: &RunContext) -> PathBuf {
        if let Some(selected) = self.selected_config_home() {
            if isolated == Path::new(&ctx.isolated_home).join(".claude.json") {
                return selected.join(".claude.json");
            }
        }
        let home = self.attempt_config_home(ctx);
        if let Ok(rel) = isolated.strip_prefix(&home) {
            return self.user_config_home().join(rel);
        }
        if let Ok(rel) = isolated.strip_prefix(Path::new(&ctx.isolated_home)) {
            return home_dir().join(rel);
        }
        isolated.to_path_buf()
    }

    fn stage_plugins(
        &self,
        ctx: &RunContext,
    ) -> Result<(Vec<String>, IndexMap<String, String>), HarnessError> {
        let target = self.attempt_config_home(ctx);
        let registry = self
            .user_config_home()
            .join("plugins")
            .join("installed_plugins.json");
        if !registry.is_file() {
            return Ok((Vec::new(), IndexMap::new()));
        }

        let mut current = registry.clone();
        let mut selected: Map<String, Value> = Map::new();
        let mut skills: IndexMap<String, String> = IndexMap::new();

        let stage_err = |cur: &Path, exc: String| -> HarnessError {
            let kind = if cur == registry {
                "user plugins"
            } else {
                "plugin metadata"
            };
            HarnessError::Configuration(format!(
                "Cannot stage Claude Code {kind} from {}: {exc}",
                cur.display()
            ))
        };

        let data = load_json_object(&registry).map_err(|e| stage_err(&current, e))?;
        let cfg_path = target.join("settings.json");
        let enabled: Map<String, Value> = if cfg_path.exists() {
            let cfg = load_json_object(&cfg_path).map_err(|e| stage_err(&current, e))?;
            match cfg.get("enabledPlugins") {
                None => Map::new(),
                Some(Value::Object(m)) => m.clone(),
                Some(_) => {
                    return Err(stage_err(
                        &current,
                        "enabledPlugins must be an object".to_string(),
                    ));
                }
            }
        } else {
            Map::new()
        };

        let plugins_map = data
            .get("plugins")
            .and_then(Value::as_object)
            .ok_or_else(|| stage_err(&current, "missing 'plugins' mapping".to_string()))?;

        for (pid, entries_val) in plugins_map {
            if enabled.get(pid) != Some(&Value::Bool(true)) {
                continue;
            }
            let entries = entries_val
                .as_array()
                .ok_or_else(|| stage_err(&current, "plugin entries must be a list".to_string()))?;

            for entry_val in entries {
                let entry = entry_val.as_object().ok_or_else(|| {
                    stage_err(&current, "plugin entry must be an object".to_string())
                })?;
                if entry.get("scope").and_then(Value::as_str) != Some("user") {
                    continue;
                }
                let install_path = entry
                    .get("installPath")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        stage_err(&current, "missing 'installPath' string".to_string())
                    })?;
                let src = PathBuf::from(install_path);
                if !src.exists() {
                    continue;
                }
                let src_name = src.file_name().ok_or_else(|| {
                    stage_err(&current, format!("invalid installPath '{}'", src.display()))
                })?;
                let dest = target
                    .join("plugins")
                    .join("cache")
                    .join(selected.len().to_string())
                    .join(src_name);
                copy_dir_recursive(&src, &dest).map_err(|e| stage_err(&current, e.to_string()))?;

                let mut rewritten = entry.clone();
                rewritten.insert(
                    "installPath".to_string(),
                    Value::String(dest.to_string_lossy().into_owned()),
                );
                selected.insert(pid.clone(), Value::Array(vec![Value::Object(rewritten)]));

                current = dest.join(".claude-plugin").join("plugin.json");
                let meta = if current.exists() {
                    load_json_object(&current).map_err(|e| stage_err(&current, e))?
                } else {
                    Map::new()
                };

                let ns = match meta.get("name") {
                    None => pid
                        .split_once('@')
                        .map(|(head, _)| head)
                        .unwrap_or(pid)
                        .to_string(),
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    Some(_) => {
                        return Err(stage_err(
                            &current,
                            "invalid plugin name or skills field".to_string(),
                        ));
                    }
                };

                let extra: Vec<String> = match meta.get("skills") {
                    None => Vec::new(),
                    Some(Value::String(s)) => vec![s.clone()],
                    Some(Value::Array(items)) => {
                        let mut paths = Vec::with_capacity(items.len());
                        for item in items {
                            match item.as_str() {
                                Some(s) => paths.push(s.to_string()),
                                None => {
                                    return Err(stage_err(
                                        &current,
                                        "plugin skills must be paths".to_string(),
                                    ));
                                }
                            }
                        }
                        paths
                    }
                    Some(_) => {
                        return Err(stage_err(
                            &current,
                            "invalid plugin name or skills field".to_string(),
                        ));
                    }
                };

                let mut rels = vec![".".to_string(), "skills".to_string()];
                rels.extend(extra);
                for rel in rels {
                    let folder = dest.join(&rel);
                    let direct = folder.join("SKILL.md");
                    let found: Vec<PathBuf> = if direct.is_file() {
                        vec![direct]
                    } else if rel == "." {
                        Vec::new()
                    } else {
                        let mut matches = Vec::new();
                        if let Ok(children) = fs::read_dir(&folder) {
                            for child in children.flatten() {
                                let candidate = child.path().join("SKILL.md");
                                if candidate.is_file() {
                                    matches.push(candidate);
                                }
                            }
                        }
                        matches.sort();
                        matches
                    };

                    for skill in found {
                        current = skill.clone();
                        let text = fs::read_to_string(&skill)
                            .map_err(|e| stage_err(&current, e.to_string()))?;
                        let fallback = skill
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or("")
                            .to_string();
                        let name = frontmatter_name(&text)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(fallback);
                        let pfx = format!("{ns}:");
                        let cmd = if name.starts_with(&pfx) {
                            name
                        } else {
                            format!("{pfx}{name}")
                        };
                        let stored = relative_posix(&skill, &target)
                            .unwrap_or_else(|| skill.to_string_lossy().into_owned());
                        skills.insert(cmd, stored);
                    }
                }

                current = registry.clone();
                break;
            }
        }

        let out = target.join("plugins").join("installed_plugins.json");
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).map_err(|e| stage_err(&current, e.to_string()))?;
        }
        let mut out_data = data;
        let plugin_names: Vec<String> =
            selected.keys().map(|pid| format!("plugin:{pid}")).collect();
        out_data.insert("plugins".to_string(), Value::Object(selected));
        let rendered = serde_json::to_string(&Value::Object(out_data))
            .map_err(|e| stage_err(&current, e.to_string()))?;
        fs::write(&out, rendered).map_err(|e| stage_err(&current, e.to_string()))?;

        Ok((plugin_names, skills))
    }

    fn prepare(&self, ctx: &RunContext) -> Result<(), HarnessError> {
        let creds = self.credentials_file(ctx);

        let oauth = || -> Option<(Map<String, Value>, Map<String, Value>)> {
            let data = json_dict_file(&creds)?;
            let o = data.get("claudeAiOauth")?.as_object()?.clone();
            Some((data, o))
        };

        let reseed = || {
            if cfg!(target_os = "macos") && self.seed_credentials_from_keychain(&creds) {
                return;
            }
            let src = self.user_path(&creds, ctx);
            if src.exists() {
                if let Some(parent) = creds.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::copy(&src, &creds);
            }
        };

        let expiring = || -> bool {
            let Some((_, o)) = oauth() else {
                return false;
            };
            let Some(exp) = o.get("expiresAt").and_then(finite_number_json) else {
                return false;
            };
            exp < now_millis() + REFRESH_MS
        };

        if cfg!(target_os = "macos") {
            self.seed_credentials_from_keychain(&creds);
        }

        if expiring() && !self.host_refresh_tried.load(Ordering::Acquire) {
            let _guard = HOST_REFRESH.lock().unwrap_or_else(|e| e.into_inner());
            reseed();
            if expiring() && !self.host_refresh_tried.load(Ordering::Acquire) {
                self.host_refresh_tried.store(true, Ordering::Release);
                let _ = run_cli_prompt(
                    self,
                    "Reply OK",
                    ctx.model.as_deref(),
                    Path::new(&ctx.workdir),
                    60,
                )?;
                reseed();
            }
        }

        if let Some((mut data, mut o)) = oauth() {
            if o.remove("refreshToken").is_some() {
                data.insert("claudeAiOauth".to_string(), Value::Object(o));
                if let Ok(rendered) = serde_json::to_string(&Value::Object(data)) {
                    let _ = write_private(&creds, &rendered);
                }
            }
        }

        if ctx.user_customizations && !ctx.spec_mcp_names.is_empty() {
            self.drop_shadowed_user_servers(ctx);
        }

        Ok(())
    }

    fn command(
        &self,
        ctx: &RunContext,
        planted: Option<&PlantedSession>,
    ) -> Result<CommandSpec, HarnessError> {
        let resolved = resolve_servers(ctx.mcp_servers.as_ref())?;
        let mut servers = Map::new();
        for (name, srv) in resolved {
            let mut entry = srv.entry();
            if srv.is_remote {
                entry.insert("type".to_string(), Value::String(srv.transport));
            }
            servers.insert(name, Value::Object(entry));
        }

        let mcp_file = Path::new(&ctx.isolated_home).join(".caliper-mcp.json");
        let payload = serde_json::to_string(&json!({"mcpServers": servers}))
            .map_err(|e| HarnessError::config(format!("failed to serialize MCP config: {e}")))?;
        write_private(&mcp_file, &payload).map_err(|e| {
            HarnessError::config(format!(
                "failed to write MCP config at {}: {e}",
                mcp_file.display()
            ))
        })?;

        let mut extra = vec![
            "--verbose".to_string(),
            "--dangerously-skip-permissions".to_string(),
            "--mcp-config".to_string(),
            mcp_file.to_string_lossy().into_owned(),
        ];
        if !ctx.user_customizations {
            extra.extend(NO_ACCOUNT_CONTENT.iter().map(|s| (*s).to_string()));
        }
        if let Some(p) = planted {
            extra.push("--resume".to_string());
            extra.push(p.id.clone());
        }

        let argv = claude_argv(
            "stream-json",
            &ctx.prompt,
            ctx.model.as_deref(),
            self.effort.as_deref(),
            &extra,
        );
        Ok(CommandSpec::new(argv).with_cleanup(move || {
            let _ = fs::remove_file(&mcp_file);
        }))
    }

    fn environment(&self, ctx: &RunContext) -> Result<BTreeMap<String, String>, HarnessError> {
        let mut env = isolated_env(self, ctx, None);
        if !self.credentials_file(ctx).exists() {
            for key in ["ANTHROPIC_API_KEY", "OPENAI_API_KEY"] {
                if let Ok(val) = std::env::var(key) {
                    env.insert(key.to_string(), val);
                }
            }
        }
        Ok(env)
    }

    fn path_prefixes(&self) -> Vec<String> {
        let mut prefixes = Vec::new();
        if let Some(nvm) = preferred_nvm_node_bin() {
            prefixes.push(nvm);
        }
        #[cfg(target_os = "macos")]
        {
            for dir in ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"] {
                if Path::new(dir).is_dir() {
                    prefixes.push(dir.to_string());
                }
            }
        }
        prefixes
    }

    fn spawn_path(&self, prompt: bool) -> Option<String> {
        if prompt {
            return self.prompt_environment().ok().and_then(|e| {
                if cfg!(windows) {
                    e.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
                        .map(|(_, v)| v.clone())
                } else {
                    e.get("PATH").cloned()
                }
            });
        }
        let sep = if cfg!(windows) { ";" } else { ":" };
        let mut parts = self.path_prefixes();
        parts.push(std::env::var("PATH").unwrap_or_default());
        Some(parts.join(sep))
    }

    fn prompt_environment(&self) -> Result<BTreeMap<String, String>, HarnessError> {
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        if let Some(nvm) = preferred_nvm_node_bin() {
            let sep = if cfg!(windows) { ";" } else { ":" };
            let existing = std::env::var("PATH").unwrap_or_default();
            set_env_path(&mut env, format!("{nvm}{sep}{existing}"));
        }
        Ok(env)
    }

    fn prompt_command(
        &self,
        prompt: &str,
        model: Option<&str>,
    ) -> Result<PromptCall, HarnessError> {
        let extra: Vec<String> = NO_ACCOUNT_CONTENT
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let argv = claude_argv("json", prompt, model, self.effort.as_deref(), &extra);
        Ok(PromptCall::new(argv))
    }

    fn read(&self, proc: &ProcessResult, _ctx: &RunContext) -> AgentReport {
        read_claude_stream(proc)
    }

    fn read_prompt(&self, proc: &ProcessResult) -> AgentReport {
        let mut report = read_claude_stream(proc);
        if report.answer().is_empty() && proc.returncode == 0 {
            report.final_output = proc.stdout.trim().to_string();
        }
        if report.resolved_model.is_none() {
            if let Some(env) = json_dict(proc.stdout.trim()) {
                report.resolved_model = model_usage_models(&env).into_iter().next();
            }
        }
        report
    }

    fn diagnose(
        &self,
        proc: &ProcessResult,
        report: &AgentReport,
        cli_text: &str,
    ) -> Option<String> {
        if report.api_error_status == Some(404) {
            let part = match self.model.as_deref() {
                Some(m) if !m.is_empty() => format!(" '{m}'"),
                _ => String::new(),
            };
            let head = format!("Claude Code cannot run the requested model{part}.");
            let hint = "Pass `--model claude-code:<model>` with a model this account can use, \
                        or `--model claude-code` for the CLI default, then retry the eval.";
            let said = report
                .cli_errors
                .first()
                .map(String::as_str)
                .unwrap_or(cli_text);
            return Some(format_cli_error(&head, said, hint));
        }
        if proc.returncode == 0 {
            return None;
        }
        let low = cli_text.to_lowercase();
        if low.contains("claude-code/cli.js") && crash_re().is_match(&low) {
            let lines: Vec<&str> = cli_text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            let err = lines
                .iter()
                .copied()
                .find(|ln| JS_ERRORS.iter().any(|p| ln.starts_with(p)));
            let node = lines.iter().copied().find(|ln| ln.starts_with("Node.js "));
            let stack: Vec<&str> = lines
                .iter()
                .copied()
                .filter(|ln| ln.contains("claude-code/cli.js:"))
                .collect();

            let mut picks: Vec<&str> = Vec::new();
            let mut seen: HashSet<&str> = HashSet::new();
            let candidates = [stack.first().copied(), err, node]
                .into_iter()
                .chain(stack.iter().skip(1).take(3).copied().map(Some));
            for cand in candidates.flatten() {
                if seen.insert(cand) {
                    picks.push(cand);
                    if picks.len() == 6 {
                        break;
                    }
                }
            }

            let summary = if !picks.is_empty() {
                picks.join("\n  ")
            } else {
                let collapsed = whitespace_re().replace_all(cli_text, " ");
                truncate_chars(collapsed.trim(), 500).to_string()
            };
            let head = "Claude Code exited before the eval attempt could run because the \
                        Claude CLI crashed during startup.";
            let hint = "Fix the local Claude Code CLI or Node.js runtime, then rerun caliper. \
                        You can confirm the same failure outside caliper with \
                        `claude --version` or `claude -p 'Reply OK'`.";
            return Some(format_cli_error(head, &summary, hint));
        }
        if low.contains("api key") && low.contains("anthropic") {
            return Some(format!(
                "Claude Code exited before the eval attempt could run because it could \
                 not resolve Anthropic authentication.\n\nThe Claude CLI returned:\n  \
                 {cli_text}\n\nSet `ANTHROPIC_API_KEY` or complete Claude Code login, \
                 then rerun caliper."
            ));
        }
        None
    }
}

/// Claude Code CLI harness backend exposed through `get_harness`.
pub struct ClaudeCodeHarness(CliHarness<ClaudeCodeHooks>);

impl ClaudeCodeHarness {
    pub fn new(model: Option<&str>, effort: Option<&str>) -> Self {
        Self(CliHarness::new(ClaudeCodeHooks::new(model, effort)))
    }
}

impl HarnessBackend for ClaudeCodeHarness {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn model(&self) -> Option<&str> {
        self.0.model()
    }

    fn effort(&self) -> Option<&str> {
        self.0.effort()
    }

    fn supports_mcp(&self) -> bool {
        self.0.supports_mcp()
    }

    fn speaks_modern_mcp(&self) -> bool {
        self.0.speaks_modern_mcp()
    }

    fn mcp_unsupported_hint(&self) -> Option<&str> {
        self.0.mcp_unsupported_hint()
    }

    fn supports_history(&self) -> bool {
        self.0.supports_history()
    }

    fn history_unsupported_hint(&self) -> Option<&str> {
        self.0.history_unsupported_hint()
    }

    fn activation_tool_names(&self) -> HashSet<String> {
        self.0.activation_tool_names()
    }

    fn login_command(&self) -> Option<Vec<String>> {
        self.0.login_command()
    }

    fn cli_version(&self, prompt: bool) -> Option<String> {
        self.0.cli_version(prompt)
    }

    fn prompt_cli_missing(&self) -> bool {
        self.0.prompt_cli_missing()
    }

    fn run(&self, ctx: &RunContext) -> Result<AttemptResult, HarnessError> {
        self.0.run(ctx)
    }

    fn run_prompt(
        &self,
        prompt: &str,
        cwd: &Path,
        timeout: u64,
    ) -> Result<PromptResult, HarnessError> {
        self.0.run_prompt(prompt, cwd, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timed_proc(entries: &[(f64, Value)], timed_out: bool, end: Option<f64>) -> ProcessResult {
        let lines: Vec<(f64, String)> = entries
            .iter()
            .map(|(t, v)| (*t, serde_json::to_string(v).unwrap()))
            .collect();
        let stdout = lines
            .iter()
            .map(|(_, s)| s.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        ProcessResult {
            stdout,
            stderr: String::new(),
            returncode: if timed_out { 124 } else { 0 },
            timed_out,
            cancelled: false,
            stdout_lines: Some(lines),
            end_monotonic: end,
        }
    }

    fn c_use(tid: &str, name: &str, parent: Option<&str>) -> Value {
        json!({
            "type": "assistant",
            "parent_tool_use_id": parent,
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": tid,
                    "name": name,
                    "input": {"cmd": "ok"}
                }]
            }
        })
    }

    fn c_res(tid: &str, text: &str, parent: Option<&str>) -> Value {
        json!({
            "type": "user",
            "parent_tool_use_id": parent,
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": tid,
                    "content": text
                }]
            }
        })
    }

    #[test]
    fn keychain_service_hashes_config_dir() {
        assert_eq!(keychain_service_name(None), "Claude Code-credentials");
        assert_eq!(keychain_service_name(Some("")), "Claude Code-credentials");
        assert_eq!(
            keychain_service_name(Some("/Users/op/.claude-work")),
            "Claude Code-credentials-a749a638"
        );
    }

    #[test]
    fn stream_tool_time_parallel_subagent_timeout_and_edge_cases() {
        // Parallel overlap union: [10, 14] U [11, 15.5] = 5.5
        let par = read_claude_stream(&timed_proc(
            &[
                (10.0, c_use("t1", "Bash", None)),
                (11.0, c_use("t2", "Read", None)),
                (14.0, c_res("t1", "a", None)),
                (15.5, c_res("t2", "b", None)),
                (16.0, json!({"type": "result", "result": "done"})),
            ],
            false,
            Some(16.0),
        ));
        let durs: Vec<Option<f64>> = par
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .map(|t| t.duration_seconds)
            .collect();
        assert_eq!(durs, vec![Some(4.0), Some(4.5)]);
        assert_eq!(par.tool_seconds, Some(5.5));

        // Subagent calls get individual duration, excluded from top-level union
        let sub = read_claude_stream(&timed_proc(
            &[
                (10.0, c_use("t_ag", "Agent", None)),
                (12.0, c_use("t_sub", "Bash", Some("t_ag"))),
                (15.0, c_res("t_sub", "sub ok", Some("t_ag"))),
                (20.0, c_res("t_ag", "agent done", None)),
            ],
            false,
            Some(21.0),
        ));
        let sub_durs: Vec<Option<f64>> = sub
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .map(|t| t.duration_seconds)
            .collect();
        assert_eq!(sub_durs, vec![Some(10.0), Some(3.0)]);
        assert_eq!(sub.tool_seconds, Some(10.0));

        // Timeout closes hung top-level + nested calls at end_monotonic
        let hung = read_claude_stream(&timed_proc(
            &[
                (10.0, c_use("t1", "Bash", None)),
                (12.0, c_res("t1", "done", None)),
                (14.0, c_use("t2", "Bash", None)),
                (15.0, c_use("t_sub", "Read", Some("t2"))),
            ],
            true,
            Some(22.0),
        ));
        let hung_durs: Vec<Option<f64>> = hung
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .map(|t| t.duration_seconds)
            .collect();
        assert_eq!(hung_durs, vec![Some(2.0), Some(8.0), Some(7.0)]);
        assert_eq!(hung.tool_seconds, Some(10.0));

        // Duplicate start id keeps first timestamp; non-finite timestamp stays None
        let dup = read_claude_stream(&timed_proc(
            &[
                (10.0, c_use("t1", "Bash", None)),
                (12.0, c_use("t1", "Bash", None)),
                (14.5, c_res("t1", "ok", None)),
                (f64::NAN, c_use("t_bad", "Read", None)),
                (16.0, c_res("t_bad", "ok", None)),
            ],
            false,
            Some(17.0),
        ));
        let dup_durs: Vec<Option<f64>> = dup
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .map(|t| t.duration_seconds)
            .collect();
        assert_eq!(dup_durs, vec![Some(4.5), None, None]);
        assert_eq!(dup.tool_seconds, Some(4.5));
    }

    #[test]
    fn stream_zero_tool_untimed_and_error_result() {
        let zero = read_claude_stream(&timed_proc(
            &[(1.0, json!({"type": "result", "result": "ok"}))],
            false,
            Some(2.0),
        ));
        assert_eq!(zero.tool_seconds, Some(0.0));

        let err = read_claude_stream(&timed_proc(
            &[(
                1.0,
                json!({"type": "result", "is_error": true, "api_error_status": 500, "result": "err"}),
            )],
            false,
            Some(2.0),
        ));
        assert_eq!(err.tool_seconds, None);
        assert_eq!(err.api_error_status, Some(500));
        assert_eq!(err.cli_errors, vec!["API error 500: err"]);

        // Untimed ProcessResult (stdout_lines = None) leaves tool_seconds None
        let raw = format!(
            "{}\n{}",
            serde_json::to_string(&c_use("t1", "Bash", None)).unwrap(),
            serde_json::to_string(&c_res("t1", "ok", None)).unwrap(),
        );
        let untimed = read_claude_stream(&ProcessResult {
            stdout: raw,
            stderr: String::new(),
            returncode: 0,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        });
        assert_eq!(untimed.tool_seconds, None);
        assert_eq!(untimed.transcript[0].duration_seconds, None);
    }
}
