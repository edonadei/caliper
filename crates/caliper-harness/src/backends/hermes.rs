//! Hermes CLI harness backend (docs/adr/0005, 0013, 0018, 0020, 0028, 0030, 0036, 0037, 0043, 0050).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use caliper_core::{
    finite_number_json, json_dict, last_assistant, mcp_tool_name, merge_intervals, valid_seconds,
    AttemptResult, ConfigSignal, ConversationTurn, ProcessResult, PromptResult, RunContext,
    AUTH_MARKERS,
};
use regex::Regex;
use serde_json::{Map, Value};

use crate::base::{
    default_cli_text, default_model_flags, env_dir, isolated_env, resolve_cli, stream_events,
    sum_usage, AgentReport, CliHarness, CliHarnessHooks, CommandSpec, HarnessBackend, HarnessError,
    PromptCall, ScopeGuard, StderrMode,
};
use crate::cli_config::{CliConfig, Codec};
use crate::history::PlantedSession;
use crate::path_util::home_dir;

const ATTEMPT_MARKER: &str = ".caliper-attempt";

const HISTORY_UNSUPPORTED_HINT: &str =
    "Hermes cannot resume planted turns faithfully: its session import drops \
     tool calls and output. Use --model claude-code, --model codex, --model pi \
     or --model opencode, or remove history:.";

const CONN_KEYS: &[&str] = &[
    "model",
    "provider",
    "providers",
    "custom_providers",
    "terminal",
];

fn sanitize_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9_]").expect("valid hermes sanitize regex"))
}

/// Neutralizes MCP servers when isolated (docs/adr/0005, 0028); standalone gateway on Windows (0037).
fn hermes_config() -> CliConfig {
    CliConfig::new("config.yaml", Codec::Yaml, CONN_KEYS.iter().copied()).with_pinned(|| {
        if cfg!(windows) {
            let mut gw = Map::new();
            gw.insert("standalone".to_string(), Value::Bool(true));
            let mut out = Map::new();
            out.insert("gateway".to_string(), Value::Object(gw));
            out
        } else {
            Map::new()
        }
    })
}

/// Default hermes home: `%LOCALAPPDATA%\hermes` on Windows, `~/.hermes` elsewhere.
pub(crate) fn user_hermes_home() -> PathBuf {
    if cfg!(windows) {
        env_dir("LOCALAPPDATA", "AppData/Local").join("hermes")
    } else {
        home_dir().join(".hermes")
    }
}

fn hermes_signal(markers: &str, head: &str, fix: &str, login: bool) -> ConfigSignal {
    let msg = format!(
        "{head}\n\nCaliper reuses `$HERMES_HOME` (else `~/.hermes`) and runs `hermes -z`. \
         The hermes CLI returned:\n  {{text}}\n\n{fix}, verify `hermes -z 'Reply OK'` \
         works in your normal shell, then rerun caliper."
    );
    ConfigSignal::regex(markers, msg, login)
}

fn load_export(stdout: &str) -> Option<Map<String, Value>> {
    let stripped = stdout.trim();
    if stripped.is_empty() {
        return None;
    }
    json_dict(stripped).or_else(|| {
        stream_events(stripped)
            .into_iter()
            .find(|obj| obj.contains_key("messages"))
    })
}

fn parse_tool_args(raw: Option<&Value>) -> Option<Map<String, Value>> {
    match raw {
        Some(Value::Object(m)) => Some(m.clone()),
        Some(Value::String(s)) if !s.trim().is_empty() => json_dict(s).or_else(|| {
            let mut m = Map::new();
            m.insert("raw".to_string(), Value::String(s.clone()));
            Some(m)
        }),
        _ => None,
    }
}

