//! Antigravity CLI (`agy`) harness backend (docs/adr/0013, 0036, 0038, 0043, 0050).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use caliper_core::{
    finite_number, mcp_tool_name, merge_intervals, valid_seconds, valid_seconds_json,
    AttemptResult, ConfigSignal, ProcessResult, PromptResult, RunContext, AUTH_MARKERS,
};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::base::{
    default_model_flags, isolated_env, resolve_cli, stream_events, sum_usage, timed_stream_events,
    AgentReport, CliHarness, CliHarnessHooks, CommandSpec, HarnessBackend, HarnessError,
    PromptCall, DEFAULT_ENV_PASSTHROUGH,
};
use crate::cli_config::{CliConfig, Codec};
use crate::history::PlantedSession;
use crate::mcp::SseMcp;
use crate::path_util::home_dir;

/// Protobuf steps in agy's own SQLite format, no import path (docs/adr/0036).
const HISTORY_UNSUPPORTED_HINT: &str =
    "Antigravity cannot resume planted turns: agy stores conversations only in \
     its own SQLite format, with no import. Run tasks with history: on \
     --model claude-code, --model codex, --model pi or --model opencode, or \
     remove history: to run on antigravity.";

const CLI_UNAVAILABLE_MESSAGE: &str =
    "Antigravity CLI is not available for the `antigravity` backend.\n\n\
Install it (`curl -fsSL https://antigravity.google/cli/install.sh | bash`), \
run `agy` once to sign in, or set `AGY_CLI_PATH`, then rerun caliper.";

const GEMINI_KEY_DIAGNOSIS: &str =
    "Antigravity CLI needs GEMINI_API_KEY for its Gemini provider.\n\n\
Export `GEMINI_API_KEY`, or remove `\"modelProvider\": \"gemini\"` from \
`~/.gemini/antigravity-cli/settings.json` to use account login, then \
rerun caliper. The agy CLI returned:\n  {text}";

const AUTH_DIAGNOSIS: &str = "Antigravity CLI cannot run with the current authentication.\n\n\
Caliper ran {cli}, which returned:\n  {text}\n\n\
Run that `agy` once with no arguments to sign in (or configure \
`GEMINI_API_KEY` / ADC), verify `agy -p 'Reply OK'`, then rerun caliper.";

const EXTRA_SKILL_DIRS: &[&str] = &["config/skills", "skills"];
const USER_RULES: &[&str] = &[
    "AGENTS.md",
    "GEMINI.md",
    "config/AGENTS.md",
    "config/GEMINI.md",
];
const USER_SETTINGS_FILES: &[&str] = &["antigravity-cli/settings.json"];

const EXTRA_ENV_PASSTHROUGH: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "GEMINI_API_KEY",
    "GOOGLE_GEMINI_BASE_URL",
    "AGY_ADC_AUTH",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
];

fn agy_mcp_config() -> CliConfig {
    // Shares config/mcp_config.json with the Antigravity app; Streamable HTTP only.
    CliConfig::new(
        "config/mcp_config.json",
        Codec::Json,
        std::iter::empty::<&str>(),
    )
    .with_servers_key("mcpServers")
}

fn non_empty_trimmed(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_safe_conversation_id(cid: &str) -> bool {
    if cid.is_empty() || cid.contains('/') || cid.contains('\\') {
        return false;
    }
    let mut comps = Path::new(cid).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    )
}

