//! Pi CLI (`pi`) harness backend (docs/adr/0013, 0040, 0049, 0050).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use caliper_core::{
    finite_number, finite_number_json, json_dict_file, mcp_tool_name, merge_intervals,
    valid_seconds, AttemptResult, ConfigSignal, ProcessResult, PromptResult, RunContext,
    AUTH_MARKERS,
};
use caliper_runtime::write_private;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};

use crate::base::{
    default_model_flags, qualified_model, resolve_cli, run_probe, sum_usage, timed_stream_events,
    AgentReport, CliHarness, CliHarnessHooks, CommandSpec, HarnessBackend, HarnessError,
    PromptCall,
};
use crate::cli_config::{CliConfig, Codec, PI_CODING_AGENT_DIR};
use crate::history::{PiSessionFormat, PlantedSession, SessionFormat};
use crate::mcp::{ResolvedMcpServer, SseMcp};

const PROVIDER_DIAGNOSIS: &str =
    "pi cannot run with the current provider/credential configuration.\n\n\
Caliper reuses `$PI_CODING_AGENT_DIR` (else `~/.pi/agent`) auth, models, and \
default provider/model settings. The pi CLI returned:\n  {text}\n\n\
pi defaults to `google`; pass `--model pi:<model>` for an authenticated provider \
or configure pi's default provider directly, then rerun caliper.";

const AUTH_DIAGNOSIS: &str = "pi cannot run with the current authentication configuration.\n\n\
Caliper reuses credentials from `$PI_CODING_AGENT_DIR` (else `~/.pi/agent`). \
The pi CLI returned:\n  {text}\n\nAuthenticate pi (`pi` then `/login`, or \
set the API key), verify `pi --print 'Reply OK'`, then rerun caliper.";

const CLI_UNAVAILABLE_MESSAGE: &str = "pi CLI is not available for the `pi` backend.\n\n\
Install `@earendil-works/pi-coding-agent` (`npm install -g \
@earendil-works/pi-coding-agent`) and authenticate, or set `PI_CLI_PATH`, \
then rerun caliper.";

const USER_RULES: &[&str] = &[
    "AGENTS.override.md",
    "AGENTS.md",
    "CLAUDE.md",
    "SYSTEM.md",
    "APPEND_SYSTEM.md",
];

const USER_SETTINGS_FILES: &[&str] = &["settings.json"];
const SEED_NAMES: &[&str] = &["auth.json", "models.json"];

/// Text-only judge flags: no tools, MCP, skills, extensions, context, or CWD trust.
const JUDGE_FLAGS: &[&str] = &[
    "--no-approve",
    "--no-tools",
    "--no-mcp",
    "--no-skills",
    "--no-extensions",
    "--no-prompt-templates",
    "--no-themes",
    "--no-context-files",
];

const CONN_KEYS: &[&str] = &["defaultProvider", "defaultModel", "httpProxy"];

fn env_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\$(?:([$!])|\{([^}]*)\}|([A-Za-z_][A-Za-z0-9_]*))")
            .expect("valid pi env token regex")
    })
}

fn valid_ident_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("valid ident regex"))
}

fn pi_settings_config() -> CliConfig {
    // Keeps default provider/model and proxy; strips behavioral/resource keys (docs/adr/0012, 0028).
    CliConfig::new("settings.json", Codec::Json, CONN_KEYS.iter().copied()).without_servers()
}

fn pi_mcp_config() -> CliConfig {
    // Native mcp.json (docs/adr/0049); Streamable HTTP only for remotes.
    CliConfig::new("mcp.json", Codec::Json, std::iter::empty::<&str>())
        .with_servers_key("mcpServers")
        .with_entry(pi_mcp_entry)
}

fn escape_pi_literal(value: &str) -> String {
    let esc = value.replace('$', "$$");
    if esc.starts_with('!') {
        format!("${esc}")
    } else {
        esc
    }
}

fn pi_mcp_entry(server: &ResolvedMcpServer) -> Map<String, Value> {
    let mut entry = server.entry();
    for key in ["env", "headers"] {
        if let Some(Value::Object(tbl)) = entry.get_mut(key) {
            for val in tbl.values_mut() {
                if let Some(s) = val.as_str() {
                    *val = Value::String(escape_pi_literal(s));
                }
            }
        }
    }
    entry
}

fn sanitize_pi_server(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn is_falsy_json(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => !b,
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() == Some(0.0),
        Some(Value::Array(a)) => a.is_empty(),
        Some(Value::Object(o)) => o.is_empty(),
    }
}

