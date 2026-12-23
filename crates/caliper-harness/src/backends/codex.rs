//! Codex CLI harness backend (docs/adr/0011, 0012, 0020, 0026, 0028, 0036, 0039, 0050).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use caliper_core::{
    finite_number, json_dict, json_dict_file, mcp_tool_name, merge_intervals, valid_seconds,
    AttemptResult, ConfigSignal, ConversationTurn, ProcessResult, PromptResult, RunContext,
    AUTH_MARKERS,
};
use caliper_runtime::chatgpt::{
    chatgpt_account, ChatGPTAccount, ChatGPTAuthError, LOGIN_COMMAND, RESOURCE,
};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};
use walkdir::WalkDir;

use crate::base::{
    default_login_command, default_prompt_environment, format_cli_error, isolated_env, resolve_cli,
    stream_events, sum_usage, timed_stream_events, AgentReport, CliHarness, CliHarnessHooks,
    CommandSpec, HarnessBackend, HarnessError, PromptCall,
};
use crate::cli_config::{CliConfig, Codec};
use crate::history::{CodexRolloutFormat, PlantedSession, SessionFormat};
use crate::mcp::SseMcp;
use crate::path_util::truncate_chars;
use crate::user_layer::copy_user_tree;

const CODEX_APP_CLI: &str = "/Applications/Codex.app/Contents/Resources/codex";

/// Disables hosted apps/plugins in isolated and judge runs (docs/adr/0026).
const NO_ACCOUNT_CONNECTORS: &[&str] =
    &["-c", "features.apps=false", "-c", "features.plugins=false"];

/// Caliper-owned ChatGPT plan provider (docs/adr/0039).
const PLAN_TOKEN_ENV: &str = "CALIPER_CHATGPT_ACCESS_TOKEN";
const PLAN_TOKEN_SLACK: i64 = 60;
const PROMPT_TOKEN_LASTING: i64 = 120;
const CODEX_APPS_SERVER: &str = "codex_apps";

const CONN_KEYS: &[&str] = &[
    "model_provider",
    "model_providers",
    "cli_auth_credentials_store",
    "forced_login_method",
    "forced_chatgpt_workspace_id",
    "chatgpt_base_url",
    "openai_base_url",
];

const MODEL_DETAILS: &[&str] = &[
    "requires a newer version of Codex",
    "model is not supported",
    "model is not available",
];

const NON_TOOL_STDOUT_TYPES: &[&str] = &[
    "agent_message",
    "user_message",
    "reasoning",
    "todo_list",
    "error",
    "hook_prompt",
];

fn model_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"requires a newer version of codex|model is not (?:supported|available)|please upgrade to the latest app or cli",
        )
        .expect("valid codex model regex")
    })
}