/// Expand Hermes' deferred `tool_call` bridge into its inner calls (docs/adr/0043).
fn unwrap_tool_call(
    args: Option<&Map<String, Value>>,
) -> Vec<(String, Option<Map<String, Value>>)> {
    let Some(args) = args else {
        return Vec::new();
    };
    let raw_calls = match args.get("calls") {
        None | Some(Value::Null) => {
            if let Some(inner) = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return vec![(inner.to_string(), parse_tool_args(args.get("arguments")))];
            }
            return Vec::new();
        }
        Some(val) => val,
    };

    let parsed_storage;
    let calls_val = match raw_calls {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(v) => {
                parsed_storage = v;
                &parsed_storage
            }
            Err(_) => return Vec::new(),
        },
        other => other,
    };

    let entries: Vec<&Value> = match calls_val {
        Value::Object(_) => vec![calls_val],
        Value::Array(arr) if !arr.is_empty() => arr.iter().collect(),
        _ => return Vec::new(),
    };

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            return Vec::new();
        };
        let Some(inner) = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Vec::new();
        };
        out.push((inner.to_string(), parse_tool_args(obj.get("arguments"))));
    }
    out
}

/// Longest-first `(wire_prefix, declared_server)` pairs for sanitized server names.
fn mcp_name_prefixes(servers: &[String]) -> Vec<(String, String)> {
    let re = sanitize_re();
    let unique: BTreeSet<&str> = servers.iter().map(String::as_str).collect();
    let mut ordered: Vec<&str> = unique.into_iter().collect();
    ordered.sort_by(|a, b| {
        let a_changed = re.replace_all(a, "_") != *a;
        let b_changed = re.replace_all(b, "_") != *b;
        b.len()
            .cmp(&a.len())
            .then_with(|| a_changed.cmp(&b_changed))
            .then_with(|| a.cmp(b))
    });
    let pairs: Vec<(String, String)> = ordered
        .into_iter()
        .map(|srv| {
            let san = re.replace_all(srv, "_");
            (format!("mcp__{san}__"), srv.to_string())
        })
        .collect();
    if pairs
        .iter()
        .any(|(pfx, srv)| pfx != &format!("mcp__{srv}__"))
    {
        pairs
    } else {
        Vec::new()
    }
}

fn normalize_mcp_name(name: &str, prefixes: &[(String, String)]) -> String {
    for (pfx, srv) in prefixes {
        if let Some(rest) = name.strip_prefix(pfx.as_str()) {
            return mcp_tool_name("hermes", srv, rest);
        }
    }
    name.to_string()
}

fn read_turns(record: &Map<String, Value>, report: &mut AgentReport, servers: &[String]) -> bool {
    let prefixes = mcp_name_prefixes(servers);
    // Gate on incremental persistence; legacy exports batch-flush (docs/adr/0050).
    let timed = record
        .get("timings")
        .and_then(Value::as_object)
        .and_then(|t| t.get("available"))
        == Some(&Value::Bool(true));

    let mut intervals: Vec<(f64, f64)> = Vec::new();
    let mut round_turns: Vec<usize> = Vec::new();
    let mut round_ends: Vec<f64> = Vec::new();
    let mut round_start: Option<f64> = None;
    let mut seen_tool = false;

    let close_round = |report: &mut AgentReport,
                       intervals: &mut Vec<(f64, f64)>,
                       round_turns: &mut Vec<usize>,
                       round_ends: &mut Vec<f64>,
                       round_start: &mut Option<f64>| {
        if let Some(start) = *round_start {
            if let Some(&hi) = round_ends.iter().max_by(|a, b| a.total_cmp(b)) {
                if let Some(dur) = valid_seconds(hi - start) {
                    intervals.push((start, hi));
                    if round_turns.len() == 1 && round_ends.len() == 1 {
                        report.transcript[round_turns[0]].duration_seconds = Some(dur);
                    }
                }
            }
        }
        *round_start = None;
        round_turns.clear();
        round_ends.clear();
    };

    let Some(messages) = record.get("messages").and_then(Value::as_array) else {
        return false;
    };

    for msg_val in messages {
        let Some(msg) = msg_val.as_object() else {
            continue;
        };
        let role = msg.get("role").and_then(Value::as_str);
        let text = msg.get("content").and_then(Value::as_str).unwrap_or("");
        if timed && matches!(role, Some("assistant" | "user")) {
            close_round(
                report,
                &mut intervals,
                &mut round_turns,
                &mut round_ends,
                &mut round_start,
            );
        }
        match role {
            Some("assistant") => {
                if !text.trim().is_empty() {
                    report.say(text);
                }
                if let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) {
                    for call in tool_calls {
                        let Some(fn_obj) = call
                            .as_object()
                            .and_then(|c| c.get("function"))
                            .and_then(Value::as_object)
                        else {
                            continue;
                        };
                        let name = fn_obj
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("tool");
                        let args = parse_tool_args(fn_obj.get("arguments"));
                        let unwrapped = if name == "tool_call" {
                            unwrap_tool_call(args.as_ref())
                        } else {
                            Vec::new()
                        };
                        let emitted = if unwrapped.is_empty() {
                            vec![(name.to_string(), args)]
                        } else {
                            unwrapped
                        };
                        for (tool_name, tool_args) in emitted {
                            let idx = report.tool(
                                Some(normalize_mcp_name(&tool_name, &prefixes)),
                                tool_args,
                                None,
                                None,
                                None,
                            );
                            if timed {
                                round_turns.push(idx);
                            }
                        }
                    }
                }
                if !round_turns.is_empty() {
                    seen_tool = true;
                    round_start = msg.get("timestamp").and_then(finite_number_json);
                }
            }
            Some("tool") => {
                let tname = msg
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .map(|n| normalize_mcp_name(n, &prefixes));
                report.tool_result(Some(text), tname);
                if timed && !round_turns.is_empty() {
                    if let Some(ts) = msg.get("timestamp").and_then(finite_number_json) {
                        round_ends.push(ts);
                    }
                }
            }
            Some("user") if !text.trim().is_empty() => {
                report.transcript.push(ConversationTurn::new("user", text));
            }
            _ => {}
        }
    }

    if timed {
        close_round(
            report,
            &mut intervals,
            &mut round_turns,
            &mut round_ends,
            &mut round_start,
        );
        if !intervals.is_empty() {
            report.set_tool_seconds(Some(merge_intervals(intervals)));
        } else if !seen_tool && report.transcript.iter().any(|t| t.role != "user") {
            report.set_tool_seconds(Some(0.0));
        }
    }

    !report.transcript.is_empty()
}