fn flatten_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    let Some(items) = val.as_array() else {
        return String::new();
    };
    let mut buf = String::new();
    for item in items {
        if let Some(obj) = item.as_object() {
            if obj.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(text) = obj.get("text").and_then(Value::as_str) {
                    buf.push_str(text);
                }
            }
        }
    }
    buf.trim().to_string()
}

fn interpolate_pi_env(value: &str) -> Option<String> {
    let re = env_token_re();
    let ident = valid_ident_re();
    let mut referenced = false;
    let mut missing = false;
    let mut out = String::with_capacity(value.len());
    let mut last = 0;

    for caps in re.captures_iter(value) {
        let full = caps.get(0).expect("full capture");
        out.push_str(&value[last..full.start()]);
        if let Some(esc) = caps.get(1) {
            out.push_str(esc.as_str());
        } else if let Some(braced) = caps.get(2) {
            let name = braced.as_str();
            if !ident.is_match(name) {
                out.push_str(full.as_str());
            } else {
                match std::env::var(name) {
                    Ok(resolved) if !resolved.is_empty() => {
                        referenced = true;
                        out.push_str(&resolved);
                    }
                    _ => {
                        missing = true;
                        out.push_str(full.as_str());
                    }
                }
            }
        } else if let Some(bare) = caps.get(3) {
            let name = bare.as_str();
            match std::env::var(name) {
                Ok(resolved) if !resolved.is_empty() => {
                    referenced = true;
                    out.push_str(&resolved);
                }
                _ => {
                    missing = true;
                    out.push_str(full.as_str());
                }
            }
        }
        last = full.end();
    }
    out.push_str(&value[last..]);

    (referenced && !missing).then_some(out)
}

#[cfg(windows)]
fn windows_bash() -> Option<String> {
    for var in ["PROGRAMFILES", "PROGRAMFILES(X86)"] {
        if let Ok(root) = std::env::var(var) {
            let candidate = Path::new(&root).join("Git").join("bin").join("bash.exe");
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    which::which("bash.exe")
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

#[cfg(windows)]
fn run_cred_cmd_with_stdin(program: &str, args: &[&str], stdin_text: &str) -> Option<String> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_text.as_bytes());
    }
    let out_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf);
            buf
        })
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    }?;
    let raw = out_handle
        .and_then(|h| h.join().ok())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    if status.code() == Some(0) {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    } else {
        None
    }
}