fn chatgpt_plan_provider() -> Vec<String> {
    let p = "model_providers.caliper_chatgpt_plan";
    let opts = [
        r#"model_provider="caliper_chatgpt_plan""#.to_string(),
        format!(r#"{p}.name="ChatGPT plan""#),
        format!(r#"{p}.base_url="{RESOURCE}""#),
        format!(r#"{p}.env_key="{PLAN_TOKEN_ENV}""#),
        format!(r#"{p}.wire_api="responses""#),
        format!("{p}.requires_openai_auth=false"),
        format!("{p}.supports_websockets=false"),
    ];
    let mut out = Vec::with_capacity(opts.len() * 2);
    for opt in opts {
        out.push("-c".to_string());
        out.push(opt);
    }
    out
}

/// Codex `config.toml` rewrite spec: remote headers become `http_headers`, top-level `model` dropped.
fn codex_config() -> CliConfig {
    CliConfig::new("config.toml", Codec::Toml, CONN_KEYS.iter().copied())
        .with_servers_key("mcp_servers")
        .with_dropped_keys(["model"])
        .with_entry(|srv| {
            let mut out = Map::new();
            for (k, v) in srv.entry() {
                let key = if k == "headers" {
                    "http_headers".to_string()
                } else {
                    k
                };
                out.insert(key, v);
            }
            out
        })
}

fn chatgpt_err_to_harness(err: ChatGPTAuthError) -> HarnessError {
    match err {
        ChatGPTAuthError::ConfigError(msg) => HarnessError::Configuration(msg),
        ChatGPTAuthError::LoginRequired {
            message,
            backend,
            command,
        } => HarnessError::LoginRequired {
            message,
            backend,
            command: Some(command),
        },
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

fn json_scalar_str(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn connector_overrides(ctx: &RunContext) -> Vec<&'static str> {
    if !ctx.user_customizations {
        return NO_ACCOUNT_CONNECTORS.to_vec();
    }
    if ctx.spec_mcp_names.contains(CODEX_APPS_SERVER) {
        return vec!["-c", "features.apps=false"];
    }
    Vec::new()
}

fn configured_servers(codex_home: &Path) -> Option<Vec<String>> {
    let cfg_spec = codex_config();
    let mut names = cfg_spec.servers(codex_home);
    let features = cfg_spec
        .read(codex_home)
        .ok()
        .and_then(|c| c.get("features").and_then(Value::as_object).cloned())
        .unwrap_or_default();
    if let Some(auth) = json_dict_file(&codex_home.join("auth.json")) {
        if auth.get("tokens").is_some_and(is_truthy_json) {
            if features.get("plugins") != Some(&Value::Bool(false)) {
                return None;
            }
            if features.get("apps") != Some(&Value::Bool(false)) {
                names.insert(CODEX_APPS_SERVER.to_string());
            }
        }
    }
    Some(names.into_iter().collect())
}

fn extract_codex_error(output: &str) -> Option<String> {
    for raw in output.lines().rev() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let is_err = line.starts_with("ERROR:");
        let text = if is_err {
            line.strip_prefix("ERROR:").unwrap_or(line).trim()
        } else {
            line
        };
        if let Some(payload) = json_dict(text) {
            if let Some(msg) = payload
                .get("error")
                .and_then(Value::as_object)
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(format!("codex judge failed: {msg}"));
            }
        }
        if is_err {
            return Some(format!("codex judge failed: {text}"));
        }
    }
    None
}

fn codex_header_model(stderr: &str) -> Option<String> {
    let mut saw_banner = false;
    let mut in_header = false;
    for raw in stderr.lines() {
        let line = raw.trim();
        if !saw_banner {
            saw_banner = line.starts_with("OpenAI Codex");
            continue;
        }
        if line == "--------" {
            if in_header {
                break;
            }
            in_header = true;
        } else if in_header {
            let Some((key, val)) = line.split_once(':') else {
                break;
            };
            if key.trim() == "model" {
                let model = val.trim();
                if !model.is_empty() {
                    return Some(model.to_string());
                }
            }
        }
    }
    None
}

fn rollout_context(config_home: &Path) -> (Option<String>, Option<String>) {
    let sessions_dir = config_home.join("sessions");
    if !sessions_dir.is_dir() {
        return (None, None);
    }
    let mut rollouts: Vec<PathBuf> = WalkDir::new(&sessions_dir)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
        })
        .collect();
    rollouts.sort();

    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    for rollout in rollouts {
        let Ok(text) = fs::read_to_string(&rollout) else {
            continue;
        };
        for ev in stream_events(&text) {
            if ev.get("type").and_then(Value::as_str) != Some("turn_context") {
                continue;
            }
            let Some(p) = ev.get("payload").and_then(Value::as_object) else {
                continue;
            };
            if let Some(m) = p
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                model = Some(m.to_string());
            }
            if let Some(lvl) = p
                .get("effort")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                effort = Some(lvl.to_string());
            }
        }
    }
    (model, effort)
}

fn read_last_message(proc: &ProcessResult, path: &Path, prompt: &str) -> AgentReport {
    let saved = fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let raw = if !saved.is_empty() {
        saved
    } else {
        proc.stdout.trim().to_string()
    };
    if proc.returncode != 0 {
        let trimmed_prompt = prompt.trim();
        let err = if trimmed_prompt.is_empty() {
            proc.stderr.clone()
        } else {
            proc.stderr.replace(trimmed_prompt, "")
        };
        let detail = extract_codex_error(&err).or_else(|| extract_codex_error(&raw));
        let mut rep = AgentReport::new();
        if let Some(d) = detail {
            rep.cli_errors.push(d);
        }
        return rep;
    }
    let mut rep = AgentReport::new();
    if !raw.is_empty() {
        rep.transcript.push(ConversationTurn::new("assistant", raw));
    }
    rep.resolved_model = codex_header_model(&proc.stderr);
    rep
}