/// Remove free entries; keep `.caliper-attempt` while any file remains locked (docs/adr/0037).
#[allow(
    dead_code,
    reason = "used on Windows attempt-home cleanup path (docs/adr/0037)"
)]
fn remove_attempt_home(home: &Path) {
    let Ok(entries) = fs::read_dir(home) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name() == ATTEMPT_MARKER {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
    if let Ok(entries) = fs::read_dir(home) {
        let names: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        if names.len() == 1 && names[0] == ATTEMPT_MARKER {
            let _ = fs::remove_file(home.join(ATTEMPT_MARKER));
            let _ = fs::remove_dir(home);
        }
    }
}

/// Sweep stale `caliper-*` attempt profiles older than `max_age` carrying `.caliper-attempt`.
#[allow(
    dead_code,
    reason = "used on Windows stale-profile sweep path (docs/adr/0037)"
)]
fn sweep_stale_profiles(profiles: &Path, max_age: Duration) {
    let cutoff = SystemTime::now().checked_sub(max_age);
    let Ok(entries) = fs::read_dir(profiles) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("caliper-") {
            continue;
        }
        let leftover = entry.path();
        let marker = leftover.join(ATTEMPT_MARKER);
        if !marker.is_file() {
            continue;
        }
        let Ok(meta) = fs::metadata(&leftover) else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if cutoff.is_some_and(|limit| modified < limit) {
            remove_attempt_home(&leftover);
        }
    }
}

struct HermesHooks {
    model: Option<String>,
    effort: Option<String>,
}

impl HermesHooks {
    fn new(model: Option<&str>, effort: Option<&str>) -> Self {
        Self {
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
        }
    }
}

impl CliHarnessHooks for HermesHooks {
    fn name(&self) -> &str {
        "hermes"
    }