fn run_cred_cmd(command: &str) -> Option<String> {
    #[cfg(windows)]
    {
        if let Some(bash) = windows_bash() {
            let low = bash.to_ascii_lowercase();
            let is_wsl = low.len() >= 2
                && low.as_bytes()[0].is_ascii_alphabetic()
                && low.as_bytes()[1] == b':'
                && (low[2..] == *"\\windows\\system32\\bash.exe"
                    || low[2..] == *"\\windows\\sysnative\\bash.exe");
            if is_wsl {
                if let Some(out) = run_cred_cmd_with_stdin(&bash, &["-s"], command) {
                    return Some(out);
                }
            } else {
                let argv = vec![bash, "-c".to_string(), command.to_string()];
                if let Some(res) = run_probe(&argv, 10, None) {
                    return (res.returncode == 0)
                        .then(|| res.stdout.trim().to_string())
                        .filter(|s| !s.is_empty());
                }
            }
        }
        let argv = vec!["cmd".to_string(), "/C".to_string(), command.to_string()];
        let res = run_probe(&argv, 10, None)?;
        (res.returncode == 0)
            .then(|| res.stdout.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(windows))]
    {
        let argv = vec!["/bin/sh".to_string(), "-c".to_string(), command.to_string()];
        let res = run_probe(&argv, 10, None)?;
        (res.returncode == 0)
            .then(|| res.stdout.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

fn resolve_cred_value(raw: &str, cache: &mut HashMap<String, Option<String>>) -> Option<String> {
    if let Some(cmd) = raw.strip_prefix('!') {
        if let Some(cached) = cache.get(cmd) {
            return cached.clone();
        }
        let resolved = run_cred_cmd(cmd);
        cache.insert(cmd.to_string(), resolved.clone());
        resolved
    } else {
        interpolate_pi_env(raw)
    }
}

fn resolve_entry_value(val: &mut Value, cache: &mut HashMap<String, Option<String>>) -> bool {
    let Some(raw) = val.as_str() else {
        return false;
    };
    let Some(resolved) = resolve_cred_value(raw, cache) else {
        return false;
    };
    *val = Value::String(escape_pi_literal(&resolved));
    true
}

fn resolve_string_map(
    tbl: &mut Map<String, Value>,
    cache: &mut HashMap<String, Option<String>>,
) -> bool {
    let mut changed = false;
    for val in tbl.values_mut() {
        if resolve_entry_value(val, cache) {
            changed = true;
        }
    }
    changed
}

fn resolve_headers_on_items(
    val: Option<&mut Value>,
    cache: &mut HashMap<String, Option<String>>,
) -> bool {
    let mut changed = false;
    let resolve_item = |item: &mut Value, cache: &mut HashMap<String, Option<String>>| -> bool {
        if let Some(Value::Object(hdrs)) = item.as_object_mut().and_then(|o| o.get_mut("headers")) {
            resolve_string_map(hdrs, cache)
        } else {
            false
        }
    };
    match val {
        Some(Value::Object(map)) => {
            for item in map.values_mut() {
                changed |= resolve_item(item, cache);
            }
        }
        Some(Value::Array(items)) => {
            for item in items.iter_mut() {
                changed |= resolve_item(item, cache);
            }
        }
        _ => {}
    }
    changed
}

/// Resolve host `!command` and `$NAME` values in seeded `models.json` (docs/adr/0040).
fn resolve_credentials(models_json: &Path, cache: &mut HashMap<String, Option<String>>) {
    let Some(mut models) = json_dict_file(models_json) else {
        return;
    };
    let mut changed = false;
    let resolve_provider =
        |prov: &mut Value, cache: &mut HashMap<String, Option<String>>| -> bool {
            let Some(obj) = prov.as_object_mut() else {
                return false;
            };
            let mut c = false;
            if let Some(api_key) = obj.get_mut("apiKey") {
                c |= resolve_entry_value(api_key, cache);
            }
            if let Some(Value::Object(hdrs)) = obj.get_mut("headers") {
                c |= resolve_string_map(hdrs, cache);
            }
            c |= resolve_headers_on_items(obj.get_mut("models"), cache);
            c |= resolve_headers_on_items(obj.get_mut("modelOverrides"), cache);
            c
        };

    match models.get_mut("providers") {
        Some(Value::Object(map)) => {
            for prov in map.values_mut() {
                changed |= resolve_provider(prov, cache);
            }
        }
        Some(Value::Array(items)) => {
            for prov in items.iter_mut() {
                changed |= resolve_provider(prov, cache);
            }
        }
        _ => {}
    }

    if changed {
        if let Ok(rendered) = serde_json::to_string_pretty(&Value::Object(models)) {
            let _ = write_private(models_json, &rendered);
        }
    }
}

/// Resolve host `!command` and `$NAME` values in user `mcp.json` servers.
fn resolve_mcp_credentials(
    mcp_json: &Path,
    skip: &BTreeSet<String>,
    cache: &mut HashMap<String, Option<String>>,
) {
    let Some(mut cfg) = json_dict_file(mcp_json) else {
        return;
    };
    let Some(Value::Object(srvs)) = cfg.get_mut("mcpServers") else {
        return;
    };
    let mut changed = false;
    for (name, srv) in srvs.iter_mut() {
        if skip.contains(name) {
            continue;
        }
        let Some(obj) = srv.as_object_mut() else {
            continue;
        };
        if obj.get("enabled") == Some(&Value::Bool(false))
            || obj.get("disabled") == Some(&Value::Bool(true))
        {
            continue;
        }
        for key in ["env", "headers"] {
            if let Some(Value::Object(tbl)) = obj.get_mut(key) {
                changed |= resolve_string_map(tbl, cache);
            }
        }
        if let Some(Value::Object(oauth)) = obj.get_mut("oauth") {
            if let Some(secret) = oauth.get_mut("clientSecret") {
                changed |= resolve_entry_value(secret, cache);
            }
        }
    }
    if changed {
        if let Ok(rendered) = serde_json::to_string_pretty(&Value::Object(cfg)) {
            let _ = write_private(mcp_json, &rendered);
        }
    }
}

struct PiHooks {
    model: Option<String>,
    effort: Option<String>,
}

impl PiHooks {
    fn argv(&self, cli: &str, prompt: &str, model: Option<&str>, flags: &[String]) -> Vec<String> {
        let mut cmd = vec![
            cli.to_string(),
            "--print".to_string(),
            "--mode".to_string(),
            "json".to_string(),
        ];
        cmd.extend(flags.iter().cloned());
        cmd.extend(default_model_flags(
            model,
            self.effort.as_deref(),
            "--thinking",
        ));
        cmd.push("--".to_string());
        cmd.push(prompt.to_string());
        cmd
    }

    fn read_stream(&self, proc: &ProcessResult, ctx: Option<&RunContext>) -> AgentReport {
        let servers: HashSet<String> = ctx
            .map(|c| pi_mcp_config().servers(&self.attempt_config_home(c)))
            .unwrap_or_default();
        let mut srvs: Vec<String> = servers.iter().cloned().collect();
        srvs.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let ordered: Vec<(String, String)> = srvs
            .into_iter()
            .map(|s| {
                let pfx = format!("mcp__{}__", sanitize_pi_server(&s));
                (s, pfx)
            })
            .collect();

        let norm_tool = |raw: Option<&Value>| -> Option<String> {
            let s = raw?.as_str()?;
            if s.is_empty() {
                return None;
            }
            for (srv, pfx) in &ordered {
                if let Some(rest) = s.strip_prefix(pfx.as_str()) {
                    return Some(mcp_tool_name("pi", srv, rest));
                }
            }
            Some(s.to_string())
        };

        let mut report = AgentReport::new();
        let mut usages: Vec<Map<String, Value>> = Vec::new();
        let mut pending: IndexMap<String, (Option<f64>, usize, bool)> = IndexMap::new();
        let mut intervals: Vec<(f64, f64)> = Vec::new();
        let mut native_top: Vec<f64> = Vec::new();
        let mut seen_top = false;

        for (ts, ev) in timed_stream_events(proc) {
            let ts_f = ts.and_then(finite_number);
            let etype = ev.get("type").and_then(Value::as_str);
            let is_top = is_falsy_json(ev.get("parentToolCallId"));

            match etype {
                Some("tool_execution_start") => {
                    let name = norm_tool(ev.get("toolName"));
                    let args = ev.get("args").and_then(Value::as_object).cloned();
                    let turn_idx = report.tool(name, args, None, None, None);
                    seen_top |= is_top;
                    if let Some(cid) = ev
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        pending
                            .entry(cid.to_string())
                            .or_insert((ts_f, turn_idx, is_top));
                    }
                }
                Some("tool_execution_end") => {
                    let out = match ev.get("result") {
                        Some(Value::Object(res)) => Some(flatten_text(res.get("content"))),
                        Some(Value::String(s)) => Some(s.clone()),
                        _ => None,
                    };
                    report.tool_result(out.as_deref(), norm_tool(ev.get("toolName")));
                    let native = ev
                        .get("durationMs")
                        .and_then(finite_number_json)
                        .and_then(|ms| valid_seconds(ms / 1000.0));
                    let entry = ev
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .and_then(|cid| pending.shift_remove(cid));
                    let (s, top) = match entry {
                        Some((s0, _, top0)) => (s0, top0 && is_top),
                        None => (None, is_top),
                    };
                    let live = match (s, ts_f) {
                        (Some(start), Some(now)) => valid_seconds(now - start),
                        _ => None,
                    };
                    if let Some((_, turn_idx, _)) = entry {
                        report.transcript[turn_idx].duration_seconds = native.or(live);
                    } else {
                        seen_top |= is_top;
                    }
                    if top {
                        if let Some(n) = native {
                            native_top.push(n);
                        }
                        if let Some(now) = ts_f {
                            if let Some(n) = native.filter(|_| s.is_none_or(|start| now <= start)) {
                                intervals.push((now - n, now));
                            } else if live.is_some() {
                                if let Some(start) = s {
                                    intervals.push((start, now));
                                }
                            }
                        }
                    }
                }
                Some("message_end") => {
                    let Some(msg) = ev.get("message").and_then(Value::as_object) else {
                        continue;
                    };
                    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                        continue;
                    }
                    if let Some(usage) = msg.get("usage").and_then(Value::as_object) {
                        usages.push(usage.clone());
                    }
                    if let Some(model) = qualified_model(
                        msg.get("provider").and_then(Value::as_str),
                        msg.get("model").and_then(Value::as_str),
                    ) {
                        report.resolved_model = Some(model);
                    }
                    if let Some(lvl) = msg
                        .get("thinkingLevel")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        report.resolved_effort = Some(lvl.to_string());
                    }
                    if msg.get("stopReason").and_then(Value::as_str) == Some("error") {
                        if let Some(err) = msg.get("errorMessage").and_then(Value::as_str) {
                            let head = err
                                .split_once("; stack=")
                                .map(|(h, _)| h)
                                .unwrap_or(err)
                                .trim();
                            report.cli_errors.push(head.to_string());
                        }
                    }
                    let text = flatten_text(msg.get("content"));
                    if !text.is_empty() {
                        report.say(text);
                    }
                }
                _ => {}
            }
        }

        if proc.timed_out {
            if let Some(end) = proc.end_monotonic.and_then(finite_number) {
                for (_, (s, turn_idx, top)) in pending {
                    if let Some(start) = s {
                        if end >= start {
                            report.transcript[turn_idx].duration_seconds =
                                valid_seconds(end - start);
                            if top {
                                intervals.push((start, end));
                            }
                        }
                    }
                }
            }
        }

        if !intervals.is_empty() {
            report.set_tool_seconds(Some(merge_intervals(intervals)));
        } else if !native_top.is_empty() {
            report.set_tool_seconds(Some(native_top.into_iter().sum()));
        } else if !seen_top && proc.stdout_lines.is_some() && !report.transcript.is_empty() {
            report.set_tool_seconds(Some(0.0));
        }

        if !usages.is_empty() {
            // pi's input is non-cached; cacheRead/cacheWrite are disjoint.
            report.usage = sum_usage(
                &usages,
                "input",
                &["output"],
                (Some("cacheRead"), Some("cacheWrite")),
                None,
                false,
            );
        }

        if ctx.is_some() {
            let mut srv_list: Vec<String> = servers.into_iter().collect();
            srv_list.sort();
            report.mcp_servers = Some(srv_list);
        }

        report
    }
}