fn read_codex_stream(backend_name: &str, proc: &ProcessResult, home: &Path) -> AgentReport {
    let mut report = AgentReport::new();
    let mut latest_usage: Option<Map<String, Value>> = None;
    let mut started: IndexMap<String, (f64, Map<String, Value>)> = IndexMap::new();
    let mut intervals: Vec<(f64, f64)> = Vec::new();
    let mut seen_tool = false;

    for (ts, ev) in timed_stream_events(proc) {
        let ts_f = ts.and_then(finite_number);
        let etype = ev.get("type").and_then(Value::as_str);
        let error = ev.get("error").and_then(Value::as_object);

        if matches!(etype, Some("error" | "turn.failed")) || error.is_some() {
            let msg = ev
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.and_then(|e| e.get("message")).and_then(Value::as_str));
            if let Some(m) = msg.map(str::trim).filter(|s| !s.is_empty()) {
                report.cli_errors.push(m.to_string());
            }
        }

        if etype == Some("turn.completed") {
            if let Some(u) = ev.get("usage").and_then(Value::as_object) {
                latest_usage = Some(u.clone());
            }
        }

        let Some(item) = ev.get("item").and_then(Value::as_object) else {
            continue;
        };
        let itype = item.get("type").and_then(Value::as_str);
        if itype == Some("agent_message") {
            if let Some(text) = item
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                report.say(text);
            }
            continue;
        }
        if itype.is_some_and(|t| NON_TOOL_STDOUT_TYPES.contains(&t)) {
            continue;
        }

        if etype == Some("item.started") {
            seen_tool = true;
            if let (Some(iid), Some(t)) = (
                item.get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
                ts_f,
            ) {
                started
                    .entry(iid.to_string())
                    .or_insert_with(|| (t, item.clone()));
            }
        } else if etype == Some("item.completed") {
            seen_tool = true;
            let status = item
                .get("status")
                .filter(|v| is_truthy_json(v))
                .map(|v| format!("status={}", json_scalar_str(v)));
            let idx = if itype == Some("command_execution") {
                let cmd = item.get("command").and_then(Value::as_str).unwrap_or("");
                let code = item
                    .get("exit_code")
                    .filter(|v| !v.is_null())
                    .map(|v| format!("exit_code={v}"));
                let agg = item
                    .get("aggregated_output")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let mut parts = Vec::new();
                if let Some(a) = agg {
                    parts.push(a.to_string());
                }
                if let Some(c) = code {
                    parts.push(c);
                }
                if let Some(s) = status {
                    parts.push(s);
                }
                let out = parts.join("\n");
                let mut args = Map::new();
                if !cmd.is_empty() {
                    args.insert("command".to_string(), Value::String(cmd.to_string()));
                }
                report.tool(
                    Some("shell".to_string()),
                    Some(args),
                    Some(Some(out)),
                    Some(format!("[tool: shell] {cmd}")),
                    None,
                )
            } else if let (Some(srv), Some(tool)) = (
                item.get("server")
                    .filter(|v| is_truthy_json(v))
                    .map(json_scalar_str),
                item.get("tool")
                    .filter(|v| is_truthy_json(v))
                    .or_else(|| item.get("tool_name").filter(|v| is_truthy_json(v)))
                    .map(json_scalar_str),
            ) {
                let name = mcp_tool_name(backend_name, &srv, &tool);
                let args = item
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_else(|| item.clone());
                let idx = report.tool(Some(name), Some(args), None, None, None);
                let res = match item.get("result") {
                    Some(v) if !v.is_null() => Some(v),
                    _ => item.get("output").filter(|v| !v.is_null()),
                };
                let err = item.get("error").filter(|v| is_truthy_json(v));
                let mut parts = Vec::new();
                if let Some(v) = res {
                    parts.push(match v {
                        Value::String(s) => s.clone(),
                        other => serde_json::to_string(other).unwrap_or_default(),
                    });
                }
                if let Some(v) = err {
                    parts.push(match v {
                        Value::String(s) => s.clone(),
                        other => serde_json::to_string(other).unwrap_or_default(),
                    });
                }
                if let Some(s) = status {
                    parts.push(s);
                }
                if !parts.is_empty() {
                    report.tool_result(Some(&parts.join("\n")), None);
                }
                idx
            } else {
                let tname = item
                    .get("type")
                    .filter(|v| is_truthy_json(v))
                    .map(json_scalar_str)
                    .unwrap_or_else(|| "tool".to_string());
                report.tool(Some(tname), Some(item.clone()), None, None, None)
            };

            let entry = item
                .get("id")
                .and_then(Value::as_str)
                .and_then(|iid| started.shift_remove(iid));
            if let (Some((start_ts, _)), Some(t)) = (entry, ts_f) {
                if t >= start_ts {
                    report.transcript[idx].duration_seconds = valid_seconds(t - start_ts);
                    intervals.push((start_ts, t));
                }
            }
        }
    }

    if proc.timed_out {
        if let Some(end) = proc.end_monotonic.and_then(finite_number) {
            for (_, (start_ts, item)) in started {
                if end < start_ts {
                    continue;
                }
                let d = end - start_ts;
                let itype = item.get("type").and_then(Value::as_str);
                if itype == Some("command_execution") {
                    let cmd = item.get("command").and_then(Value::as_str).unwrap_or("");
                    let mut args = Map::new();
                    if !cmd.is_empty() {
                        args.insert("command".to_string(), Value::String(cmd.to_string()));
                    }
                    report.tool(
                        Some("shell".to_string()),
                        Some(args),
                        None,
                        Some(format!("[tool: shell] {cmd}")),
                        Some(d),
                    );
                } else if let (Some(srv), Some(tool)) = (
                    item.get("server")
                        .filter(|v| is_truthy_json(v))
                        .map(json_scalar_str),
                    item.get("tool")
                        .filter(|v| is_truthy_json(v))
                        .or_else(|| item.get("tool_name").filter(|v| is_truthy_json(v)))
                        .map(json_scalar_str),
                ) {
                    let name = mcp_tool_name(backend_name, &srv, &tool);
                    let args = item
                        .get("arguments")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_else(|| item.clone());
                    report.tool(Some(name), Some(args), None, None, Some(d));
                } else {
                    let tname = item
                        .get("type")
                        .filter(|v| is_truthy_json(v))
                        .map(json_scalar_str)
                        .unwrap_or_else(|| "tool".to_string());
                    report.tool(Some(tname), Some(item), None, None, Some(d));
                }
                intervals.push((start_ts, end));
            }
        }
    }

    if !intervals.is_empty() {
        report.set_tool_seconds(Some(merge_intervals(intervals)));
    } else if !seen_tool && proc.stdout_lines.is_some() && !report.transcript.is_empty() {
        report.set_tool_seconds(Some(0.0));
    }

    if let Some(u) = latest_usage {
        // OpenAI input_tokens includes cached_input_tokens; subtract to keep fields disjoint.
        report.usage = sum_usage(
            &[u],
            "input_tokens",
            &["output_tokens"],
            (Some("cached_input_tokens"), None),
            None,
            true,
        );
    }

    let (resolved_model, resolved_effort) = rollout_context(home);
    report.resolved_model = resolved_model;
    report.resolved_effort = resolved_effort;
    report.mcp_servers = configured_servers(home);
    report
}