    fn config_home(&self) -> &str {
        ".hermes"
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

    fn history_unsupported_hint(&self) -> Option<&str> {
        Some(HISTORY_UNSUPPORTED_HINT)
    }

    fn cli_config(&self) -> Option<CliConfig> {
        Some(hermes_config())
    }

    fn config_home_env(&self) -> Option<&str> {
        Some("HERMES_HOME")
    }

    // Auth only; omit SOUL.md/MEMORY.md to normalize hermes (docs/adr/0005).
    fn seed_names(&self) -> &[&str] {
        &["auth.json", ".env"]
    }

    fn user_settings_files(&self) -> &[&str] {
        &["config.yaml"]
    }

    fn bundled_manifest(&self) -> Option<&str> {
        Some(".bundled_manifest")
    }

    fn stderr_mode(&self) -> StderrMode {
        StderrMode::NonZero
    }

    fn cli_name(&self) -> Option<&str> {
        Some("hermes")
    }

    fn cli_path_env_var(&self) -> Option<&str> {
        Some("HERMES_CLI_PATH")
    }

    fn login_args(&self) -> &[&str] {
        &["model"]
    }

    fn cli_unavailable_message(&self) -> Option<&str> {
        Some(
            "hermes CLI is not available for the `hermes` backend.\n\n\
             Install Hermes (`curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash`) \
             and authenticate (`hermes auth add <provider>` or `hermes model`), or set \
             `HERMES_CLI_PATH`, then rerun caliper.",
        )
    }

    fn cli_version_timeout(&self) -> u64 {
        15
    }

    fn activation_tool_names(&self) -> HashSet<String> {
        HashSet::from(["skill_view".to_string()])
    }

    fn config_signals(&self) -> Vec<ConfigSignal> {
        vec![
            hermes_signal(
                r"no access token found|nous portal login|relogin|no (?:active|default) model|no model selected|no anthropic credentials found",
                "hermes has no usable model/provider configured.",
                "Pick and authenticate a provider with `{login}` (or pass `--model hermes:<model>`)",
                true,
            ),
            // Bare "quota" is left to spending-cap handling (docs/adr/0030).
            hermes_signal(
                r"(?:no|missing) api key|no credentials|auth is missing|access_token|out of extra usage|(?:insufficient|no) credits",
                "hermes cannot run with the current provider/credential configuration.",
                "Point `config.yaml` at a funded provider",
                false,
            ),
            hermes_signal(
                AUTH_MARKERS,
                "hermes cannot run with the current authentication configuration.",
                "Authenticate via `hermes auth add <provider>` or `{login}`",
                true,
            ),
        ]
    }

    fn model_error_on_zero(&self) -> bool {
        true
    }

    fn model_error(&self) -> Option<(&str, &str, &str)> {
        Some((
            r"(?s)\A(?=.*model)(?=.*(?:404|not found|does not exist|unknown model|invalid model|not supported|not available|unsupported)).{1,500}",
            "hermes could not run the requested model.",
            "Check `--model hermes:<provider>/<model>` (`hermes -z 'Reply OK' --model <model>`), \
             then rerun caliper.",
        ))
    }

    fn user_config_home(&self) -> PathBuf {
        self.selected_config_home().unwrap_or_else(user_hermes_home)
    }

    fn attempt_scope(&self, _ctx: &RunContext) -> Result<ScopeGuard, HarnessError> {
        #[cfg(not(windows))]
        {
            Ok(ScopeGuard::noop())
        }
        #[cfg(windows)]
        {
            use crate::base::{cli_path, execute_subprocess};
            use std::process::Command;
            use uuid::Uuid;

            let profiles = user_hermes_home().join("profiles");
            fs::create_dir_all(&profiles).map_err(|e| {
                HarnessError::config(format!(
                    "failed to create hermes profiles dir {}: {e}",
                    profiles.display()
                ))
            })?;
            sweep_stale_profiles(&profiles, Duration::from_secs(86_400));

            let home = profiles.join(format!("caliper-{}", Uuid::new_v4().simple()));
            fs::create_dir(&home).map_err(|e| {
                HarnessError::config(format!(
                    "failed to create hermes attempt profile {}: {e}",
                    home.display()
                ))
            })?;
            let link = self.attempt_config_home(_ctx);

            let setup = (|| -> Result<(), String> {
                fs::write(home.join(ATTEMPT_MARKER), "").map_err(|e| e.to_string())?;
                let pinned = (hermes_config().pinned)();
                let rendered = Codec::Yaml.dumps(&pinned)?;
                fs::write(home.join("config.yaml"), rendered).map_err(|e| e.to_string())?;
                if let Some(parent) = link.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let status = Command::new("cmd")
                    .args([
                        "/C",
                        "mklink",
                        "/J",
                        &link.to_string_lossy(),
                        &home.to_string_lossy(),
                    ])
                    .status()
                    .map_err(|e| e.to_string())?;
                if !status.success() {
                    return Err(format!("mklink /J failed with {status}"));
                }
                Ok(())
            })();
            if let Err(err) = setup {
                let _ = fs::remove_dir_all(&home);
                return Err(HarnessError::config(format!(
                    "failed to prepare Windows hermes attempt home: {err}"
                )));
            }

            let cli_opt = cli_path(self);
            let env_opt = self.environment(_ctx).ok();
            let workdir = PathBuf::from(&_ctx.workdir);
            let home_for_drop = home;
            let link_for_drop = link;

            Ok(ScopeGuard::new(move || {
                if home_for_drop.join("gateway.lock").exists() {
                    if let (Some(cli), Some(env)) = (cli_opt, env_opt) {
                        let stop = vec![cli, "gateway".to_string(), "stop".to_string()];
                        let _ = execute_subprocess("hermes", &stop, &env, &workdir, 30, None);
                    }
                }
                if fs::symlink_metadata(&link_for_drop).is_ok() {
                    let _ = fs::remove_dir(&link_for_drop);
                }
                remove_attempt_home(&home_for_drop);
            }))
        }
    }

    fn command(
        &self,
        ctx: &RunContext,
        _planted: Option<&PlantedSession>,
    ) -> Result<CommandSpec, HarnessError> {
        // Run oneshot to stderr, then export JSONL session to stdout (docs/adr/0013).
        let mut flags = String::new();
        if ctx.model.as_deref().is_some_and(|s| !s.is_empty()) {
            flags.push_str(r#" --model "$CALIPER_MODEL""#);
        }
        if self.effort.as_deref().is_some_and(|s| !s.is_empty()) {
            flags.push_str(r#" --reasoning "$CALIPER_EFFORT""#);
        }
        // Attach `--oneshot=` for leading-dash prompts so argparse does not read them as flags.
        let oneshot = if ctx.prompt.starts_with('-') {
            r#""--oneshot=$CALIPER_PROMPT""#
        } else {
            r#"-z "$CALIPER_PROMPT""#
        };
        // Unwrap `.cmd`/`.bat` shims on Windows so multi-line prompts bypass `cmd.exe`.
        #[cfg(windows)]
        let (invoker, mut extra_args) = {
            let cli = resolve_cli(self, false)?;
            let env_map = isolated_env(self, ctx, None);
            match crate::base::unwrap_cmd_shim(Path::new(&cli), &env_map, Path::new(&ctx.workdir)) {
                Some((exe, mut prefix)) => {
                    let mut args = vec!["hermes".to_string(), exe.to_string_lossy().into_owned()];
                    args.append(&mut prefix);
                    (r#""$@""#, args)
                }
                None => (r#""$CALIPER_HERMES""#, Vec::new()),
            }
        };
        #[cfg(not(windows))]
        let (invoker, mut extra_args): (&str, Vec<String>) = (r#""$CALIPER_HERMES""#, Vec::new());
        let script = format!(
            "{invoker} {oneshot}{flags} --yolo --ignore-rules 1>&2\n\
             rc=$?\n{invoker} sessions export - 2>/dev/null\nexit $rc\n"
        );
        let shell = if cfg!(windows) { "sh" } else { "/bin/sh" };
        let mut argv = vec![shell.to_string(), "-c".to_string(), script];
        argv.append(&mut extra_args);
        Ok(CommandSpec::new(argv))
    }

    fn environment(&self, ctx: &RunContext) -> Result<BTreeMap<String, String>, HarnessError> {
        let mut extra = BTreeMap::new();
        extra.insert("CALIPER_HERMES".to_string(), resolve_cli(self, false)?);
        extra.insert("CALIPER_PROMPT".to_string(), ctx.prompt.clone());
        extra.insert("HERMES_DISABLE_LAZY_INSTALLS".to_string(), "1".to_string());
        if let Some(m) = ctx.model.as_deref().filter(|s| !s.is_empty()) {
            extra.insert("CALIPER_MODEL".to_string(), m.to_string());
        }
        if let Some(e) = self.effort.as_deref().filter(|s| !s.is_empty()) {
            extra.insert("CALIPER_EFFORT".to_string(), e.to_string());
        }
        #[cfg(windows)]
        {
            use crate::path_util::resolve_path;
            let home = self.attempt_config_home(ctx);
            extra.insert(
                "HERMES_HOME".to_string(),
                resolve_path(&home).to_string_lossy().into_owned(),
            );
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                if !local.is_empty() {
                    extra.insert("LOCALAPPDATA".to_string(), local);
                }
            }
        }
        Ok(isolated_env(self, ctx, Some(&extra)))
    }

    fn recover_timed_out(
        &self,
        proc: ProcessResult,
        ctx: &RunContext,
        env: &BTreeMap<String, String>,
    ) -> ProcessResult {
        let Some(hermes_bin) = env.get("CALIPER_HERMES") else {
            return proc;
        };
        let cmd = vec![
            hermes_bin.clone(),
            "sessions".to_string(),
            "export".to_string(),
            "-".to_string(),
        ];
        let exp = self.execute(&cmd, env, Path::new(&ctx.workdir), 5, None);
        if exp.cancelled {
            let mut updated = proc;
            updated.cancelled = true;
            return updated;
        }
        if exp.returncode == 0 && !exp.timed_out {
            if let Some(rec) = load_export(&exp.stdout) {
                let mut probe = AgentReport::new();
                if read_turns(&rec, &mut probe, &[]) {
                    let mut updated = proc;
                    updated.stdout = exp.stdout;
                    return updated;
                }
            }
        }
        proc
    }

    fn prompt_command(
        &self,
        prompt: &str,
        model: Option<&str>,
    ) -> Result<PromptCall, HarnessError> {
        let cli = resolve_cli(self, true)?;
        // Attach `--oneshot=` for leading-dash prompts so argparse does not read them as flags.
        let mut cmd = if prompt.starts_with('-') {
            vec![cli, format!("--oneshot={prompt}")]
        } else {
            vec![cli, "-z".to_string(), prompt.to_string()]
        };
        cmd.extend(default_model_flags(
            model,
            self.effort.as_deref(),
            "--reasoning",
        ));
        cmd.push("--ignore-rules".to_string());
        Ok(PromptCall::new(cmd))
    }

    fn read(&self, proc: &ProcessResult, ctx: &RunContext) -> AgentReport {
        let home = self.attempt_config_home(ctx);
        let servers: Vec<String> = hermes_config().servers(&home).into_iter().collect();
        let mut report = AgentReport::new();
        report.mcp_servers = Some(servers.clone());

        let Some(rec) = load_export(&proc.stdout) else {
            return report;
        };
        read_turns(&rec, &mut report, &servers);
        report.usage = sum_usage(
            std::slice::from_ref(&rec),
            "input_tokens",
            &["output_tokens"],
            (Some("cache_read_tokens"), Some("cache_write_tokens")),
            None,
            false,
        );
        if let Some(m) = rec
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            report.resolved_model = Some(m.to_string());
        }
        if let Some(mc_raw) = rec.get("model_config").and_then(Value::as_str) {
            if let Some(mc) = json_dict(mc_raw) {
                if let Some(effort) = mc
                    .get("reasoning_config")
                    .and_then(Value::as_object)
                    .and_then(|rc| rc.get("effort"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    report.resolved_effort = Some(effort.to_string());
                }
            }
        }
        report
    }

    fn cli_text(&self, proc: &ProcessResult, report: &AgentReport) -> String {
        // Oneshot prints replies to stderr; ignore stderr once a real answer exists.
        let answer = last_assistant(&report.transcript);
        if !answer.is_empty()
            && !answer
                .to_lowercase()
                .starts_with("your request was not processed")
        {
            return String::new();
        }
        default_cli_text(proc, &AgentReport::new())
    }
}

/// Hermes CLI harness backend exposed through `get_harness`.
pub struct HermesHarness(CliHarness<HermesHooks>);

impl HermesHarness {
    pub fn new(model: Option<&str>, effort: Option<&str>) -> Self {
        Self(CliHarness::new(HermesHooks::new(model, effort)))
    }
}

impl HarnessBackend for HermesHarness {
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

    #[test]
    fn deferred_tool_call_unwrapping_and_malformed_fallbacks() {
        // Multi-entry calls list with dict, JSON string, and absent args
        let args = json!({
            "calls": [
                {"name": "mcp__echo__first", "arguments": {"x": 1}},
                {"name": "mcp__echo__second", "arguments": "{\"y\": 2}"},
                {"name": "mcp__echo__third"}
            ]
        });
        let got = unwrap_tool_call(args.as_object());
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].0, "mcp__echo__first");
        assert_eq!(got[0].1.as_ref().unwrap()["x"], 1);
        assert_eq!(got[1].0, "mcp__echo__second");
        assert_eq!(got[1].1.as_ref().unwrap()["y"], 2);
        assert_eq!(got[2].0, "mcp__echo__third");
        assert!(got[2].1.is_none());

        // Single-entry envelopes
        let single_name = json!({"name": "mcp__echo__secret", "arguments": "{\"k\": \"v\"}"});
        let s1 = unwrap_tool_call(single_name.as_object());
        assert_eq!(s1.len(), 1);
        assert_eq!(s1[0].0, "mcp__echo__secret");
        assert_eq!(s1[0].1.as_ref().unwrap()["k"], "v");

        let single_dict = json!({"calls": {"name": "mcp__echo__secret", "arguments": {"k": "v"}}});
        assert_eq!(unwrap_tool_call(single_dict.as_object()).len(), 1);

        let json_str_calls = json!({
            "calls": "[{\"name\": \"mcp__echo__secret\", \"arguments\": {\"k\": \"v\"}}]"
        });
        assert_eq!(unwrap_tool_call(json_str_calls.as_object()).len(), 1);

        // Malformed envelopes return empty so caller keeps literal `tool_call`
        for bad in [
            json!({}),
            json!({"calls": []}),
            json!({"calls": "not-json"}),
            json!({"calls": 42}),
            json!({"calls": [123]}),
            json!({"calls": [{"arguments": {}}]}),
            json!({"calls": [{"name": "   "}]}),
            json!({"calls": [{"name": "ok"}, {"name": ""}]}),
        ] {
            assert!(
                unwrap_tool_call(bad.as_object()).is_empty(),
                "expected empty unwrap for {bad}"
            );
        }
    }

    #[test]
    fn hyphenated_mcp_server_normalization_prefers_exact_match() {
        let pfx_hyphen = mcp_name_prefixes(&["my-echo".to_string()]);
        assert_eq!(
            normalize_mcp_name("mcp__my_echo__secret", &pfx_hyphen),
            "mcp__my-echo__secret"
        );

        let pfx_both = mcp_name_prefixes(&["my-echo".to_string(), "my_echo".to_string()]);
        assert_eq!(
            normalize_mcp_name("mcp__my_echo__secret", &pfx_both),
            "mcp__my_echo__secret"
        );
    }

    #[test]
    fn modern_and_legacy_tool_timing_rounds() {
        // Sequential, parallel, interleaved system, and zero-duration rounds
        let rec = json!({
            "timings": {"source": "message_timestamps", "available": true},
            "messages": [
                {"role": "user", "content": "Hi", "timestamp": 1.0},
                {
                    "role": "assistant",
                    "content": "",
                    "timestamp": 2.0,
                    "tool_calls": [{"function": {"name": "terminal", "arguments": "{}"}}]
                },
                {"role": "system", "content": "notice", "timestamp": 2.5},
                {"role": "tool", "tool_name": "terminal", "content": "ok", "timestamp": 3.25},
                {
                    "role": "assistant",
                    "content": "",
                    "timestamp": 5.0,
                    "tool_calls": [
                        {"function": {"name": "a", "arguments": "{}"}},
                        {"function": {"name": "b", "arguments": "{}"}}
                    ]
                },
                {"role": "tool", "tool_name": "a", "content": "1", "timestamp": 6.0},
                {"role": "tool", "tool_name": "b", "content": "2", "timestamp": 7.5},
                {"role": "assistant", "content": "Done.", "timestamp": 8.0}
            ]
        });
        let mut rep = AgentReport::new();
        assert!(read_turns(rec.as_object().unwrap(), &mut rep, &[]));
        let durs: Vec<Option<f64>> = rep
            .transcript
            .iter()
            .filter(|t| t.role == "tool_use")
            .map(|t| t.duration_seconds)
            .collect();
        assert_eq!(durs, vec![Some(1.25), None, None]);
        assert!((rep.tool_seconds.unwrap() - 3.75).abs() < 1e-9);

        // Zero-duration single call
        let zero_call = json!({
            "timings": {"available": true},
            "messages": [
                {"role": "assistant", "content": "", "timestamp": 4.0, "tool_calls": [{"function": {"name": "t", "arguments": "{}"}}]},
                {"role": "tool", "tool_name": "t", "content": "ok", "timestamp": 4.0}
            ]
        });
        let mut zrep = AgentReport::new();
        read_turns(zero_call.as_object().unwrap(), &mut zrep, &[]);
        assert_eq!(zrep.transcript[0].duration_seconds, Some(0.0));
        assert_eq!(zrep.tool_seconds, Some(0.0));

        // Legacy / non-boolean timings gate leaves tool_seconds None
        for bad_timings in [
            json!({}),
            json!({"timings": {"available": false}}),
            json!({"timings": {"available": 1}}),
        ] {
            let mut obj = bad_timings.as_object().unwrap().clone();
            obj.insert(
                "messages".to_string(),
                json!([
                    {"role": "assistant", "content": "", "timestamp": 1.0, "tool_calls": [{"function": {"name": "t", "arguments": "{}"}}]},
                    {"role": "tool", "tool_name": "t", "content": "ok", "timestamp": 2.0}
                ]),
            );
            let mut lrep = AgentReport::new();
            read_turns(&obj, &mut lrep, &[]);
            assert_eq!(lrep.tool_seconds, None);
            assert!(lrep.transcript.iter().all(|t| t.duration_seconds.is_none()));
        }

        // Boolean timestamp rejected, reversed timestamp rejected, user-only stays None
        for edge in [
            json!({"timings": {"available": true}, "messages": [{"role": "user", "content": "Hi", "timestamp": 1.0}]}),
            json!({"timings": {"available": true}, "messages": [
                {"role": "assistant", "content": "", "timestamp": true, "tool_calls": [{"function": {"name": "t", "arguments": "{}"}}]},
                {"role": "tool", "tool_name": "t", "content": "ok", "timestamp": 2.0}
            ]}),
            json!({"timings": {"available": true}, "messages": [
                {"role": "assistant", "content": "", "timestamp": 5.0, "tool_calls": [{"function": {"name": "t", "arguments": "{}"}}]},
                {"role": "tool", "tool_name": "t", "content": "ok", "timestamp": 4.0}
            ]}),
        ] {
            let mut erep = AgentReport::new();
            read_turns(edge.as_object().unwrap(), &mut erep, &[]);
            assert_eq!(erep.tool_seconds, None);
        }
    }

    #[test]
    fn attempt_home_removal_and_stale_profile_sweep() {
        let tmp = TempDir::new().unwrap();
        let profiles = tmp.path().join("profiles");
        let stale = profiles.join("caliper-stale");
        let users = profiles.join("caliper-mine");
        fs::create_dir_all(stale.join("logs")).unwrap();
        fs::create_dir_all(&users).unwrap();
        fs::write(stale.join(ATTEMPT_MARKER), "").unwrap();
        fs::write(stale.join("auth.json"), "{}").unwrap();
        fs::write(stale.join("logs").join("gw.log"), "hi").unwrap();

        // Direct removal clears all entries and directory when unlocked
        remove_attempt_home(&stale);
        assert!(!stale.exists());

        // Sweep with zero max_age removes marked caliper-* dir, never unmarked user dir
        let marked = profiles.join("caliper-old");
        fs::create_dir_all(&marked).unwrap();
        fs::write(marked.join(ATTEMPT_MARKER), "").unwrap();
        sweep_stale_profiles(&profiles, Duration::ZERO);
        assert!(!marked.exists());
        assert!(users.exists());
    }
}