impl CliHarnessHooks for PiHooks {
    fn name(&self) -> &str {
        "pi"
    }

    fn config_home(&self) -> &str {
        ".pi/agent"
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

    fn signs_in_to_mcp(&self, ctx: &RunContext) -> bool {
        ctx.user_customizations // copies the user's mcp-auth.json into the attempt
    }

    fn cli_config(&self) -> Option<CliConfig> {
        Some(pi_mcp_config())
    }

    fn user_rules(&self) -> &[&str] {
        USER_RULES
    }

    fn user_settings_files(&self) -> &[&str] {
        USER_SETTINGS_FILES
    }

    fn seed_names(&self) -> &[&str] {
        SEED_NAMES
    }

    fn seed_files(&self, ctx: &RunContext) -> Vec<PathBuf> {
        let home = self.attempt_config_home(ctx);
        let mut files: Vec<PathBuf> = self.seed_names().iter().map(|n| home.join(n)).collect();
        if ctx.user_customizations {
            files.push(home.join("mcp-auth.json"));
        }
        files
    }

    fn config_home_env(&self) -> Option<&str> {
        Some(PI_CODING_AGENT_DIR)
    }

    fn cli_name(&self) -> Option<&str> {
        Some("pi")
    }

    fn cli_path_env_var(&self) -> Option<&str> {
        Some("PI_CLI_PATH")
    }

    fn cli_unavailable_message(&self) -> Option<&str> {
        Some(CLI_UNAVAILABLE_MESSAGE)
    }

    fn model_error(&self) -> Option<(&str, &str, &str)> {
        Some((
            r"^Error: Model [^\n]*not found[^\n]*",
            "pi cannot run the requested model.",
            "Run `pi --list-models` and pass `--model pi:<model>`, then retry.",
        ))
    }

    fn session_format(&self) -> Option<Box<dyn SessionFormat>> {
        Some(Box::new(PiSessionFormat))
    }

    fn config_signals(&self) -> Vec<ConfigSignal> {
        vec![
            ConfigSignal::regex(
                r"(?:no|missing|set an) api key|no credentials|(?:no|unknown) provider|provider.*api key|api key.*provider",
                PROVIDER_DIAGNOSIS,
                false,
            ),
            ConfigSignal::regex(
                format!("{AUTH_MARKERS}|oauth refresh failed|invalid_grant|refresh token"),
                AUTH_DIAGNOSIS,
                true,
            ),
        ]
    }

    fn prepare(&self, ctx: &RunContext) -> Result<(), HarnessError> {
        let home = self.attempt_config_home(ctx);
        let settings_cfg = pi_settings_config();
        let real_settings = self.user_path(&home.join(&settings_cfg.path), ctx);
        settings_cfg.write(ctx, &home, self.name(), &real_settings)?;

        let mut cred_cache = HashMap::new();
        resolve_credentials(&home.join("models.json"), &mut cred_cache);
        if ctx.user_customizations {
            resolve_mcp_credentials(&home.join("mcp.json"), &ctx.spec_mcp_names, &mut cred_cache);
        }
        Ok(())
    }

    fn command(
        &self,
        ctx: &RunContext,
        planted: Option<&PlantedSession>,
    ) -> Result<CommandSpec, HarnessError> {
        let cli = resolve_cli(self, false)?;
        let mut flags = match planted {
            Some(p) => vec![
                "--session".to_string(),
                p.path.to_string_lossy().into_owned(),
            ],
            None => vec!["--no-session".to_string()],
        };
        flags.push("--approve".to_string());
        let argv = self.argv(&cli, &ctx.prompt, ctx.model.as_deref(), &flags);
        Ok(CommandSpec::new(argv))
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
        let mut flags = Vec::with_capacity(JUDGE_FLAGS.len() + 1);
        flags.push("--no-session".to_string());
        flags.extend(JUDGE_FLAGS.iter().map(|s| (*s).to_string()));
        let argv = self.argv(&cli, prompt, model, &flags);
        Ok(PromptCall::new(argv))
    }

    fn read_prompt(&self, proc: &ProcessResult) -> AgentReport {
        self.read_stream(proc, None)
    }
}

/// CLI-subprocess backend for the `pi` coding agent (docs/adr/0013, 0049).
pub struct PiHarness(CliHarness<PiHooks>);

impl PiHarness {
    pub fn new(model: Option<&str>, effort: Option<&str>) -> Self {
        Self(CliHarness::new(PiHooks {
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
        }))
    }
}

impl HarnessBackend for PiHarness {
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
    use crate::base::classify_refusal;
    use caliper_core::RefusalKind;
    use serde_json::json;