struct CodexHooks {
    model: Option<String>,
    effort: Option<String>,
    plan_login: Option<ChatGPTAccount>,
}

impl CodexHooks {
    fn new(model: Option<&str>, effort: Option<&str>) -> Self {
        let account = chatgpt_account();
        let plan_login = account.signed_in().then_some(account);
        Self {
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            plan_login,
        }
    }

    fn exec_argv(
        &self,
        cli: &str,
        model: Option<&str>,
        flags: &[String],
        tail: &[String],
    ) -> Vec<String> {
        let mut cmd = vec![cli.to_string(), "exec".to_string()];
        if let Some(ref effort) = self.effort {
            if !effort.is_empty() {
                let encoded =
                    serde_json::to_string(effort).unwrap_or_else(|_| format!("\"{effort}\""));
                cmd.push("-c".to_string());
                cmd.push(format!("model_reasoning_effort={encoded}"));
            }
        }
        if let Some(m) = model.filter(|s| !s.is_empty()) {
            cmd.push("--model".to_string());
            cmd.push(m.to_string());
        }
        cmd.push("--skip-git-repo-check".to_string());
        cmd.push("--dangerously-bypass-approvals-and-sandbox".to_string());
        cmd.push("--color".to_string());
        cmd.push("never".to_string());
        cmd.extend(flags.iter().cloned());
        if self.plan_login.is_some() {
            cmd.extend(chatgpt_plan_provider());
        }
        cmd.extend(tail.iter().cloned());
        cmd.push("-".to_string());
        cmd
    }