fn transcript_model(config_home: &Path, conversation_id: &str) -> Option<String> {
    if !is_safe_conversation_id(conversation_id) {
        return None;
    }
    let path = config_home
        .join("antigravity-cli")
        .join("brain")
        .join(conversation_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let text = fs::read_to_string(path).ok()?;
    let mut model: Option<String> = None;
    for ev in stream_events(&text) {
        let is_model_step = ev.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
            || ev.get("source").and_then(Value::as_str) == Some("MODEL");
        if !is_model_step {
            continue;
        }
        if let Some(m) = non_empty_trimmed(ev.get("model")) {
            model = Some(m.to_string());
        }
    }
    model
}

struct ToolMeta {
    info: Map<String, Value>,
    name: Option<String>,
    params: Option<Map<String, Value>>,
}

#[derive(Clone)]
struct ActiveTool {
    start: f64,
    name: Option<String>,
    params: Option<Map<String, Value>>,
}

fn tool_meta(step: &Map<String, Value>) -> ToolMeta {
    let info = step
        .get("tool_info")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let raw_name = info
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            step.get("tool_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });
    let mut name = raw_name.map(str::to_string);
    let mut params = info.get("parameters").and_then(Value::as_object).cloned();

    if name.as_deref() == Some("call_mcp_tool") {
        if let Some(ref p) = params {
            let srv = p
                .get("ServerName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let tool = p
                .get("ToolName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if let (Some(s), Some(t)) = (srv, tool) {
                // Normalize lazy call_mcp_tool to eager mcp_<server>_<tool> (docs/adr/0043).
                name = Some(mcp_tool_name("antigravity", s, t));
                if let Some(args) = p.get("Arguments").and_then(Value::as_object).cloned() {
                    params = Some(args);
                }
            }
        }
    }

    ToolMeta { info, name, params }
}

struct AntigravityHooks {
    model: Option<String>,
    effort: Option<String>,
}

impl AntigravityHooks {
    fn invocation(
        &self,
        cli: &str,
        prompt: &str,
        model: Option<&str>,
        extra: &[&str],
    ) -> (Vec<String>, String) {
        let mut cmd = vec![
            cli.to_string(),
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
        ];
        cmd.extend(default_model_flags(
            model,
            self.effort.as_deref(),
            "--effort",
        ));
        cmd.extend(extra.iter().map(|s| (*s).to_string()));
        let line = serde_json::to_string(&json!({
            "event": "user",
            "message": {"content": prompt},
        }))
        .unwrap_or_default();
        (cmd, format!("{line}\n"))
    }

    fn read_stream(&self, proc: &ProcessResult, ctx: Option<&RunContext>) -> AgentReport {
        let mut report = AgentReport::new();
        let mut usages: Vec<Map<String, Value>> = Vec::new();
        let mut deltas: HashMap<String, Vec<String>> = HashMap::new();
        let mut active: IndexMap<i64, ActiveTool> = IndexMap::new();
        let mut done_ids: HashSet<i64> = HashSet::new();
        let mut intervals: Vec<(f64, f64)> = Vec::new();
        let mut native: Vec<f64> = Vec::new();
        let mut seen_tool = false;
        let mut timed = proc.stdout_lines.is_some();
        let mut conversation_id: Option<String> = None;

        for (ts, ev) in timed_stream_events(proc) {
            let ts_f = ts.and_then(finite_number);
            let kind = ev.get("event").and_then(Value::as_str);
            if let Some(cid) = non_empty_trimmed(ev.get("conversation_id")) {
                conversation_id = Some(cid.to_string());
            }

            if kind == Some("result") {
                if let Some(res) = ev.get("result").and_then(Value::as_object) {
                    if let Some(cid) = non_empty_trimmed(res.get("conversation_id")) {
                        conversation_id = Some(cid.to_string());
                    }
                    timed |= res
                        .get("duration_seconds")
                        .and_then(valid_seconds_json)
                        .is_some();
                    if let Some(resp) = res
                        .get("response")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        report.final_output = resp.to_string();
                    }
                    if res.get("status").and_then(Value::as_str) != Some("SUCCESS") {
                        if let Some(err) = res.get("error").and_then(Value::as_str) {
                            report.cli_errors.push(err.trim().to_string());
                        }
                    }
                }
                continue;
            }

            if kind != Some("step_update") {
                continue;
            }
            let Some(step) = ev.get("step_update").and_then(Value::as_object) else {
                continue;
            };
            if let Some(cid) = non_empty_trimmed(step.get("conversation_id")) {
                conversation_id = Some(cid.to_string());
            }

            let idx_val = step.get("step_index");
            let idx_key = idx_val
                .map(ToString::to_string)
                .unwrap_or_else(|| "null".to_string());
            if let Some(delta) = step.get("text_delta").and_then(Value::as_str) {
                deltas
                    .entry(idx_key.clone())
                    .or_default()
                    .push(delta.to_string());
            }

            let state = step.get("state").and_then(Value::as_str);
            let is_tool = step.get("step_type").and_then(Value::as_str) == Some("tool");
            // Value::as_i64 rejects booleans, floats, strings, and null.
            let sid = idx_val.and_then(Value::as_i64);

            if is_tool && state == Some("ACTIVE") {
                seen_tool = true;
                if let (Some(sid), Some(now)) = (sid, ts_f) {
                    if !done_ids.contains(&sid) {
                        let meta = tool_meta(step);
                        let prev = active.get(&sid).cloned().unwrap_or(ActiveTool {
                            start: now,
                            name: None,
                            params: None,
                        });
                        active.insert(
                            sid,
                            ActiveTool {
                                start: prev.start,
                                name: prev.name.or(meta.name),
                                params: prev.params.or(meta.params),
                            },
                        );
                    }
                }
                continue;
            }

            if !(state == Some("DONE") || (is_tool && state == Some("ERROR"))) {
                continue;
            }

            if is_tool {
                if let Some(sid) = sid {
                    if !done_ids.insert(sid) {
                        continue;
                    }
                }
            }

            if state == Some("DONE") {
                if let Some(usage) = step.get("usage").and_then(Value::as_object) {
                    usages.push(usage.clone());
                }
            }

            if is_tool {
                seen_tool = true;
                let prev_active = sid.and_then(|s| active.shift_remove(&s));
                let mut dur = step.get("duration_seconds").and_then(valid_seconds_json);
                if let Some(d) = dur {
                    native.push(d);
                    if let Some(now) = ts_f {
                        intervals.push((now - d, now));
                    }
                } else if let (Some(now), Some(prev)) = (ts_f, prev_active) {
                    if now >= prev.start {
                        intervals.push((prev.start, now));
                        dur = valid_seconds(now - prev.start);
                    }
                }
                let ToolMeta { info, name, params } = tool_meta(step);
                if state == Some("DONE") || !info.is_empty() || name.is_some() {
                    let err_val = if info.contains_key("error") {
                        info.get("error")
                    } else {
                        step.get("error")
                    };
                    let msg_val = err_val.and_then(|e| {
                        e.as_object()
                            .map(|obj| obj.get("message"))
                            .unwrap_or(Some(e))
                    });
                    let out = msg_val
                        .and_then(Value::as_str)
                        .or_else(|| info.get("output").and_then(Value::as_str))
                        .map(str::to_string);
                    report.tool(name, params, Some(out), None, dur);
                }
            } else if step.get("step_type").and_then(Value::as_str) == Some("agent_response") {
                if let Some(parts) = deltas.remove(&idx_key) {
                    let joined = parts.concat();
                    let trimmed = joined.trim();
                    if !trimmed.is_empty() {
                        report.say_part(trimmed);
                    }
                }
            }
        }

        if proc.timed_out {
            if let Some(end) = proc.end_monotonic.and_then(finite_number) {
                for (_, item) in active {
                    if end >= item.start {
                        intervals.push((item.start, end));
                        report.tool(item.name, item.params, None, None, Some(end - item.start));
                    }
                }
            }
        }

        if !intervals.is_empty() {
            report.set_tool_seconds(Some(merge_intervals(intervals)));
        } else if !native.is_empty() {
            report.set_tool_seconds(Some(native.into_iter().sum()));
        } else if !seen_tool
            && timed
            && (!report.transcript.is_empty() || !report.answer().is_empty())
        {
            report.set_tool_seconds(Some(0.0));
        }

        if !usages.is_empty() {
            // input_tokens is non-cached; output_tokens already includes thinking_tokens.
            report.usage = sum_usage(
                &usages,
                "input_tokens",
                &["output_tokens"],
                (Some("cache_read_tokens"), None),
                None,
                false,
            );
        }

        let config_home = if let Some(c) = ctx {
            let home = self.attempt_config_home(c);
            let mut srvs: Vec<String> = agy_mcp_config().servers(&home).into_iter().collect();
            srvs.sort();
            report.mcp_servers = Some(srvs);
            home
        } else {
            self.user_config_home()
        };
        if let Some(ref cid) = conversation_id {
            // agy's stdout stream omits the model; read it from the conversation transcript.
            report.resolved_model = transcript_model(&config_home, cid);
        }

        report
    }
}

impl CliHarnessHooks for AntigravityHooks {
    fn name(&self) -> &str {
        "antigravity"
    }

    fn config_home(&self) -> &str {
        ".gemini"
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    fn salvages_raw_stdout(&self) -> bool {
        false
    }

    fn supports_mcp(&self) -> bool {
        true
    }

    fn sse_mcp(&self) -> SseMcp {
        SseMcp::Unsupported
    }

    fn cli_config(&self) -> Option<CliConfig> {
        Some(agy_mcp_config())
    }

    fn history_unsupported_hint(&self) -> Option<&str> {
        Some(HISTORY_UNSUPPORTED_HINT)
    }

    fn cli_name(&self) -> Option<&str> {
        Some("agy")
    }

    fn cli_path_env_var(&self) -> Option<&str> {
        Some("AGY_CLI_PATH")
    }

    fn skills_subdir(&self) -> &str {
        "antigravity-cli/skills"
    }

    fn extra_skill_dirs(&self) -> &[&str] {
        EXTRA_SKILL_DIRS
    }

    fn user_rules(&self) -> &[&str] {
        USER_RULES
    }

    fn user_settings_files(&self) -> &[&str] {
        USER_SETTINGS_FILES
    }

    fn recursive_user_skills(&self) -> bool {
        false
    }

    fn env_extra(&self) -> Vec<(&str, &str)> {
        vec![("AGY_CLI_DISABLE_AUTO_UPDATE", "1")]
    }

    fn env_passthrough(&self) -> Vec<&str> {
        let mut out = DEFAULT_ENV_PASSTHROUGH.to_vec();
        out.extend_from_slice(EXTRA_ENV_PASSTHROUGH);
        out
    }

    fn cli_unavailable_message(&self) -> Option<&str> {
        Some(CLI_UNAVAILABLE_MESSAGE)
    }

    fn model_error(&self) -> Option<(&str, &str, &str)> {
        Some((
            r"^[^\n]*invalid model selection[^\n]*",
            "Antigravity CLI cannot run the requested model.",
            "Run `agy models` and pass `--model antigravity:<model>`, then retry.",
        ))
    }

    fn config_signals(&self) -> Vec<ConfigSignal> {
        // No login_command(): bare `agy` opens its TUI instead of signing in and exiting.
        vec![
            ConfigSignal::regex(
                "gemini_api_key environment variable is not set",
                GEMINI_KEY_DIAGNOSIS,
                false,
            ),
            ConfigSignal::regex(
                format!("{AUTH_MARKERS}|not logged into antigravity|no stored credentials"),
                AUTH_DIAGNOSIS,
                true,
            ),
        ]
    }

    fn cli_candidates(&self) -> Vec<PathBuf> {
        #[cfg(not(windows))]
        {
            vec![home_dir().join(".local/bin/agy")]
        }
        #[cfg(windows)]
        {
            std::env::var("LOCALAPPDATA")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|loc| vec![PathBuf::from(loc).join("agy/bin/agy.exe")])
                .unwrap_or_default()
        }
    }

    fn seed_files(&self, ctx: &RunContext) -> Vec<PathBuf> {
        // Settings pick the provider (docs/adr/0012); ADC lives in Roaming on Windows.
        let sub = if cfg!(windows) {
            "AppData/Roaming"
        } else {
            ".config"
        };
        let adc = Path::new(&ctx.isolated_home)
            .join(sub)
            .join("gcloud/application_default_credentials.json");
        vec![
            self.attempt_config_home(ctx)
                .join("antigravity-cli/settings.json"),
            // Empty marker file: agy skips the keyring login when it is missing.
            self.attempt_config_home(ctx)
                .join("antigravity-unified-session"),
            adc,
        ]
    }

    fn user_path(&self, isolated: &Path, ctx: &RunContext) -> PathBuf {
        #[cfg(windows)]
        if let Ok(appdata) = std::env::var("APPDATA") {
            let trimmed = appdata.trim();
            if !trimmed.is_empty() {
                let roaming = Path::new(&ctx.isolated_home).join("AppData/Roaming");
                if let Ok(rel) = isolated.strip_prefix(&roaming) {
                    return Path::new(trimmed).join(rel);
                }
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

    fn prepare(&self, ctx: &RunContext) -> Result<(), HarnessError> {
        #[cfg(target_os = "macos")]
        {
            // macOS reads the login keychain from $HOME/Library/Keychains (docs/adr/0038).
            let keychains = home_dir().join("Library/Keychains");
            let link = Path::new(&ctx.isolated_home).join("Library/Keychains");
            let already_linked =
                std::fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink());
            if keychains.is_dir() && !already_linked {
                if let Some(parent) = link.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        HarnessError::config(format!("failed to create {}: {e}", parent.display()))
                    })?;
                }
                std::os::unix::fs::symlink(&keychains, &link).map_err(|e| {
                    HarnessError::config(format!(
                        "failed to link Keychains at {}: {e}",
                        link.display()
                    ))
                })?;
            }
        }
        let _ = ctx;
        Ok(())
    }

    fn environment(&self, ctx: &RunContext) -> Result<BTreeMap<String, String>, HarnessError> {
        #[cfg(windows)]
        {
            let roaming = Path::new(&ctx.isolated_home).join("AppData/Roaming");
            let local = Path::new(&ctx.isolated_home).join("AppData/Local");
            let mut extra = BTreeMap::new();
            extra.insert(
                "APPDATA".to_string(),
                roaming.to_string_lossy().into_owned(),
            );
            extra.insert(
                "LOCALAPPDATA".to_string(),
                local.to_string_lossy().into_owned(),
            );
            Ok(isolated_env(self, ctx, Some(&extra)))
        }
        #[cfg(not(windows))]
        {
            Ok(isolated_env(self, ctx, None))
        }
    }

    fn command(
        &self,
        ctx: &RunContext,
        _planted: Option<&PlantedSession>,
    ) -> Result<CommandSpec, HarnessError> {
        let cli = resolve_cli(self, false)?;
        let (cmd, stdin) = self.invocation(
            &cli,
            &ctx.prompt,
            ctx.model.as_deref(),
            &["--dangerously-skip-permissions"],
        );
        Ok(CommandSpec::new(cmd).with_stdin(stdin))
    }

    fn read(&self, proc: &ProcessResult, ctx: &RunContext) -> AgentReport {
        self.read_stream(proc, Some(ctx))
    }

    fn prompt_command(
        &self,
        prompt: &str,
        model: Option<&str>,
    ) -> Result<PromptCall, HarnessError> {
        let cli = resolve_cli(self, true)?;
        let (cmd, stdin) = self.invocation(&cli, prompt, model, &[]);
        Ok(PromptCall::new(cmd).with_stdin(stdin))
    }

    fn read_prompt(&self, proc: &ProcessResult) -> AgentReport {
        self.read_stream(proc, None)
    }
}

/// CLI-subprocess backend for Google's Antigravity CLI (`agy`, docs/adr/0013).
pub struct AntigravityHarness(CliHarness<AntigravityHooks>);

impl AntigravityHarness {
    pub fn new(model: Option<&str>, effort: Option<&str>) -> Self {
        Self(CliHarness::new(AntigravityHooks {
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
        }))
    }
}

impl HarnessBackend for AntigravityHarness {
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

    fn agy_ev(idx: i64, state: &str, kind: &str, extra: Value) -> Value {
        let mut step = Map::new();
        step.insert("step_index".to_string(), json!(idx));
        step.insert("state".to_string(), json!(state));
        step.insert("step_type".to_string(), json!(kind));
        if let Value::Object(m) = extra {
            for (k, v) in m {
                step.insert(k, v);
            }
        }
        json!({"event": "step_update", "step_update": Value::Object(step)})
    }

    fn agy_tool(
        idx: i64,
        state: &str,
        name: Option<&str>,
        dur: Option<f64>,
        info_extra: Value,
    ) -> Value {
        let mut extra = Map::new();
        if let Some(d) = dur {
            extra.insert("duration_seconds".to_string(), json!(d));
        }
        if let Some(n) = name {
            extra.insert("tool_name".to_string(), json!(n));
        }
        let has_info_extra = info_extra.as_object().is_some_and(|m| !m.is_empty());
        if has_info_extra || (name.is_some() && state != "ACTIVE") {
            let mut info = Map::new();
            info.insert(
                "name".to_string(),
                name.map(|n| json!(n)).unwrap_or(Value::Null),
            );
            info.insert("parameters".to_string(), json!({}));
            if let Value::Object(m) = info_extra {
                for (k, v) in m {
                    info.insert(k, v);
                }
            }
            extra.insert("tool_info".to_string(), Value::Object(info));
        }
        agy_ev(idx, state, "tool", Value::Object(extra))
    }

    fn agy_res(status: &str, response: &str, extra: Value) -> Value {
        let mut res = Map::new();
        res.insert("status".to_string(), json!(status));
        res.insert("response".to_string(), json!(response));
        if let Value::Object(m) = extra {
            for (k, v) in m {
                res.insert(k, v);
            }
        }
        json!({"event": "result", "result": Value::Object(res)})
    }

    fn timed_proc(
        events: Vec<(f64, Value)>,
        timed_out: bool,
        end_monotonic: Option<f64>,
    ) -> ProcessResult {
        let lines: Vec<(f64, String)> = events
            .into_iter()
            .map(|(t, v)| (t, serde_json::to_string(&v).unwrap()))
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
            end_monotonic,
        }
    }

    fn offline_proc(events: Vec<Value>, returncode: i32) -> ProcessResult {
        let stdout = events
            .into_iter()
            .map(|v| serde_json::to_string(&v).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        ProcessResult {
            stdout,
            stderr: String::new(),
            returncode,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        }
    }

    fn assert_approx(actual: Option<f64>, expected: f64) {
        let v = actual.expect("expected Some(f64)");
        assert!((v - expected).abs() < 1e-6, "expected ~{expected}, got {v}");
    }

    #[test]
    fn live_parallel_union_dedupe_and_active_fallback() {
        let hooks = AntigravityHooks {
            model: None,
            effort: None,
        };
        // 2:[10,12] U 3:[11,12.5]=2.5; dup 3 skipped; fast 4:+0.015; fallback 5:+1.4, 6:+0.6.
        let events = vec![
            (10.0, agy_tool(2, "ACTIVE", Some("bash"), None, json!({}))),
            (
                11.0,
                agy_tool(3, "ACTIVE", Some("read_file"), None, json!({})),
            ),
            (
                12.0,
                agy_tool(2, "DONE", Some("bash"), Some(2.0), json!({"output": "ok"})),
            ),
            (
                12.5,
                agy_tool(
                    3,
                    "DONE",
                    Some("read_file"),
                    Some(1.5),
                    json!({"output": "ok"}),
                ),
            ),
            (
                13.0,
                agy_tool(
                    3,
                    "DONE",
                    Some("read_file"),
                    Some(1.5),
                    json!({"output": "ok"}),
                ),
            ),
            (
                15.0,
                agy_tool(
                    4,
                    "DONE",
                    Some("stat"),
                    Some(0.015),
                    json!({"output": "ok"}),
                ),
            ),
            (16.0, agy_tool(5, "ACTIVE", Some("grep"), None, json!({}))),
            (
                17.4,
                agy_tool(5, "DONE", Some("grep"), None, json!({"output": "hit"})),
            ),
            (18.0, agy_tool(6, "ACTIVE", Some("bash"), None, json!({}))),
            (
                18.6,
                agy_tool(6, "ERROR", Some("bash"), None, json!({"error": "boom"})),
            ),
        ];
        let rep = hooks.read_stream(&timed_proc(events, false, None), None);
        let uses: Vec<_> = rep
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .collect();
        let names: Vec<_> = uses
            .iter()
            .map(|t| t.tool_name.as_deref().unwrap())
            .collect();
        assert_eq!(names, vec!["bash", "read_file", "stat", "grep", "bash"]);
        assert_approx(uses[0].duration_seconds, 2.0);
        assert_approx(uses[1].duration_seconds, 1.5);
        assert_approx(uses[2].duration_seconds, 0.015);
        assert_approx(uses[3].duration_seconds, 1.4);
        assert_approx(uses[4].duration_seconds, 0.6);
        assert_approx(rep.tool_seconds, 2.5 + 0.015 + 1.4 + 0.6);
    }

    #[test]
    fn errored_tools_and_dedupe() {
        let hooks = AntigravityHooks {
            model: None,
            effort: None,
        };
        let events = vec![
            agy_tool(1, "PENDING", Some("cmd"), None, json!({})),
            agy_tool(1, "ACTIVE", Some("cmd"), None, json!({})),
            agy_tool(
                1,
                "ERROR",
                Some("cmd"),
                Some(0.85),
                json!({"error": {"message": "failed"}}),
            ),
            agy_tool(1, "ERROR", Some("cmd"), Some(0.85), json!({})),
            agy_tool(2, "ERROR", None, Some(0.4), json!({})),
        ];
        let rep = hooks.read_stream(&offline_proc(events, 0), None);
        let uses: Vec<_> = rep
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .collect();
        let outs: Vec<_> = rep
            .transcript
            .iter()
            .filter(|t| t.role == "tool_result")
            .map(|t| t.tool_output.as_deref().unwrap())
            .collect();
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].tool_name.as_deref(), Some("cmd"));
        assert_approx(uses[0].duration_seconds, 0.85);
        assert_eq!(outs, vec!["failed"]);
        assert_approx(rep.tool_seconds, 1.25);
    }

    #[test]
    fn closes_hung_active_tools_on_timeout() {
        let hooks = AntigravityHooks {
            model: None,
            effort: None,
        };
        let mcp = json!({"ServerName": "echo", "ToolName": "slow", "Arguments": {"x": 1}});
        let events = vec![
            (
                1.0,
                agy_tool(1, "ACTIVE", Some("read_file"), None, json!({})),
            ),
            (
                2.5,
                agy_tool(
                    1,
                    "DONE",
                    Some("read_file"),
                    Some(1.5),
                    json!({"output": "ok"}),
                ),
            ),
            (
                4.0,
                agy_tool(2, "ACTIVE", Some("run_command"), None, json!({})),
            ),
            (
                4.5,
                agy_tool(
                    2,
                    "ACTIVE",
                    Some("run_command"),
                    None,
                    json!({"parameters": {"cmd": "sleep 99"}}),
                ),
            ),
            (5.0, agy_ev(3, "ACTIVE", "subagent", json!({}))),
            (
                6.0,
                agy_tool(
                    4,
                    "ACTIVE",
                    Some("call_mcp_tool"),
                    None,
                    json!({"parameters": mcp}),
                ),
            ),
        ];
        let rep = hooks.read_stream(&timed_proc(events, true, Some(10.0)), None);
        let uses: Vec<_> = rep
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .collect();
        assert_approx(rep.tool_seconds, 7.5);
        let names: Vec<_> = uses
            .iter()
            .map(|t| t.tool_name.as_deref().unwrap())
            .collect();
        assert_eq!(names, vec!["read_file", "run_command", "mcp_echo_slow"]);
        assert_approx(uses[0].duration_seconds, 1.5);
        assert_approx(uses[1].duration_seconds, 6.0);
        assert_approx(uses[2].duration_seconds, 4.0);
        assert_eq!(
            uses[1].tool_input,
            Some(json!({"cmd": "sleep 99"}).as_object().unwrap().clone())
        );
        assert_eq!(
            uses[2].tool_input,
            Some(json!({"x": 1}).as_object().unwrap().clone())
        );
        assert_eq!(
            rep.transcript
                .iter()
                .filter(|t| t.role == "tool_result")
                .count(),
            1
        );

        let hung = hooks.read_stream(
            &timed_proc(
                vec![(3.0, agy_tool(1, "ACTIVE", Some("bash"), None, json!({})))],
                true,
                Some(8.0),
            ),
            None,
        );
        assert_approx(hung.tool_seconds, 5.0);
        assert_approx(hung.transcript[0].duration_seconds, 5.0);
    }

    #[test]
    fn subagent_and_zero_vs_untimed() {
        let hooks = AntigravityHooks {
            model: None,
            effort: None,
        };
        let sub = agy_ev(1, "DONE", "subagent", json!({"duration_seconds": 14.0}));
        let resp = agy_ev(1, "DONE", "agent_response", json!({"text_delta": "Hi"}));
        let rv = agy_res("SUCCESS", "Done", json!({"duration_seconds": 16.0}));
        let sub_tool = vec![
            agy_ev(1, "ACTIVE", "subagent", json!({})),
            sub.clone(),
            agy_tool(2, "DONE", Some("r"), Some(1.2), json!({})),
            rv.clone(),
        ];

        assert_approx(
            hooks
                .read_stream(&offline_proc(sub_tool, 0), None)
                .tool_seconds,
            1.2,
        );
        assert_eq!(
            hooks
                .read_stream(&offline_proc(vec![sub, rv.clone()], 0), None)
                .tool_seconds,
            Some(0.0)
        );
        assert_eq!(
            hooks
                .read_stream(&offline_proc(vec![resp.clone(), rv], 0), None)
                .tool_seconds,
            Some(0.0)
        );
        assert_eq!(
            hooks
                .read_stream(&offline_proc(vec![resp.clone()], 0), None)
                .tool_seconds,
            None
        );
        assert_eq!(
            hooks
                .read_stream(&timed_proc(vec![(1.0, resp)], false, None), None)
                .tool_seconds,
            Some(0.0)
        );
        let failed = agy_res(
            "ERROR",
            "",
            json!({"error": "oops", "duration_seconds": 0.5}),
        );
        assert_eq!(
            hooks
                .read_stream(&offline_proc(vec![failed], 1), None)
                .tool_seconds,
            None
        );
    }
}