    fn pi_ev(kind: &str, cid: &str, tool: &str, parent: Option<&str>, extra: Value) -> Value {
        let mut obj = Map::new();
        obj.insert("type".to_string(), json!(format!("tool_execution_{kind}")));
        obj.insert("toolCallId".to_string(), json!(cid));
        obj.insert("toolName".to_string(), json!(tool));
        if kind == "start" {
            obj.insert("args".to_string(), json!({}));
        } else {
            obj.insert("result".to_string(), json!("ok"));
        }
        if let Some(p) = parent {
            obj.insert("parentToolCallId".to_string(), json!(p));
        }
        if let Value::Object(m) = extra {
            for (k, v) in m {
                obj.insert(k, v);
            }
        }
        Value::Object(obj)
    }

    fn pi_msg_end(text: &str) -> Value {
        json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "provider": "openai-codex",
                "model": "gpt-6-luna",
                "thinkingLevel": "medium",
                "content": [{"type": "text", "text": text}]
            }
        })
    }

    fn dummy_ctx() -> RunContext {
        RunContext {
            task_id: "t1".to_string(),
            attempt: 1,
            prompt: "p".to_string(),
            skill_refs: Vec::new(),
            model: None,
            timeout: 30,
            isolated_home: "/tmp/pi-unit-nonexistent".to_string(),
            workdir: "/tmp".to_string(),
            extra_path: Vec::new(),
            forbidden_files: Vec::new(),
            mcp_servers: None,
            user_customizations: false,
            spec_mcp_names: BTreeSet::new(),
            spec_skill_names: BTreeSet::new(),
            history: None,
        }
    }

    fn timed_proc(
        entries: Vec<(f64, Value)>,
        timed_out: bool,
        end_monotonic: Option<f64>,
        returncode: i32,
    ) -> ProcessResult {
        let lines: Vec<(f64, String)> = entries
            .into_iter()
            .map(|(ts, v)| {
                let s = match v {
                    Value::String(raw) => raw,
                    other => serde_json::to_string(&other).unwrap(),
                };
                (ts, s)
            })
            .collect();
        let stdout = lines
            .iter()
            .map(|(_, s)| s.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        ProcessResult {
            stdout,
            stderr: String::new(),
            returncode,
            timed_out,
            cancelled: false,
            stdout_lines: Some(lines),
            end_monotonic,
        }
    }

    fn offline_proc(entries: Vec<Value>) -> ProcessResult {
        let stdout = entries
            .into_iter()
            .map(|v| serde_json::to_string(&v).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        ProcessResult {
            stdout,
            stderr: String::new(),
            returncode: 0,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        }
    }

    fn durs(report: &AgentReport) -> Vec<Option<f64>> {
        report
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .map(|t| t.duration_seconds)
            .collect()
    }

    fn assert_approx(actual: Option<f64>, expected: f64) {
        let v = actual.expect("expected Some(f64)");
        assert!((v - expected).abs() < 1e-6, "expected ~{expected}, got {v}");
    }

    #[test]
    fn escape_and_env_interpolation_rules() {
        assert_eq!(escape_pi_literal("p$ss$WORD"), "p$$ss$$WORD");
        assert_eq!(escape_pi_literal("!x"), "$!x");
        assert_eq!(escape_pi_literal("!$x"), "$!$$x");
        assert_eq!(escape_pi_literal("plain"), "plain");

        assert_eq!(interpolate_pi_env("sk-abc$"), None);
        assert_eq!(interpolate_pi_env("a$$b$!c"), None);
        assert_eq!(interpolate_pi_env("${bad-name}"), None);
    }

    #[test]
    fn tool_time_live_sequential_and_parallel_union() {
        let hooks = PiHooks {
            model: None,
            effort: None,
        };
        let ctx = dummy_ctx();

        let seq = hooks.read(
            &timed_proc(
                vec![
                    (10.0, pi_ev("start", "c1", "bash", None, json!({}))),
                    (
                        12.0,
                        pi_ev("end", "c1", "bash", None, json!({"durationMs": 1950})),
                    ),
                    (13.0, pi_ev("start", "c2", "read", None, json!({}))),
                    (
                        15.5,
                        pi_ev("end", "c2", "read", None, json!({"durationMs": 2480})),
                    ),
                    (16.0, pi_msg_end("done")),
                ],
                false,
                None,
                0,
            ),
            &ctx,
        );
        let ds = durs(&seq);
        assert_eq!(ds.len(), 2);
        assert_approx(ds[0], 1.95);
        assert_approx(ds[1], 2.48);
        assert_approx(seq.tool_seconds, 4.5);

        let par = hooks.read(
            &timed_proc(
                vec![
                    (10.0, pi_ev("start", "p1", "bash", None, json!({}))),
                    (10.5, pi_ev("start", "p2", "read", None, json!({}))),
                    (
                        13.0,
                        pi_ev("end", "p2", "read", None, json!({"durationMs": 2400})),
                    ),
                    (
                        14.0,
                        pi_ev("end", "p1", "bash", None, json!({"durationMs": 3900})),
                    ),
                ],
                false,
                None,
                0,
            ),
            &ctx,
        );
        let pds = durs(&par);
        assert_approx(pds[0], 3.9);
        assert_approx(pds[1], 2.4);
        assert_approx(par.tool_seconds, 4.0);
    }

    #[test]
    fn tool_time_excludes_nested_parent_tool_call_id() {
        let hooks = PiHooks {
            model: None,
            effort: None,
        };
        let ctx = dummy_ctx();
        let events = vec![
            (10.0, pi_ev("start", "c1", "codemode", None, json!({}))),
            (
                11.0,
                pi_ev("start", "c1/1", "mcp__e__w", Some("c1"), json!({})),
            ),
            (
                14.0,
                pi_ev(
                    "end",
                    "c1/1",
                    "mcp__e__w",
                    Some("c1"),
                    json!({"durationMs": 3000}),
                ),
            ),
            (
                15.0,
                pi_ev("end", "c1", "codemode", None, json!({"durationMs": 5000})),
            ),
            (15.5, pi_msg_end("ok")),
        ];
        let offline: Vec<Value> = events.iter().map(|(_, v)| v.clone()).collect();

        for rep in [
            hooks.read(&timed_proc(events, false, None, 0), &ctx),
            hooks.read(&offline_proc(offline), &ctx),
        ] {
            let ds = durs(&rep);
            assert_approx(ds[0], 5.0);
            assert_approx(ds[1], 3.0);
            assert_approx(rep.tool_seconds, 5.0);
        }
    }

    #[test]
    fn tool_time_rescues_same_chunk_and_end_only_duration_ms() {
        let hooks = PiHooks {
            model: None,
            effort: None,
        };
        let ctx = dummy_ctx();
        let rep = hooks.read(
            &timed_proc(
                vec![
                    (10.0, pi_ev("start", "c1", "bash", None, json!({}))),
                    (
                        10.0,
                        pi_ev("end", "c1", "bash", None, json!({"durationMs": 450})),
                    ),
                    (
                        15.0,
                        pi_ev(
                            "end",
                            "c_end_only",
                            "read",
                            None,
                            json!({"durationMs": 300}),
                        ),
                    ),
                ],
                false,
                None,
                0,
            ),
            &ctx,
        );
        let ds = durs(&rep);
        assert_eq!(ds.len(), 1);
        assert_approx(ds[0], 0.45);
        assert_approx(rep.tool_seconds, 0.75);
    }

    #[test]
    fn tool_time_offline_duration_ms_legacy_and_timeout_close() {
        let hooks = PiHooks {
            model: None,
            effort: None,
        };
        let ctx = dummy_ctx();

        let modern = hooks.read(
            &offline_proc(vec![
                pi_ev("start", "c1", "bash", None, json!({})),
                pi_ev("end", "c1", "bash", None, json!({"durationMs": 1200})),
                pi_ev("start", "c2", "read", None, json!({})),
                pi_ev("end", "c2", "read", None, json!({"durationMs": 800})),
            ]),
            &ctx,
        );
        assert_approx(modern.tool_seconds, 2.0);
        let mds = durs(&modern);
        assert_approx(mds[0], 1.2);
        assert_approx(mds[1], 0.8);

        let legacy_off = hooks.read(
            &offline_proc(vec![
                pi_ev("start", "c1", "bash", None, json!({})),
                pi_ev("end", "c1", "bash", None, json!({})),
            ]),
            &ctx,
        );
        assert_eq!(legacy_off.tool_seconds, None);
        assert_eq!(durs(&legacy_off), vec![None]);

        let legacy_live = hooks.read(
            &timed_proc(
                vec![
                    (10.0, pi_ev("start", "c1", "bash", None, json!({}))),
                    (12.5, pi_ev("end", "c1", "bash", None, json!({}))),
                ],
                false,
                None,
                0,
            ),
            &ctx,
        );
        assert_approx(legacy_live.tool_seconds, 2.5);

        let hung = hooks.read(
            &timed_proc(
                vec![
                    (10.0, pi_ev("start", "c1", "bash", None, json!({}))),
                    (11.5, pi_ev("end", "c1", "bash", None, json!({}))),
                    (13.0, pi_ev("start", "c2", "codemode", None, json!({}))),
                    (14.0, pi_ev("start", "c2/1", "bash", Some("c2"), json!({}))),
                ],
                true,
                Some(20.0),
                124,
            ),
            &ctx,
        );
        let hds = durs(&hung);
        assert_approx(hds[0], 1.5);
        assert_approx(hds[1], 7.0);
        assert_approx(hds[2], 6.0);
        assert_approx(hung.tool_seconds, 8.5);
    }

    #[test]
    fn tool_time_zero_tool_untimed_and_edge_cases() {
        let hooks = PiHooks {
            model: None,
            effort: None,
        };
        let ctx = dummy_ctx();
        let msg = pi_msg_end("done");

        assert_eq!(
            hooks
                .read(&timed_proc(vec![(1.0, msg.clone())], false, None, 0), &ctx)
                .tool_seconds,
            Some(0.0)
        );
        assert_eq!(
            hooks
                .read(
                    &timed_proc(vec![(1.0, json!("not-json"))], false, None, 1),
                    &ctx
                )
                .tool_seconds,
            None
        );
        assert_eq!(
            hooks.read(&offline_proc(vec![msg]), &ctx).tool_seconds,
            None
        );

        let edge = hooks.read(
            &timed_proc(
                vec![
                    (10.0, pi_ev("start", "c1", "bash", None, json!({}))),
                    (12.0, pi_ev("start", "c1", "bash", None, json!({}))),
                    (13.5, pi_ev("end", "c1", "bash", None, json!({}))),
                    (f64::NAN, pi_ev("start", "c_bad", "read", None, json!({}))),
                    (15.0, pi_ev("end", "c_bad", "read", None, json!({}))),
                ],
                false,
                None,
                0,
            ),
            &ctx,
        );
        let eds = durs(&edge);
        assert_eq!(eds.len(), 3);
        assert_approx(eds[0], 3.5);
        assert_eq!(eds[1], None);
        assert_eq!(eds[2], None);
        assert_approx(edge.tool_seconds, 3.5);
    }

    #[test]
    fn cap_or_throttle_beats_auth_refusal_on_errored_stream() {
        let hooks = PiHooks {
            model: None,
            effort: None,
        };
        let ctx = dummy_ctx();
        for (msg, expected_kind) in [
            (
                "You have reached your subscription usage limit. Try again at 4pm.",
                RefusalKind::SpendingCap,
            ),
            (
                "429 rate_limit_error: authentication rate limit exceeded",
                RefusalKind::Throttle,
            ),
            ("529 overloaded_error: Overloaded", RefusalKind::Throttle),
        ] {
            let ev = json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [],
                    "stopReason": "error",
                    "errorMessage": msg,
                }
            });
            let proc = offline_proc(vec![ev]);
            let rep = hooks.read(&proc, &ctx);
            let refusal = classify_refusal(&hooks, &proc, &rep, None).expect("refusal");
            assert_eq!(refusal.kind, expected_kind);
        }
    }
}