    fn plan_env(&self, lasting: i64) -> Result<BTreeMap<String, String>, HarnessError> {
        let mut extra = BTreeMap::new();
        if let Some(ref account) = self.plan_login {
            let token = account
                .access_token(lasting)
                .map_err(chatgpt_err_to_harness)?;
            extra.insert(PLAN_TOKEN_ENV.to_string(), token);
        }
        Ok(extra)
    }
}

impl CliHarnessHooks for CodexHooks {
    fn name(&self) -> &str {
        "codex"
    }

    fn config_home(&self) -> &str {
        ".codex"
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

    fn sse_mcp(&self) -> SseMcp {
        SseMcp::Unsupported
    }

    fn cli_config(&self) -> Option<CliConfig> {
        Some(codex_config())
    }

    fn config_home_env(&self) -> Option<&str> {
        Some("CODEX_HOME")
    }

    fn user_rules(&self) -> &[&str] {
        &["AGENTS.md", "AGENTS.override.md"]
    }

    fn user_settings_files(&self) -> &[&str] {
        &["config.toml"]
    }

    fn cli_name(&self) -> Option<&str> {
        Some("codex")
    }

    fn cli_path_env_var(&self) -> Option<&str> {
        Some("CODEX_CLI_PATH")
    }

    fn login_args(&self) -> &[&str] {
        &["login"]
    }

    fn cli_unavailable_message(&self) -> Option<&str> {
        Some(
            "Codex CLI is not available for the `codex` backend.\n\n\
             Caliper runs skills only through CLI agents. Install and authenticate \
             the Codex CLI to run with `--model codex`. For API billing, configure \
             the Codex CLI with an API key rather than selecting a separate backend.",
        )
    }

    fn cli_version_timeout(&self) -> u64 {
        5
    }

    fn session_format(&self) -> Option<Box<dyn SessionFormat>> {
        Some(Box::new(CodexRolloutFormat))
    }

    fn cli_candidates(&self) -> Vec<PathBuf> {
        vec![PathBuf::from(CODEX_APP_CLI)]
    }

    fn config_signals(&self) -> Vec<ConfigSignal> {
        if self.plan_login.is_some() {
            vec![
                ConfigSignal::regex(
                    r"subscription_sharing_(?:user_not_eligible|unsupported_capability|route_not_supported)|chatpass_v2_(?:scope_not_authorized|invalid_authorization_context)",
                    "Your ChatGPT plan refused this codex run. The Codex CLI returned:\n  {text}\n\n\
                     Some codex features are not available on a plan login. Run `caliper logout chatgpt` \
                     to use your Codex CLI login instead.",
                    false,
                ),
                ConfigSignal::regex(
                    format!("{AUTH_MARKERS}|401 unauthorized|subscription_sharing_invalid_user"),
                    "Codex could not run on your ChatGPT plan with caliper's login. The Codex CLI returned:\n  {text}\n\n\
                     Run `{login}`, then retry the eval.",
                    true,
                ),
            ]
        } else {
            vec![ConfigSignal::regex(
                format!("{AUTH_MARKERS}|401 unauthorized|api key|chatgpt account|sign in again"),
                "Codex CLI cannot run with the current subscription/authentication configuration.\n\n\
                 Caliper uses `codex exec` for `--model codex` and does not fall back to the OpenAI API. \
                 The Codex CLI returned:\n  {text}\n\n\
                 Run `{login}` and verify `codex exec` works in your normal shell, then retry the eval. \
                 For API billing, configure the Codex CLI with an API key rather than selecting a separate backend.",
                true,
            )]
        }
    }

    fn login_command(&self) -> Option<Vec<String>> {
        if self.plan_login.is_some() {
            return Some(LOGIN_COMMAND.iter().map(|s| (*s).to_string()).collect());
        }
        default_login_command(self)
    }

    fn seed_files(&self, ctx: &RunContext) -> Vec<PathBuf> {
        if self.plan_login.is_some() {
            Vec::new()
        } else {
            vec![self.attempt_config_home(ctx).join("auth.json")]
        }
    }

    fn prepare(&self, ctx: &RunContext) -> Result<(), HarnessError> {
        let plugins = self.user_config_home().join("plugins");
        if ctx.user_customizations && plugins.is_dir() {
            copy_user_tree(&plugins, &self.attempt_config_home(ctx).join("plugins")).map_err(
                |e| {
                    HarnessError::config(format!(
                        "failed to stage Codex plugins from {}: {e}",
                        plugins.display()
                    ))
                },
            )?;
        }
        Ok(())
    }

    fn command(
        &self,
        ctx: &RunContext,
        planted: Option<&PlantedSession>,
    ) -> Result<CommandSpec, HarnessError> {
        let cli = resolve_cli(self, false)?;
        let mut flags = vec!["--json".to_string()];
        flags.extend(connector_overrides(ctx).into_iter().map(str::to_string));
        let tail = match planted {
            Some(p) => vec!["resume".to_string(), p.id.clone()],
            None => Vec::new(),
        };
        let argv = self.exec_argv(&cli, ctx.model.as_deref(), &flags, &tail);
        Ok(CommandSpec::new(argv).with_stdin(ctx.prompt.clone()))
    }

    fn environment(&self, ctx: &RunContext) -> Result<BTreeMap<String, String>, HarnessError> {
        let extra = self.plan_env(ctx.timeout as i64 + PLAN_TOKEN_SLACK)?;
        Ok(isolated_env(self, ctx, Some(&extra)))
    }

    fn read(&self, proc: &ProcessResult, ctx: &RunContext) -> AgentReport {
        let home = self.attempt_config_home(ctx);
        read_codex_stream(self.name(), proc, &home)
    }

    fn prompt_command(
        &self,
        prompt: &str,
        model: Option<&str>,
    ) -> Result<PromptCall, HarnessError> {
        let codex = resolve_cli(self, true)?;
        let tmp = tempfile::Builder::new()
            .suffix(".txt")
            .tempfile()
            .map_err(|e| {
                HarnessError::config(format!("failed to create codex output file: {e}"))
            })?;
        let (_, path) = tmp.keep().map_err(|e| {
            HarnessError::config(format!("failed to persist codex output file: {e}"))
        })?;
        let mut flags = vec![
            "--output-last-message".to_string(),
            path.to_string_lossy().into_owned(),
        ];
        flags.extend(NO_ACCOUNT_CONNECTORS.iter().map(|s| (*s).to_string()));
        let argv = self.exec_argv(&codex, model, &flags, &[]);
        let read_path = path.clone();
        let clean_path = path;
        let read_prompt = prompt.to_string();
        Ok(PromptCall::new(argv)
            .with_stdin(prompt)
            .with_reader(move |proc| read_last_message(proc, &read_path, &read_prompt))
            .with_cleanup(move || {
                let _ = fs::remove_file(&clean_path);
            })
            .with_cli_errors_only(true))
    }

    fn prompt_environment(&self) -> Result<BTreeMap<String, String>, HarnessError> {
        let mut env = default_prompt_environment(self);
        env.extend(self.plan_env(PROMPT_TOKEN_LASTING)?);
        Ok(env)
    }

    fn diagnose(
        &self,
        proc: &ProcessResult,
        _report: &AgentReport,
        cli_text: &str,
    ) -> Option<String> {
        let low = cli_text.to_lowercase();
        if model_re().is_match(&low) {
            let lines: Vec<&str> = cli_text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            let errs: Vec<&str> = lines
                .iter()
                .copied()
                .filter(|l| l.starts_with("ERROR:"))
                .take(2)
                .collect();
            let hits: Vec<&str> = lines
                .iter()
                .copied()
                .filter(|l| {
                    !l.starts_with("stream error:")
                        && !l.starts_with("ERROR:")
                        && MODEL_DETAILS.iter().any(|p| l.contains(p))
                })
                .take(2)
                .collect();

            let mut picks: Vec<&str> = Vec::new();
            let mut seen: HashSet<&str> = HashSet::new();
            for cand in errs.into_iter().chain(hits) {
                if seen.insert(cand) {
                    picks.push(cand);
                    if picks.len() == 5 {
                        break;
                    }
                }
            }
            let summary = if !picks.is_empty() {
                picks.join("\n  ")
            } else {
                truncate_chars(cli_text, 500).to_string()
            };
            let head =
                "Codex CLI cannot run the requested model with this account or installed version.";
            let hint = "With no model named, the one Codex picks can come from your Codex config.\n\n\
                        If the `codex` in your shell is newer, set CODEX_CLI_PATH to it. Otherwise \
                        upgrade the Codex CLI or app, or pass a model this CLI and account support as \
                        `--model codex:<model>`, then retry the eval.";
            return Some(format_cli_error(head, &summary, hint));
        }
        if cfg!(target_os = "macos")
            && proc.returncode != 0
            && low.contains("operation not permitted")
        {
            return Some(format!(
                "Codex CLI was blocked by the operating system while running under Caliper.\n\n\
                 The Codex CLI returned:\n  {cli_text}"
            ));
        }
        None
    }
}

/// Codex CLI harness backend exposed through `get_harness`.
pub struct CodexHarness(CliHarness<CodexHooks>);

impl CodexHarness {
    pub fn new(model: Option<&str>, effort: Option<&str>) -> Self {
        Self(CliHarness::new(CodexHooks::new(model, effort)))
    }
}

impl HarnessBackend for CodexHarness {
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
    use serde_json::json;
    use tempfile::TempDir;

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

    #[test]
    fn codex_stream_tool_time_parallel_filtering_and_timeout_closing() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();

        // Parallel shell items overlap: [10, 14] U [11, 15] = 5.0
        let par = read_codex_stream(
            "codex",
            &timed_proc(
                &[
                    (
                        10.0,
                        json!({"type": "item.started", "item": {"id": "p0", "type": "command_execution", "command": "a"}}),
                    ),
                    (
                        11.0,
                        json!({"type": "item.started", "item": {"id": "p1", "type": "command_execution", "command": "b"}}),
                    ),
                    (
                        14.0,
                        json!({"type": "item.completed", "item": {"id": "p0", "type": "command_execution", "command": "a", "exit_code": 0}}),
                    ),
                    (
                        15.0,
                        json!({"type": "item.completed", "item": {"id": "p1", "type": "command_execution", "command": "b", "exit_code": 0}}),
                    ),
                ],
                false,
                Some(16.0),
            ),
            home,
        );
        let durs: Vec<Option<f64>> = par
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .map(|t| t.duration_seconds)
            .collect();
        assert_eq!(durs, vec![Some(4.0), Some(4.0)]);
        assert_eq!(par.tool_seconds, Some(5.0));

        // Non-tool items are filtered out, yielding tool_seconds = 0.0
        let non_tools = read_codex_stream(
            "codex",
            &timed_proc(
                &[
                    (
                        1.0,
                        json!({"type": "item.started", "item": {"id": "r1", "type": "reasoning"}}),
                    ),
                    (
                        3.0,
                        json!({"type": "item.completed", "item": {"id": "r1", "type": "reasoning", "text": "hmm"}}),
                    ),
                    (
                        4.0,
                        json!({"type": "item.completed", "item": {"id": "t1", "type": "todo_list"}}),
                    ),
                    (
                        5.0,
                        json!({"type": "item.completed", "item": {"id": "m1", "type": "agent_message", "text": "ok"}}),
                    ),
                ],
                false,
                Some(5.0),
            ),
            home,
        );
        assert_eq!(non_tools.transcript.len(), 1);
        assert_eq!(non_tools.transcript[0].role, "assistant");
        assert_eq!(non_tools.tool_seconds, Some(0.0));

        // Timeout closes hung shell & MCP tool calls
        let hung = read_codex_stream(
            "codex",
            &timed_proc(
                &[
                    (
                        10.0,
                        json!({"type": "item.started", "item": {"id": "i0", "type": "command_execution", "command": "a"}}),
                    ),
                    (
                        12.0,
                        json!({"type": "item.completed", "item": {"id": "i0", "type": "command_execution", "command": "a", "exit_code": 0}}),
                    ),
                    (
                        14.0,
                        json!({"type": "item.started", "item": {"id": "i1", "type": "command_execution", "command": "hang"}}),
                    ),
                    (
                        16.0,
                        json!({"type": "item.started", "item": {"id": "i2", "type": "mcp_tool_call", "server": "echo", "tool": "slow", "arguments": {"sec": 99}}}),
                    ),
                ],
                true,
                Some(21.0),
            ),
            home,
        );
        let tools: Vec<_> = hung
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .collect();
        assert_eq!(
            tools
                .iter()
                .map(|t| t.tool_name.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("shell"), Some("shell"), Some("mcp__echo__slow")]
        );
        assert_eq!(
            tools.iter().map(|t| t.duration_seconds).collect::<Vec<_>>(),
            vec![Some(2.0), Some(7.0), Some(5.0)]
        );
        assert_eq!(hung.tool_seconds, Some(9.0));
    }

    #[test]
    fn codex_usage_subtracts_cached_and_parses_header_model() {
        let tmp = TempDir::new().unwrap();
        let proc = ProcessResult {
            stdout: json!({
                "type": "turn.completed",
                "usage": {
                    "input_tokens": 16882,
                    "cached_input_tokens": 1920,
                    "output_tokens": 17,
                    "reasoning_output_tokens": 10
                }
            })
            .to_string(),
            stderr: String::new(),
            returncode: 0,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        };
        let rep = read_codex_stream("codex", &proc, tmp.path());
        let u = rep.usage.unwrap();
        assert_eq!(u.input_tokens, Some(16882 - 1920));
        assert_eq!(u.cache_read_tokens, Some(1920));
        assert_eq!(u.output_tokens, Some(17));
        assert_eq!(u.cache_creation_tokens, None);

        let stderr = "2026-12-05T06:00:00Z WARN startup note\n\
                      OpenAI Codex v0.164.0\n\
                      --------\n\
                      workdir: /work\n\
                      model: gpt-6.1-sol\n\
                      provider: openai\n\
                      --------\n\
                      user\n\
                      --------\n\
                      model: spoofed-in-prompt\n\
                      --------\n";
        assert_eq!(codex_header_model(stderr).as_deref(), Some("gpt-6.1-sol"));
        assert_eq!(
            codex_header_model("--------\nmodel: no-banner\n--------\n"),
            None
        );
    }

    #[test]
    fn codex_error_extraction_and_connector_overrides() {
        assert_eq!(
            extract_codex_error("ERROR: boom").as_deref(),
            Some("codex judge failed: boom")
        );
        assert_eq!(
            extract_codex_error(r#"ERROR: {"error": {"message": "bad key"}}"#).as_deref(),
            Some("codex judge failed: bad key")
        );
        assert_eq!(extract_codex_error("plain noise"), None);

        let mut ctx = RunContext {
            task_id: "t".to_string(),
            attempt: 1,
            prompt: "p".to_string(),
            skill_refs: Vec::new(),
            model: None,
            timeout: 30,
            isolated_home: "/tmp".to_string(),
            workdir: "/tmp".to_string(),
            extra_path: Vec::new(),
            forbidden_files: Vec::new(),
            mcp_servers: None,
            user_customizations: false,
            spec_mcp_names: Default::default(),
            spec_skill_names: Default::default(),
            history: None,
        };
        assert_eq!(connector_overrides(&ctx), NO_ACCOUNT_CONNECTORS);
        ctx.user_customizations = true;
        assert!(connector_overrides(&ctx).is_empty());
        ctx.spec_mcp_names.insert("codex_apps".to_string());
        assert_eq!(connector_overrides(&ctx), vec!["-c", "features.apps=false"]);
    }
}
