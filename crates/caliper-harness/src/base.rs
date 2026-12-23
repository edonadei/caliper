//! Core harness contracts, errors, `CliHarness` template lifecycle, and subprocess execution.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use caliper_core::{
    json_dict, json_dict_file, last_assistant, valid_seconds, AttemptResult, CliRefusal,
    ConfigSignal, ConversationTurn, EffortSource, ProcessResult, PromptResult, RefusalKind,
    RunContext, TokenUsage,
};
use caliper_domain::refusal::classify;
use caliper_domain::retry::{invoke_through_throttles, SpendingCapReached};
use caliper_runtime::cancel::{self, ProcessHandle};
use caliper_runtime::{install_skills, StepCancelled};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Map, Value};
use thiserror::Error;
use uuid::Uuid;

use crate::cli_config::{validate_config_home_dir, CliConfig};
use crate::history::{PlantedSession, SessionFormat};
use crate::mcp::{self, McpPreflightInterrupted, PreflightOptions, SseMcp};
use crate::path_util::{expand_tilde, home_dir, shell_join, truncate_chars};
use crate::user_layer::{self, StagedUserLayer};

#[cfg(unix)]
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Default host environment variables passed through into isolated attempt environments.
pub const DEFAULT_ENV_PASSTHROUGH: &[&str] = &["LANG", "LC_ALL", "TERM", "TMPDIR"];

fn clock_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Process-wide monotonic timestamp in seconds (matching Python `time.monotonic()`).
pub fn monotonic_seconds() -> f64 {
    clock_epoch().elapsed().as_secs_f64()
}

fn rejected_opt_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)error: (?:unknown option|unexpected argument|unrecognized arguments)|provided but not defined",
        )
        .expect("valid rejected option regex")
    })
}

/// Fatal configuration, authentication, budget, or cooperative-cancellation error from a harness.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HarnessError {
    /// Local backend or spec configuration error that aborts the run (`ExitCode::CANNOT_RUN`).
    #[error("{0}")]
    Configuration(String),

    /// Authentication or login failure that can optionally be fixed by running `command`.
    #[error("{message}")]
    LoginRequired {
        message: String,
        backend: String,
        command: Option<Vec<String>>,
    },

    /// Provider spending cap or usage limit reached — fatal for the run.
    #[error(transparent)]
    SpendingCap(#[from] SpendingCapReached),

    /// Cooperative cancellation killed a lifecycle or judge step.
    #[error(transparent)]
    Cancelled(#[from] StepCancelled),

    /// Cooperative cancellation interrupted MCP preflight.
    #[error(transparent)]
    PreflightInterrupted(#[from] McpPreflightInterrupted),
}

impl HarnessError {
    pub fn config(message: impl Into<String>) -> Self {
        Self::Configuration(message.into())
    }

    pub fn login_required(
        message: impl Into<String>,
        backend: impl Into<String>,
        command: Option<Vec<String>>,
    ) -> Self {
        Self::LoginRequired {
            message: message.into(),
            backend: backend.into(),
            command,
        }
    }

    /// Return `true` when this error is fatal to the run (config, login, or spending cap).
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::Configuration(_) | Self::LoginRequired { .. } | Self::SpendingCap(_)
        )
    }

    /// Return `true` when this error represents cooperative cancellation.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled(_) | Self::PreflightInterrupted(_))
    }

    pub fn is_login_required(&self) -> bool {
        matches!(self, Self::LoginRequired { .. })
    }

    pub fn login_command(&self) -> Option<&[String]> {
        match self {
            Self::LoginRequired { command, .. } => command.as_deref(),
            _ => None,
        }
    }

    pub fn backend(&self) -> Option<&str> {
        match self {
            Self::LoginRequired { backend, .. } => Some(backend.as_str()),
            _ => None,
        }
    }
}

/// Policy controlling when subprocess `stderr` is surfaced on `AttemptResult.error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StderrMode {
    #[default]
    Always,
    NonZero,
    NonZeroEmpty,
}

/// RAII cleanup guard executed when dropped (used for `_attempt_scope` and command cleanup).
pub struct ScopeGuard(Option<Box<dyn FnOnce() + Send>>);

impl ScopeGuard {
    pub fn noop() -> Self {
        Self(None)
    }

    pub fn new(cleanup: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(cleanup)))
    }

    pub fn from_opt(cleanup: Option<Box<dyn FnOnce() + Send>>) -> Self {
        Self(cleanup)
    }
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// Output captured by a quick CLI probe (such as `<cli> --version`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOutput {
    pub stdout: String,
    pub stderr: String,
    pub returncode: i32,
}

/// Parsed output of one agent or judge subprocess invocation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentReport {
    pub transcript: Vec<ConversationTurn>,
    pub final_output: String,
    pub cli_errors: Vec<String>,
    pub api_error_status: Option<i32>,
    pub resolved_model: Option<String>,
    pub resolved_effort: Option<String>,
    pub exposed_skills: Option<Vec<String>>,
    pub usage: Option<TokenUsage>,
    pub mcp_servers: Option<Vec<String>>,
    pub tool_seconds: Option<f64>,
}

impl AgentReport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append an assistant turn and set `final_output` to `text`.
    pub fn say(&mut self, text: impl Into<String>) {
        self.say_with_final(text, true);
    }

    /// Append an assistant turn without updating `final_output` (`final=False` in Python).
    pub fn say_part(&mut self, text: impl Into<String>) {
        self.say_with_final(text, false);
    }

    /// Append an assistant turn and optionally update `final_output`.
    pub fn say_with_final(&mut self, text: impl Into<String>, is_final: bool) {
        let content = text.into();
        if is_final {
            self.final_output = content.clone();
        }
        self.transcript
            .push(ConversationTurn::new("assistant", content));
    }

    /// Append a `tool_use` turn (and optional `tool_result` turn), returning the `tool_use` index.
    ///
    /// Pass `out: None` to omit a paired `tool_result` turn (Python `_UNSET`), or
    /// `out: Some(output)` to emit a `tool_result` turn (`None` output becomes `""`).
    pub fn tool(
        &mut self,
        name: Option<String>,
        args: Option<Map<String, Value>>,
        out: Option<Option<String>>,
        text: Option<String>,
        duration_seconds: Option<f64>,
    ) -> usize {
        let msg = match text {
            Some(t) if !t.is_empty() => t,
            _ => match name.as_deref() {
                Some(n) => format!("[tool: {n}]"),
                None => "[tool: None]".to_string(),
            },
        };
        let dur = duration_seconds.and_then(valid_seconds);
        let turn = ConversationTurn {
            role: "tool_use".to_string(),
            content: msg,
            tool_name: name,
            tool_input: args,
            tool_output: None,
            duration_seconds: dur,
        };
        let idx = self.transcript.len();
        self.transcript.push(turn);
        if let Some(output) = out {
            self.tool_result(output.as_deref(), None);
        }
        idx
    }

    /// Append a `tool_result` turn (`None` becomes `""`).
    pub fn tool_result(&mut self, output: Option<&str>, tool_name: Option<String>) {
        let out = output.unwrap_or("").to_string();
        self.transcript.push(ConversationTurn {
            role: "tool_result".to_string(),
            content: out.clone(),
            tool_name,
            tool_input: None,
            tool_output: Some(out),
            duration_seconds: None,
        });
    }

    /// Set `tool_seconds`, sanitizing non-finite or negative values to `None`.
    pub fn set_tool_seconds(&mut self, secs: Option<f64>) {
        self.tool_seconds = secs.and_then(valid_seconds);
    }

    /// Return sanitized `tool_seconds` (`None` if missing, negative, or non-finite).
    pub fn sanitized_tool_seconds(&self) -> Option<f64> {
        self.tool_seconds.and_then(valid_seconds)
    }

    /// Return explicit `final_output` if non-empty, else the last non-empty assistant turn.
    pub fn answer(&self) -> String {
        if !self.final_output.is_empty() {
            self.final_output.clone()
        } else {
            last_assistant(&self.transcript).to_string()
        }
    }
}

/// Command line, optional stdin payload, and optional post-run cleanup hook for one attempt.
pub struct CommandSpec {
    pub argv: Vec<String>,
    pub stdin: Option<String>,
    pub cleanup: Option<Box<dyn FnOnce() + Send>>,
}

impl CommandSpec {
    pub fn new(argv: Vec<String>) -> Self {
        Self {
            argv,
            stdin: None,
            cleanup: None,
        }
    }

    pub fn with_stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }

    pub fn with_cleanup(mut self, cleanup: impl FnOnce() + Send + 'static) -> Self {
        self.cleanup = Some(Box::new(cleanup));
        self
    }
}

/// Parser callback turning a [`ProcessResult`] from a prompt call into an [`AgentReport`].
pub type PromptReader = Box<dyn Fn(&ProcessResult) -> AgentReport + Send + Sync>;

/// Command invocation details for a single bare prompt call (typically the LLM judge).
pub struct PromptCall {
    pub argv: Vec<String>,
    pub stdin: Option<String>,
    pub read: Option<PromptReader>,
    pub cleanup: Option<Box<dyn FnOnce() + Send>>,
    pub cli_errors_only: bool,
}

impl PromptCall {
    pub fn new(argv: Vec<String>) -> Self {
        Self {
            argv,
            stdin: None,
            read: None,
            cleanup: None,
            cli_errors_only: false,
        }
    }

    pub fn with_stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }

    pub fn with_reader(
        mut self,
        read: impl Fn(&ProcessResult) -> AgentReport + Send + Sync + 'static,
    ) -> Self {
        self.read = Some(Box::new(read));
        self
    }

    pub fn with_cleanup(mut self, cleanup: impl FnOnce() + Send + 'static) -> Self {
        self.cleanup = Some(Box::new(cleanup));
        self
    }

    pub fn with_cli_errors_only(mut self, cli_errors_only: bool) -> Self {
        self.cli_errors_only = cli_errors_only;
        self
    }
}

/// Narrow seam depended on by runner, environment resolver, and judge (docs/adr/0003).
pub trait HarnessBackend: Send + Sync {
    fn name(&self) -> &str;

    fn model(&self) -> Option<&str> {
        None
    }

    fn effort(&self) -> Option<&str> {
        None
    }

    fn supports_mcp(&self) -> bool {
        false
    }

    fn speaks_modern_mcp(&self) -> bool {
        false
    }

    fn mcp_unsupported_hint(&self) -> Option<&str> {
        None
    }

    fn supports_history(&self) -> bool {
        false
    }

    fn history_unsupported_hint(&self) -> Option<&str> {
        None
    }

    fn activation_tool_names(&self) -> HashSet<String> {
        HashSet::new()
    }

    fn login_command(&self) -> Option<Vec<String>> {
        None
    }

    fn cli_version(&self, _prompt: bool) -> Option<String> {
        None
    }

    fn prompt_cli_missing(&self) -> bool {
        false
    }

    fn run(&self, ctx: &RunContext) -> Result<AttemptResult, HarnessError>;

    fn run_prompt(
        &self,
        _prompt: &str,
        _cwd: &Path,
        _timeout: u64,
    ) -> Result<PromptResult, HarnessError> {
        Ok(PromptResult {
            text: String::new(),
            resolved_model: self.model().map(str::to_string),
            error: Some(format!(
                "backend '{}' cannot run a bare prompt",
                self.name()
            )),
            refusal: None,
            seconds: None,
        })
    }
}

/// Template-method hooks implemented by CLI-subprocess agent backends (docs/adr/0020).
pub trait CliHarnessHooks: Send + Sync {
    fn name(&self) -> &str;

    fn config_home(&self) -> &str;

    fn model(&self) -> Option<&str> {
        None
    }

    fn effort(&self) -> Option<&str> {
        None
    }

    fn supports_mcp(&self) -> bool {
        false
    }

    fn speaks_modern_mcp(&self) -> bool {
        false
    }

    /// How the agent reaches a server on the older HTTP+SSE transport (docs/adr/0035).
    fn sse_mcp(&self) -> SseMcp {
        SseMcp::Fallback
    }

    /// Whether the agent can use its own login on a remote MCP server (docs/adr/0035).
    fn signs_in_to_mcp(&self, _ctx: &RunContext) -> bool {
        false
    }

    fn mcp_unsupported_hint(&self) -> Option<&str> {
        None
    }

    fn history_unsupported_hint(&self) -> Option<&str> {
        None
    }

    fn activation_tool_names(&self) -> HashSet<String> {
        HashSet::new()
    }

    fn salvages_raw_stdout(&self) -> bool {
        true
    }

    fn cli_config(&self) -> Option<CliConfig> {
        None
    }

    fn user_rules(&self) -> &[&str] {
        &[]
    }

    fn user_settings_files(&self) -> &[&str] {
        &[]
    }

    fn recursive_user_skills(&self) -> bool {
        true
    }

    fn skill_name_from_dir(&self) -> bool {
        false
    }

    fn bundled_manifest(&self) -> Option<&str> {
        None
    }

    fn skills_subdir(&self) -> &str {
        "skills"
    }

    fn extra_skill_dirs(&self) -> &[&str] {
        &[]
    }

    fn seed_names(&self) -> &[&str] {
        &[]
    }

    fn synced_skill_prefix(&self) -> Option<&str> {
        None
    }

    fn config_home_env(&self) -> Option<&str> {
        None
    }

    fn exports_config_home(&self) -> bool {
        true
    }

    fn cli_name(&self) -> Option<&str> {
        None
    }

    fn cli_path_env_var(&self) -> Option<&str> {
        None
    }

    fn cli_unavailable_message(&self) -> Option<&str> {
        None
    }

    fn cli_version_timeout(&self) -> u64 {
        10
    }

    fn env_passthrough(&self) -> Vec<&str> {
        DEFAULT_ENV_PASSTHROUGH.to_vec()
    }

    fn env_extra(&self) -> Vec<(&str, &str)> {
        Vec::new()
    }

    fn login_args(&self) -> &[&str] {
        &[]
    }

    fn model_error(&self) -> Option<(&str, &str, &str)> {
        None
    }

    fn model_error_on_zero(&self) -> bool {
        false
    }

    fn effort_setting(&self) -> Option<(&str, &str)> {
        None
    }

    fn stderr_mode(&self) -> StderrMode {
        StderrMode::Always
    }

    fn session_format(&self) -> Option<Box<dyn SessionFormat>> {
        None
    }

    fn supports_history(&self) -> bool {
        self.session_format().is_some()
    }

    fn config_signals(&self) -> Vec<ConfigSignal> {
        Vec::new()
    }

    fn cli_candidates(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    fn spawn_path(&self, _prompt: bool) -> Option<String> {
        None
    }

    fn path_prefixes(&self) -> Vec<String> {
        Vec::new()
    }

    fn login_command(&self) -> Option<Vec<String>> {
        default_login_command(self)
    }

    fn selected_config_home(&self) -> Option<PathBuf> {
        let var = self.config_home_env()?;
        let raw = std::env::var(var).ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(expand_tilde(Path::new(trimmed)))
        }
    }

    fn user_config_home(&self) -> PathBuf {
        self.selected_config_home()
            .unwrap_or_else(|| home_dir().join(self.config_home()))
    }

    fn attempt_config_home(&self, ctx: &RunContext) -> PathBuf {
        Path::new(&ctx.isolated_home).join(self.config_home())
    }

    fn skills_root(&self, ctx: &RunContext) -> PathBuf {
        self.attempt_config_home(ctx).join(self.skills_subdir())
    }

    fn user_path(&self, isolated: &Path, ctx: &RunContext) -> PathBuf {
        let home = self.attempt_config_home(ctx);
        if let Ok(rel) = isolated.strip_prefix(&home) {
            return self.user_config_home().join(rel);
        }
        if let Ok(rel) = isolated.strip_prefix(Path::new(&ctx.isolated_home)) {
            return home_dir().join(rel);
        }
        isolated.to_path_buf()
    }

    fn user_skill_sources(&self, ctx: &RunContext) -> Vec<PathBuf> {
        let mut out = vec![self.user_path(&self.skills_root(ctx), ctx)];
        let user_home = self.user_config_home();
        for extra in self.extra_skill_dirs() {
            out.push(user_home.join(extra));
        }
        out
    }

    fn seed_files(&self, ctx: &RunContext) -> Vec<PathBuf> {
        let home = self.attempt_config_home(ctx);
        self.seed_names().iter().map(|n| home.join(n)).collect()
    }

    fn ensure_ready(&self, ctx: &RunContext) -> Result<(), HarnessError> {
        default_ensure_ready(self, ctx)
    }

    fn attempt_scope(&self, _ctx: &RunContext) -> Result<ScopeGuard, HarnessError> {
        Ok(ScopeGuard::noop())
    }

    fn prepare(&self, _ctx: &RunContext) -> Result<(), HarnessError> {
        Ok(())
    }

    fn stage_plugins(
        &self,
        _ctx: &RunContext,
    ) -> Result<(Vec<String>, IndexMap<String, String>), HarnessError> {
        Ok((Vec::new(), IndexMap::new()))
    }

    fn command(
        &self,
        ctx: &RunContext,
        planted: Option<&PlantedSession>,
    ) -> Result<CommandSpec, HarnessError>;

    fn environment(&self, ctx: &RunContext) -> Result<BTreeMap<String, String>, HarnessError> {
        Ok(isolated_env(self, ctx, None))
    }

    fn recover_timed_out(
        &self,
        proc: ProcessResult,
        _ctx: &RunContext,
        _env: &BTreeMap<String, String>,
    ) -> ProcessResult {
        proc
    }

    fn read(&self, proc: &ProcessResult, ctx: &RunContext) -> AgentReport;

    fn cli_text(&self, proc: &ProcessResult, report: &AgentReport) -> String {
        default_cli_text(proc, report)
    }

    fn diagnose(
        &self,
        _proc: &ProcessResult,
        _report: &AgentReport,
        _cli_text: &str,
    ) -> Option<String> {
        None
    }

    fn prompt_command(
        &self,
        _prompt: &str,
        _model: Option<&str>,
    ) -> Result<PromptCall, HarnessError> {
        Err(HarnessError::config(format!(
            "{} does not implement prompt_command",
            self.name()
        )))
    }

    fn prompt_environment(&self) -> Result<BTreeMap<String, String>, HarnessError> {
        Ok(default_prompt_environment(self))
    }

    fn read_prompt(&self, proc: &ProcessResult) -> AgentReport {
        default_read_prompt(proc)
    }

    fn execute(
        &self,
        cmd: &[String],
        env: &BTreeMap<String, String>,
        cwd: &Path,
        timeout: u64,
        stdin: Option<&str>,
    ) -> ProcessResult {
        execute_subprocess(self.name(), cmd, env, cwd, timeout, stdin)
    }

    fn probe_command(
        &self,
        cmd: &[String],
        timeout: u64,
        env: Option<&BTreeMap<String, String>>,
    ) -> Option<ProbeOutput> {
        run_probe(cmd, timeout, env)
    }
}

/// Wrapper implementing [`HarnessBackend`] for any [`CliHarnessHooks`] with cached `--version`.
pub struct CliHarness<H: CliHarnessHooks> {
    inner: H,
    attempt_version: OnceLock<Option<String>>,
    prompt_version: OnceLock<Option<String>>,
}

impl<H: CliHarnessHooks> CliHarness<H> {
    pub fn new(inner: H) -> Self {
        Self {
            inner,
            attempt_version: OnceLock::new(),
            prompt_version: OnceLock::new(),
        }
    }

    pub fn inner(&self) -> &H {
        &self.inner
    }

    pub fn run_prompt_with_model(
        &self,
        prompt: &str,
        model: Option<&str>,
        cwd: &Path,
        timeout: u64,
    ) -> Result<PromptResult, HarnessError> {
        run_cli_prompt(&self.inner, prompt, model, cwd, timeout)
    }
}

impl<H: CliHarnessHooks> HarnessBackend for CliHarness<H> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn model(&self) -> Option<&str> {
        self.inner.model()
    }

    fn effort(&self) -> Option<&str> {
        self.inner.effort()
    }

    fn supports_mcp(&self) -> bool {
        self.inner.supports_mcp()
    }

    fn speaks_modern_mcp(&self) -> bool {
        self.inner.speaks_modern_mcp()
    }

    fn mcp_unsupported_hint(&self) -> Option<&str> {
        self.inner.mcp_unsupported_hint()
    }

    fn supports_history(&self) -> bool {
        self.inner.supports_history()
    }

    fn history_unsupported_hint(&self) -> Option<&str> {
        self.inner.history_unsupported_hint()
    }

    fn activation_tool_names(&self) -> HashSet<String> {
        self.inner.activation_tool_names()
    }

    fn login_command(&self) -> Option<Vec<String>> {
        self.inner.login_command()
    }

    fn cli_version(&self, prompt: bool) -> Option<String> {
        let cell = if prompt {
            &self.prompt_version
        } else {
            &self.attempt_version
        };
        cell.get_or_init(|| probe_cli_version(&self.inner, prompt))
            .clone()
    }

    fn prompt_cli_missing(&self) -> bool {
        self.inner.cli_name().is_some() && spawned_cli(&self.inner, true).is_none()
    }

    fn run(&self, ctx: &RunContext) -> Result<AttemptResult, HarnessError> {
        run_cli_attempt(&self.inner, ctx)
    }

    fn run_prompt(
        &self,
        prompt: &str,
        cwd: &Path,
        timeout: u64,
    ) -> Result<PromptResult, HarnessError> {
        run_cli_prompt(&self.inner, prompt, None, cwd, timeout)
    }
}

// ---------------------------------------------------------------------------
// Shared stream, usage, and formatting helpers
// ---------------------------------------------------------------------------

/// Parse every JSON-object line in `stdout`, skipping non-JSON and non-object lines.
pub fn stream_events(stdout: &str) -> Vec<Map<String, Value>> {
    stdout.lines().filter_map(json_dict).collect()
}

/// Yield `(arrival_ts, json_object)` pairs from live stdout lines, or `(None, obj)` from `stdout`.
pub fn timed_stream_events(proc: &ProcessResult) -> Vec<(Option<f64>, Map<String, Value>)> {
    timed_stream_events_with(proc, stream_events)
}

/// Like [`timed_stream_events`], allowing a custom parser when `stdout_lines` is `None`.
pub fn timed_stream_events_with<F>(
    proc: &ProcessResult,
    parser: F,
) -> Vec<(Option<f64>, Map<String, Value>)>
where
    F: FnOnce(&str) -> Vec<Map<String, Value>>,
{
    match proc.stdout_lines {
        Some(ref lines) => lines
            .iter()
            .filter_map(|(ts, line)| json_dict(line).map(|ev| (Some(*ts), ev)))
            .collect(),
        None => parser(&proc.stdout)
            .into_iter()
            .map(|ev| (None, ev))
            .collect(),
    }
}

/// Prefix `model` with `provider/` when `provider` is non-empty and not already a prefix.
pub fn qualified_model(provider: Option<&str>, model: Option<&str>) -> Option<String> {
    let m = model?.trim();
    if m.is_empty() {
        return None;
    }
    if let Some(p) = provider.map(str::trim).filter(|s| !s.is_empty()) {
        if m.starts_with(&format!("{p}/")) {
            return Some(m.to_string());
        }
        return Some(format!("{p}/{m}"));
    }
    Some(m.to_string())
}

/// Resolve an environment-overridable directory, falling back to `~/<default>`.
pub fn env_dir(var: &str, default: &str) -> PathBuf {
    if let Ok(raw) = std::env::var(var) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return expand_tilde(Path::new(trimmed));
        }
    }
    home_dir().join(default)
}

/// Sum disjoint integer token counts across JSON rows (matching Python `sum_usage`).
pub fn sum_usage(
    rows: &[Map<String, Value>],
    input_key: &str,
    output_keys: &[&str],
    cache_keys: (Option<&str>, Option<&str>),
    cache_nested_key: Option<&str>,
    subtract_cached: bool,
) -> Option<TokenUsage> {
    fn sum_key(seq: &[&Map<String, Value>], key: Option<&str>) -> Option<u64> {
        let key = key?;
        let mut total: u64 = 0;
        let mut any = false;
        for row in seq {
            if let Some(val) = row.get(key) {
                if let Some(n) = val.as_u64() {
                    total = total.saturating_add(n);
                    any = true;
                } else if let Some(n) = val.as_i64() {
                    if n >= 0 {
                        total = total.saturating_add(n as u64);
                        any = true;
                    }
                }
            }
        }
        any.then_some(total)
    }

    let row_refs: Vec<&Map<String, Value>> = rows.iter().collect();
    let mut inp = sum_key(&row_refs, Some(input_key));

    let mut out_total: u64 = 0;
    let mut any_out = false;
    for &key in output_keys {
        if let Some(v) = sum_key(&row_refs, Some(key)) {
            out_total = out_total.saturating_add(v);
            any_out = true;
        }
    }
    let out = any_out.then_some(out_total);

    let cache_rows: Vec<&Map<String, Value>> = match cache_nested_key {
        Some(nested) => rows
            .iter()
            .filter_map(|r| r.get(nested).and_then(Value::as_object))
            .collect(),
        None => row_refs,
    };
    let cr = sum_key(&cache_rows, cache_keys.0);
    let cw = sum_key(&cache_rows, cache_keys.1);

    if subtract_cached {
        if let Some(i) = inp {
            inp = Some(i.saturating_sub(cr.unwrap_or(0)));
        }
    }

    if inp.is_none() && out.is_none() && cr.is_none() && cw.is_none() {
        return None;
    }
    Some(TokenUsage {
        input_tokens: inp,
        output_tokens: out,
        cache_read_tokens: cr,
        cache_creation_tokens: cw,
    })
}

/// Build `--model <m>` and `<effort_flag> <e>` CLI flags.
pub fn default_model_flags(
    model: Option<&str>,
    effort: Option<&str>,
    effort_flag: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(m) = model.filter(|s| !s.is_empty()) {
        out.push("--model".to_string());
        out.push(m.to_string());
    }
    if let Some(e) = effort.filter(|s| !s.is_empty()) {
        out.push(effort_flag.to_string());
        out.push(e.to_string());
    }
    out
}

/// Format a standard Caliper CLI error message with `{cli}` placeholder.
pub fn format_cli_error(head: &str, detail: &str, hint: &str) -> String {
    format!(
        "{head}\n\nCaliper ran {{cli}}, which returned:\n  {}\n\n{hint}",
        detail.trim()
    )
}

/// Return the first line matching `_REJECTED_OPT` (unknown option / unexpected argument).
pub fn rejected_option(cli_text: &str) -> Option<&str> {
    let re = rejected_opt_re();
    cli_text.lines().find(|ln| re.is_match(ln))
}

// ---------------------------------------------------------------------------
// Binary discovery, version probing, readiness, and environment isolation
// ---------------------------------------------------------------------------

/// Resolve a CLI binary path via `*_CLI_PATH`, `PATH` lookup, and fallback candidate paths.
pub fn find_binary(
    cli_path_env_var: Option<&str>,
    cli_name: Option<&str>,
    candidates: &[PathBuf],
) -> Option<String> {
    if let Some(var) = cli_path_env_var {
        if let Ok(cfg) = std::env::var(var) {
            if !cfg.is_empty() && Path::new(&cfg).exists() {
                return Some(cfg);
            }
        }
    }
    if let Some(name) = cli_name {
        if let Ok(found) = which::which(name) {
            return Some(found.to_string_lossy().into_owned());
        }
    }
    candidates
        .iter()
        .find(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
}

/// Resolve the CLI binary path for `harness`.
pub fn cli_path<H: CliHarnessHooks + ?Sized>(harness: &H) -> Option<String> {
    let candidates = harness.cli_candidates();
    find_binary(harness.cli_path_env_var(), harness.cli_name(), &candidates)
}

/// Resolve the CLI binary path or fall back to its name (or fail when `required` is `true`).
pub fn resolve_cli<H: CliHarnessHooks + ?Sized>(
    harness: &H,
    required: bool,
) -> Result<String, HarnessError> {
    if let Some(found) = cli_path(harness) {
        return Ok(found);
    }
    if !required {
        return Ok(harness.cli_name().unwrap_or(harness.name()).to_string());
    }
    Err(HarnessError::config(format!(
        "{} CLI not found",
        harness.cli_name().unwrap_or(harness.name())
    )))
}

/// Resolve the CLI binary that would actually be spawned for an attempt (`prompt=false`) or judge.
pub fn spawned_cli<H: CliHarnessHooks + ?Sized>(harness: &H, prompt: bool) -> Option<String> {
    if let (Some(path), Some(name)) = (harness.spawn_path(prompt), harness.cli_name()) {
        return which::which_in(name, Some(path), ".")
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
    }
    cli_path(harness)
}

/// Default login command built from `spawned_cli()` and `login_args()`.
pub fn default_login_command<H: CliHarnessHooks + ?Sized>(harness: &H) -> Option<Vec<String>> {
    let args = harness.login_args();
    if args.is_empty() {
        return None;
    }
    let bin = spawned_cli(harness, false)
        .or_else(|| harness.cli_name().map(str::to_string))
        .unwrap_or_else(|| harness.name().to_string());
    let mut cmd = vec![bin];
    cmd.extend(args.iter().map(|s| (*s).to_string()));
    Some(cmd)
}

/// Run `<cli> --version` and return the first non-empty line on exit 0.
pub fn probe_cli_version<H: CliHarnessHooks + ?Sized>(harness: &H, prompt: bool) -> Option<String> {
    let cli = spawned_cli(harness, prompt)?;
    let env = harness.spawn_path(prompt).map(|path| {
        let mut map: BTreeMap<String, String> = std::env::vars().collect();
        set_env_path(&mut map, path);
        map
    });
    let cmd = vec![cli, "--version".to_string()];
    let res = harness.probe_command(&cmd, harness.cli_version_timeout(), env.as_ref())?;
    if res.returncode != 0 {
        return None;
    }
    let raw = if !res.stdout.trim().is_empty() {
        res.stdout.trim()
    } else {
        res.stderr.trim()
    };
    raw.lines()
        .next()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
}

/// Run a short probe command with a timeout, suppressing spawn or timeout errors.
pub fn run_probe(
    cmd: &[String],
    timeout_secs: u64,
    env: Option<&BTreeMap<String, String>>,
) -> Option<ProbeOutput> {
    let (program, args) = cmd.split_first()?;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(env_map) = env {
        command.env_clear().envs(env_map);
    }
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);

    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = io::Read::read_to_end(&mut out, &mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = io::Read::read_to_end(&mut err, &mut buf);
            buf
        })
    });

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    }?;

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();

    Some(ProbeOutput {
        stdout,
        stderr,
        returncode: exit_code_of(status),
    })
}

/// Run a command and return its trimmed stdout on exit 0, else `None`.
pub fn capture_output(cmd: &[String], timeout_secs: u64) -> Option<String> {
    let res = run_probe(cmd, timeout_secs, None)?;
    if res.returncode != 0 {
        return None;
    }
    let trimmed = res.stdout.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Default readiness check: verify `config_home_env` directory and optional `--version` probe.
pub fn default_ensure_ready<H: CliHarnessHooks + ?Sized>(
    harness: &H,
    _ctx: &RunContext,
) -> Result<(), HarnessError> {
    if let Some(var) = harness.config_home_env() {
        validate_config_home_dir(var, harness.name())?;
    }
    let Some(msg) = harness.cli_unavailable_message() else {
        return Ok(());
    };
    let Some(cli) = cli_path(harness) else {
        return Err(HarnessError::config(msg));
    };
    let cmd = vec![cli.clone(), "--version".to_string()];
    let probe = harness.probe_command(&cmd, harness.cli_version_timeout(), None);
    match probe {
        Some(res) if res.returncode == 0 => Ok(()),
        _ => Err(HarnessError::config(format!("{msg}\n\nCaliper ran {cli}."))),
    }
}

/// Build the isolated attempt environment with `extra_path` cleanly prepended once ahead of `PATH`.
pub fn isolated_env<H: CliHarnessHooks + ?Sized>(
    harness: &H,
    ctx: &RunContext,
    extra: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    let mut pfx: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in ctx
        .extra_path
        .iter()
        .cloned()
        .chain(harness.path_prefixes())
    {
        if !entry.is_empty() && seen.insert(entry.clone()) {
            pfx.push(entry);
        }
    }

    let raw_path = std::env::var("PATH").unwrap_or_default();
    let sep = if cfg!(windows) { ';' } else { ':' };
    let rest: Vec<String> = raw_path
        .split(sep)
        .filter(|p| !p.is_empty() && !seen.contains(*p))
        .map(str::to_string)
        .collect();
    pfx.extend(rest);

    let mut env = BTreeMap::new();
    env.insert("HOME".to_string(), ctx.isolated_home.clone());
    env.insert("PATH".to_string(), pfx.join(&sep.to_string()));
    for (k, v) in harness.env_extra() {
        env.insert(k.to_string(), v.to_string());
    }
    if let Some(overrides) = extra {
        for (k, v) in overrides {
            env.insert(k.clone(), v.clone());
        }
    }
    if let Some(var) = harness.config_home_env() {
        if harness.exports_config_home() {
            env.entry(var.to_string()).or_insert_with(|| {
                harness
                    .attempt_config_home(ctx)
                    .to_string_lossy()
                    .into_owned()
            });
        }
    }
    #[cfg(windows)]
    {
        env.entry("USERPROFILE".to_string())
            .or_insert_with(|| ctx.isolated_home.clone());
        if let Ok(sr) = std::env::var("SystemRoot") {
            env.insert("SystemRoot".to_string(), sr);
        }
    }
    for key in harness.env_passthrough() {
        if let Ok(val) = std::env::var(key) {
            env.insert(key.to_string(), val);
        }
    }
    env
}

/// Default host environment for bare-prompt (judge) calls.
pub fn default_prompt_environment<H: CliHarnessHooks + ?Sized>(
    harness: &H,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    for (k, v) in harness.env_extra() {
        env.insert(k.to_string(), v.to_string());
    }
    env
}

// ---------------------------------------------------------------------------
// Refusal classification & configuration error expansion
// ---------------------------------------------------------------------------

/// Collect CLI-authored error text from `report` and `proc` (never the agent's answer).
pub fn default_cli_text(proc: &ProcessResult, report: &AgentReport) -> String {
    let mut parts: Vec<String> = report.cli_errors.clone();
    if proc.returncode != 0 || last_assistant(&report.transcript).is_empty() {
        parts.push(proc.stderr.clone());
    }
    if report.transcript.is_empty() {
        for ln in proc.stdout.lines() {
            if json_dict(ln).is_none() {
                parts.push(ln.to_string());
            }
        }
    }
    parts
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Default reader for bare-prompt stdout when a backend does not wrap judge replies in JSON.
pub fn default_read_prompt(proc: &ProcessResult) -> AgentReport {
    let mut report = AgentReport::new();
    if proc.returncode == 0 {
        let answer = proc.stdout.trim();
        if !answer.is_empty() {
            report.say(answer);
        }
    }
    report
}

/// Classify a CLI refusal using `caliper_domain::refusal::classify` + backend diagnostics.
pub fn classify_refusal<H: CliHarnessHooks + ?Sized>(
    harness: &H,
    proc: &ProcessResult,
    report: &AgentReport,
    cli_text_override: Option<&str>,
) -> Option<CliRefusal> {
    let owned;
    let text = match cli_text_override {
        Some(t) => t,
        None => {
            owned = harness.cli_text(proc, report);
            owned.as_str()
        }
    };
    let signals = harness.config_signals();
    let diag = |txt: &str| -> Option<String> {
        if let Some(hit) = harness.diagnose(proc, report, txt) {
            return Some(hit);
        }
        if let Some((pat, head, hint)) = harness.model_error() {
            if proc.returncode != 0 || harness.model_error_on_zero() {
                let full_pat = format!("(?im:{pat})");
                if let Ok(re) = fancy_regex::Regex::new(&full_pat) {
                    if let Ok(Some(m)) = re.find(txt) {
                        return Some(format_cli_error(head, m.as_str(), hint));
                    }
                }
            }
        }
        if proc.returncode == 0 {
            return None;
        }
        let bad = rejected_option(txt)?;
        let alt = match harness.cli_path_env_var() {
            Some(var) => format!(", or set {var} to a newer one"),
            None => String::new(),
        };
        let head = format!(
            "The {} CLI does not accept an option Caliper passed.",
            harness.name()
        );
        Some(format_cli_error(
            &head,
            bad,
            &format!("Update the CLI{alt}, then rerun caliper."),
        ))
    };
    classify(text, &signals, Some(&diag))
}

/// Convert a `RefusalKind::Config` refusal into `HarnessError::LoginRequired` or `Configuration`.
pub fn configuration_error<H: CliHarnessHooks + ?Sized>(
    harness: &H,
    message: &str,
    refusal: &CliRefusal,
    prompt: bool,
) -> HarnessError {
    let mut msg = message.to_string();
    if msg.contains("{cli}") {
        let cli = spawned_cli(harness, prompt);
        let ver = cli
            .as_ref()
            .and_then(|_| probe_cli_version(harness, prompt));
        let label = match (cli, ver) {
            (Some(c), Some(v)) => format!("{c} ({v})"),
            (Some(c), None) => c,
            (None, _) => format!("the {} CLI", harness.name()),
        };
        msg = msg.replace("{cli}", &label);
    }
    if !refusal.login {
        return HarnessError::Configuration(msg);
    }
    let cmd = harness.login_command();
    if let Some(ref args) = cmd {
        msg = msg.replace("{login}", &shell_join(args));
    }
    HarnessError::LoginRequired {
        message: msg,
        backend: harness.name().to_string(),
        command: cmd,
    }
}

// ---------------------------------------------------------------------------
// Shared CLI attempt & prompt orchestration
// ---------------------------------------------------------------------------

/// Stage an isolated attempt home: seed auth/config files, write `cli_config`, run `prepare`,
/// stage user customizations, and install declared skills.
pub fn stage_home<H: CliHarnessHooks + ?Sized>(
    harness: &H,
    ctx: &RunContext,
) -> Result<StagedUserLayer, HarnessError> {
    let home = harness.attempt_config_home(ctx);
    fs::create_dir_all(&home).map_err(|e| {
        HarnessError::config(format!(
            "failed to create attempt config home {}: {e}",
            home.display()
        ))
    })?;

    for dst in harness.seed_files(ctx) {
        let src = harness.user_path(&dst, ctx);
        if src.exists() {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    HarnessError::config(format!(
                        "failed to create seed dir {}: {e}",
                        parent.display()
                    ))
                })?;
            }
            fs::copy(&src, &dst).map_err(|e| {
                HarnessError::config(format!(
                    "failed to seed {} from {}: {e}",
                    dst.display(),
                    src.display()
                ))
            })?;
        }
    }

    if let Some(cfg) = harness.cli_config() {
        let real = harness.user_path(&home.join(&cfg.path), ctx);
        cfg.write(ctx, &home, harness.name(), &real)?;
    }

    harness.prepare(ctx)?;

    let staged = user_layer::stage(harness, ctx)?;

    if !ctx.skill_refs.is_empty() {
        install_skills(
            &ctx.skill_refs,
            &harness.skills_root(ctx),
            &ctx.forbidden_files,
        )
        .map_err(|e| HarnessError::config(format!("failed to install skills: {e}")))?;
    }

    Ok(staged)
}

/// Shared `CliHarness::run` lifecycle (matching `caliper/harness/base.py` lines 562-632).
pub fn run_cli_attempt<H: CliHarnessHooks + ?Sized>(
    harness: &H,
    ctx: &RunContext,
) -> Result<AttemptResult, HarnessError> {
    let mut ctx = ctx.clone();
    ctx.populate_spec_names();
    if ctx.model.as_deref().is_none_or(str::is_empty) {
        ctx.model = harness.model().map(str::to_string);
    }

    harness.ensure_ready(&ctx)?;
    let _scope = harness.attempt_scope(&ctx)?;

    let staged = stage_home(harness, &ctx)?;
    let home = harness.attempt_config_home(&ctx);

    let planted = match (&ctx.history, harness.session_format()) {
        (Some(turns), Some(fmt)) if !turns.is_empty() => {
            let planted = fmt
                .plant(&ctx, &home, &harness.skills_root(&ctx))
                .map_err(|e| {
                    HarnessError::config(format!("failed to plant session history: {e}"))
                })?;
            Some(planted)
        }
        _ => None,
    };

    let spec = harness.command(&ctx, planted.as_ref())?;
    let _cmd_cleanup = ScopeGuard::from_opt(spec.cleanup);
    let env = harness.environment(&ctx)?;

    if let Some(ref servers) = ctx.mcp_servers {
        if !servers.is_empty() {
            let opts = PreflightOptions {
                extra_path: &[],
                env: Some(&env),
                cwd: Some(Path::new(&ctx.workdir)),
                timeout: ctx.timeout as f64,
                speaks_modern: harness.speaks_modern_mcp(),
                sse: harness.sse_mcp(),
                signs_in: harness.signs_in_to_mcp(&ctx),
            };
            mcp::preflight_servers(servers, opts)?;
        }
    }

    let start = Instant::now();
    let mut proc = harness.execute(
        &spec.argv,
        &env,
        Path::new(&ctx.workdir),
        ctx.timeout,
        spec.stdin.as_deref(),
    );
    let duration = start.elapsed().as_secs_f64();
    drop(_cmd_cleanup);

    if proc.timed_out {
        proc = harness.recover_timed_out(proc, &ctx, &env);
    }

    let mut report = harness.read(&proc, &ctx);
    let refusal = if proc.timed_out {
        None
    } else {
        classify_refusal(harness, &proc, &report, None)
    };
    if let Some(ref r) = refusal {
        if r.kind == RefusalKind::Config {
            return Err(configuration_error(harness, &r.message, r, false));
        }
    }

    let parsed = !report.transcript.is_empty();
    if !parsed && !proc.stdout.is_empty() && harness.salvages_raw_stdout() {
        report.say(proc.stdout.clone());
    }

    let mut effort = report
        .resolved_effort
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| harness.effort().map(str::to_string));
    let mut effort_source = if report
        .resolved_effort
        .as_deref()
        .is_some_and(|s| !s.is_empty())
    {
        Some(EffortSource::Reported)
    } else if harness.effort().is_some() {
        Some(EffortSource::Named)
    } else {
        None
    };

    if effort.is_none() && ctx.user_customizations {
        if let Some((rel, key)) = harness.effort_setting() {
            if let Some(cfg) = json_dict_file(&home.join(rel)) {
                if let Some(val) = cfg
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    effort = Some(val.to_string());
                    effort_source = Some(EffortSource::Config);
                }
            }
        }
    }

    let answer = report.answer();
    let stderr_opt = (!proc.stderr.is_empty()).then(|| proc.stderr.clone());
    let error = if proc.timed_out {
        Some("timeout".to_string())
    } else {
        match harness.stderr_mode() {
            StderrMode::Always => stderr_opt,
            StderrMode::NonZero => (proc.returncode != 0).then_some(stderr_opt).flatten(),
            StderrMode::NonZeroEmpty => (proc.returncode != 0 && answer.is_empty())
                .then_some(stderr_opt)
                .flatten(),
        }
    };

    let loaded_user_customizations = staged.loaded(&report);
    let user_skill_names = staged.user_skill_names(&report);
    let builtin_skill_names = staged.builtin(&report);
    let tool_seconds = report.sanitized_tool_seconds();
    let resolved_model = report
        .resolved_model
        .filter(|s| !s.is_empty())
        .or(ctx.model);

    Ok(AttemptResult {
        transcript: report.transcript,
        final_output: answer,
        exit_code: proc.returncode,
        duration_seconds: duration,
        error,
        timed_out: proc.timed_out,
        resolved_model,
        effort,
        effort_source,
        usage: report.usage,
        cancelled: proc.cancelled,
        salvaged: !parsed,
        refusal,
        loaded_user_customizations,
        user_skill_names,
        user_skill_paths: staged.plugin_skill_paths,
        builtin_skill_names,
        tool_seconds,
    })
}

/// Shared `CliHarness::run_prompt` lifecycle (matching `caliper/harness/base.py` lines 634-688).
pub fn run_cli_prompt<H: CliHarnessHooks + ?Sized>(
    harness: &H,
    prompt: &str,
    model: Option<&str>,
    cwd: &Path,
    timeout: u64,
) -> Result<PromptResult, HarnessError> {
    let req = model
        .filter(|s| !s.is_empty())
        .or_else(|| harness.model())
        .map(str::to_string);

    let mut aborted: Option<HarnessError> = None;

    let calls = invoke_through_throttles(
        || -> PromptResult {
            let call = match harness.prompt_command(prompt, req.as_deref()) {
                Ok(c) => c,
                Err(HarnessError::Configuration(msg)) => {
                    return PromptResult {
                        text: String::new(),
                        resolved_model: req.clone(),
                        error: Some(msg),
                        refusal: None,
                        seconds: None,
                    };
                }
                Err(err) => {
                    aborted = Some(err);
                    return PromptResult::new("");
                }
            };
            let _cleanup = ScopeGuard::from_opt(call.cleanup);

            let env = match harness.prompt_environment() {
                Ok(e) => e,
                Err(err) => {
                    aborted = Some(err);
                    return PromptResult::new("");
                }
            };

            let start = Instant::now();
            let proc = harness.execute(&call.argv, &env, cwd, timeout, call.stdin.as_deref());
            let secs = start.elapsed().as_secs_f64();

            if proc.timed_out {
                return PromptResult {
                    text: String::new(),
                    resolved_model: req.clone(),
                    error: Some(format!(
                        "{} prompt call timed out after {timeout}s",
                        harness.name()
                    )),
                    refusal: None,
                    seconds: Some(secs),
                };
            }
            if proc.cancelled {
                aborted = Some(HarnessError::Cancelled(StepCancelled {
                    phase: "judge".to_string(),
                }));
                return PromptResult::new("");
            }

            let report = match call.read {
                Some(ref reader) => reader(&proc),
                None => harness.read_prompt(&proc),
            };
            let cli_text = if call.cli_errors_only {
                report.cli_errors.join("\n")
            } else {
                harness.cli_text(&proc, &report)
            };
            let resolved = report
                .resolved_model
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| req.clone());

            if let Some(refusal) = classify_refusal(harness, &proc, &report, Some(&cli_text)) {
                match refusal.kind {
                    RefusalKind::Config => {
                        let advice = refusal.message.replace("`--model ", "`--judge-model ");
                        let msg = format!("The {} judge cannot run.\n\n{advice}", harness.name());
                        aborted = Some(configuration_error(harness, &msg, &refusal, true));
                        return PromptResult::new("");
                    }
                    RefusalKind::Throttle => {
                        let err = format!(
                            "The {} judge was rate limited: {}",
                            harness.name(),
                            refusal.message
                        );
                        return PromptResult {
                            text: String::new(),
                            resolved_model: resolved,
                            error: Some(err),
                            refusal: Some(refusal),
                            seconds: Some(secs),
                        };
                    }
                    RefusalKind::SpendingCap => {
                        let err = refusal.message.clone();
                        return PromptResult {
                            text: String::new(),
                            resolved_model: resolved,
                            error: Some(err),
                            refusal: Some(refusal),
                            seconds: Some(secs),
                        };
                    }
                }
            }

            if proc.returncode != 0 {
                let err = if let Some(first) = report.cli_errors.first() {
                    first.clone()
                } else {
                    let sfx = if cli_text.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", truncate_chars(&cli_text, 200))
                    };
                    format!("{} judge exited {}{sfx}", harness.name(), proc.returncode)
                };
                return PromptResult {
                    text: String::new(),
                    resolved_model: resolved,
                    error: Some(err),
                    refusal: None,
                    seconds: Some(secs),
                };
            }

            PromptResult {
                text: report.answer(),
                resolved_model: resolved,
                error: None,
                refusal: None,
                seconds: Some(secs),
            }
        },
        |res| res.refusal.as_ref(),
        None,
        cancel::sleep_unless_stopped,
    );

    if let Some(err) = aborted {
        return Err(err);
    }

    let calls = calls.map_err(HarnessError::SpendingCap)?;
    let mut last = calls
        .last()
        .cloned()
        .unwrap_or_else(|| PromptResult::new(""));
    if last.refusal.is_some() && cancel::requested() {
        return Err(HarnessError::Cancelled(StepCancelled {
            phase: "judge".to_string(),
        }));
    }
    let spawned: Vec<f64> = calls.iter().filter_map(|c| c.seconds).collect();
    last.seconds = if spawned.is_empty() {
        None
    } else {
        Some(spawned.into_iter().sum())
    };
    Ok(last)
}

// ---------------------------------------------------------------------------
// Subprocess execution with live stdout line timestamping & cancellation
// ---------------------------------------------------------------------------

fn norm_bytes(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_string()
}

fn exit_code_of(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return -sig;
        }
    }
    -1
}

#[cfg(windows)]
fn get_env_path(env: &BTreeMap<String, String>) -> Option<&str> {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.as_str())
}

pub(crate) fn set_env_path(env: &mut BTreeMap<String, String>, path: String) {
    if cfg!(windows) {
        let keys: Vec<String> = env
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("PATH"))
            .cloned()
            .collect();
        for k in keys {
            env.remove(&k);
        }
    }
    env.insert("PATH".to_string(), path);
}

fn resolve_spawn_program(program: &str, env: &BTreeMap<String, String>, cwd: &Path) -> PathBuf {
    #[cfg(windows)]
    if !program.contains('/') && !program.contains('\\') {
        if let Some(path) = get_env_path(env) {
            if let Ok(found) = which::which_in(program, Some(path), cwd) {
                return found;
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (env, cwd);
    PathBuf::from(program)
}

#[cfg(windows)]
fn expand_cmd_dir_var(raw: &str, dir: &Path) -> PathBuf {
    for prefix in ["%~dp0\\", "%~dp0/", "%~dp0", "%dp0%\\", "%dp0%/", "%dp0%"] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            let trimmed = rest.trim_start_matches(['\\', '/']);
            return dir.join(trimmed);
        }
    }
    PathBuf::from(raw)
}

/// Unwrap `.cmd`/`.bat` launcher shims (npm or test scripts) so multi-line args bypass `cmd.exe`.
#[cfg(windows)]
pub(crate) fn unwrap_cmd_shim(
    program: &Path,
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Option<(PathBuf, Vec<String>)> {
    let ext = program.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("cmd") && !ext.eq_ignore_ascii_case("bat") {
        return None;
    }
    let meta = fs::metadata(program).ok()?;
    if meta.len() > 8192 {
        return None;
    }
    let dir = program.parent()?;
    let body = fs::read_to_string(program).ok()?;
    let last = body.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    let head = last.strip_suffix("%*")?.trim_end();

    // Standard npm global shim: `... "%_prog%" "<script>" %*`.
    if let Some((_, tail)) = head.rsplit_once("\"%_prog%\"") {
        let rest = tail.trim();
        let script_raw = rest.strip_prefix('"')?.strip_suffix('"')?;
        let script = expand_cmd_dir_var(script_raw, dir);
        let local_node = dir.join("node.exe");
        let exe = if local_node.is_file() {
            local_node
        } else {
            resolve_spawn_program("node", env, cwd)
        };
        return Some((exe, vec![script.to_string_lossy().into_owned()]));
    }

    // Direct 2-token launcher shim: `"<exe>" "<script>" %*`.
    let after_exe_open = head.strip_prefix('"')?;
    let (exe_raw, after_exe) = after_exe_open.split_once('"')?;
    let script_raw = after_exe.trim().strip_prefix('"')?.strip_suffix('"')?;
    let exe = resolve_spawn_program(exe_raw, env, cwd);
    let script = expand_cmd_dir_var(script_raw, dir);
    Some((exe, vec![script.to_string_lossy().into_owned()]))
}

/// Spawn `cmd` in its own session/pgrp, track via `cancel`, stream stdout with live per-line
/// monotonic arrival timestamps, capture stderr concurrently, and enforce timeout/cancellation.
pub fn execute_subprocess(
    backend_name: &str,
    cmd: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
    timeout_secs: u64,
    stdin: Option<&str>,
) -> ProcessResult {
    let Some((program, args)) = cmd.split_first() else {
        return ProcessResult {
            stdout: String::new(),
            stderr: format!("{backend_name} CLI failed: empty command"),
            returncode: 1,
            timed_out: false,
            cancelled: false,
            stdout_lines: None,
            end_monotonic: None,
        };
    };

    let tag = Uuid::new_v4().simple().to_string();

    let stdin_stdio = match stdin {
        None => Stdio::null(),
        Some(payload) => match make_stdin_file(cwd, payload) {
            Ok(file) => Stdio::from(file),
            Err(err) => {
                return ProcessResult {
                    stdout: String::new(),
                    stderr: format!("{backend_name} CLI failed: {err}"),
                    returncode: 1,
                    timed_out: false,
                    cancelled: false,
                    stdout_lines: None,
                    end_monotonic: None,
                };
            }
        },
    };

    let resolved_program = resolve_spawn_program(program, env, cwd);
    #[cfg(windows)]
    let (spawn_program, prefix_args) = unwrap_cmd_shim(&resolved_program, env, cwd)
        .unwrap_or_else(|| (resolved_program, Vec::new()));
    #[cfg(not(windows))]
    let (spawn_program, prefix_args): (PathBuf, Vec<String>) = (resolved_program, Vec::new());
    let mut command = Command::new(spawn_program);
    command
        .args(prefix_args)
        .args(args)
        .stdin(stdin_stdio)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .env(cancel::PROCESS_TAG, &tag);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and puts the subprocess in its own session/pgrp.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(err) => {
            return ProcessResult {
                stdout: String::new(),
                stderr: format!("{backend_name} CLI failed: {err}"),
                returncode: 1,
                timed_out: false,
                cancelled: false,
                stdout_lines: None,
                end_monotonic: None,
            };
        }
    };

    let handle = ProcessHandle::for_child(&child);
    let _guard = cancel::track_handle(&handle, true, Some(&tag));
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);

    communicate(&mut child, &handle, deadline)
}

fn make_stdin_file(cwd: &Path, payload: &str) -> io::Result<fs::File> {
    let mut file = match tempfile::tempfile_in(cwd) {
        Ok(f) => f,
        Err(_) => tempfile::tempfile()?,
    };
    file.write_all(payload.as_bytes())?;
    file.flush()?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

struct LineAccumulator {
    stdout_buf: Vec<u8>,
    stderr_buf: Vec<u8>,
    pending: Vec<u8>,
    lines: Vec<(f64, String)>,
}

impl LineAccumulator {
    fn new() -> Self {
        Self {
            stdout_buf: Vec::new(),
            stderr_buf: Vec::new(),
            pending: Vec::new(),
            lines: Vec::new(),
        }
    }

    fn push_stdout(&mut self, chunk: &[u8]) {
        self.stdout_buf.extend_from_slice(chunk);
        self.pending.extend_from_slice(chunk);
        if chunk.contains(&b'\n') {
            let now = monotonic_seconds();
            let mut start = 0;
            while let Some(rel) = self.pending[start..].iter().position(|&b| b == b'\n') {
                let end = start + rel;
                let line = String::from_utf8_lossy(&self.pending[start..end])
                    .trim_end_matches('\r')
                    .to_string();
                self.lines.push((now, line));
                start = end + 1;
            }
            self.pending.drain(..start);
        }
    }

    fn push_stderr(&mut self, chunk: &[u8]) {
        self.stderr_buf.extend_from_slice(chunk);
    }

    fn flush_pending(&mut self, now: f64) {
        if !self.pending.is_empty() {
            let line = String::from_utf8_lossy(&self.pending)
                .trim_end_matches('\r')
                .to_string();
            self.lines.push((now, line));
            self.pending.clear();
        }
    }
}

#[cfg(unix)]
fn set_nonblocking(fd: libc::c_int) {
    // SAFETY: fcntl on a valid open pipe file descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(unix)]
fn communicate(child: &mut Child, handle: &ProcessHandle, deadline: Instant) -> ProcessResult {
    use std::os::fd::AsRawFd;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    if let Some(ref p) = stdout_pipe {
        set_nonblocking(p.as_raw_fd());
    }
    if let Some(ref p) = stderr_pipe {
        set_nonblocking(p.as_raw_fd());
    }

    let mut acc = LineAccumulator::new();

    // Poll pipes and process exit for up to `step_limit`. Returns Some(ExitStatus) when done.
    let step = |child: &mut Child,
                stdout_pipe: &mut Option<std::process::ChildStdout>,
                stderr_pipe: &mut Option<std::process::ChildStderr>,
                acc: &mut LineAccumulator,
                step_limit: Duration|
     -> Option<ExitStatus> {
        let until = Instant::now() + step_limit;
        let mut buf = [0u8; 65536];

        while stdout_pipe.is_some() || stderr_pipe.is_some() {
            let now = Instant::now();
            if now >= until {
                return None;
            }
            let rem_ms = (until - now).as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
            let mut pfds = Vec::with_capacity(2);
            let mut tags = Vec::with_capacity(2);
            if let Some(ref p) = stdout_pipe {
                pfds.push(libc::pollfd {
                    fd: p.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                tags.push(0u8);
            }
            if let Some(ref p) = stderr_pipe {
                pfds.push(libc::pollfd {
                    fd: p.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                tags.push(1u8);
            }
            // SAFETY: pfds points to a valid slice of pollfd structs.
            let ready =
                unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, rem_ms) };
            if ready <= 0 {
                if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            for (i, pfd) in pfds.iter().enumerate() {
                if (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                    == 0
                {
                    continue;
                }
                let is_stdout = tags[i] == 0;
                // SAFETY: reading from a valid non-blocking pipe fd into buf.
                let n = unsafe {
                    libc::read(pfd.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len())
                };
                if n > 0 {
                    let chunk = &buf[..n as usize];
                    if is_stdout {
                        acc.push_stdout(chunk);
                    } else {
                        acc.push_stderr(chunk);
                    }
                } else if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::Interrupted
                    {
                        continue;
                    }
                    if is_stdout {
                        *stdout_pipe = None;
                        acc.flush_pending(monotonic_seconds());
                    } else {
                        *stderr_pipe = None;
                    }
                } else if is_stdout {
                    *stdout_pipe = None;
                    acc.flush_pending(monotonic_seconds());
                } else {
                    *stderr_pipe = None;
                }
            }
        }

        // All pipes are closed; wait until process exits or `until` elapses.
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {
                    if Instant::now() >= until {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        }
    };

    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        let slice = rem
            .min(Duration::from_millis(100))
            .max(Duration::from_millis(1));
        if let Some(status) = step(child, &mut stdout_pipe, &mut stderr_pipe, &mut acc, slice) {
            handle.mark_exited();
            let end = monotonic_seconds();
            acc.flush_pending(end);
            let killed = cancel::was_killed(handle.id());
            return ProcessResult {
                stdout: norm_bytes(&acc.stdout_buf),
                stderr: norm_bytes(&acc.stderr_buf),
                returncode: exit_code_of(status),
                timed_out: false,
                cancelled: killed,
                stdout_lines: Some(acc.lines),
                end_monotonic: Some(end),
            };
        }

        let interrupted = cancel::requested();
        if !interrupted && Instant::now() < deadline {
            continue;
        }

        cancel::kill_handle(handle);
        let drained_status = step(
            child,
            &mut stdout_pipe,
            &mut stderr_pipe,
            &mut acc,
            DRAIN_TIMEOUT,
        );
        if drained_status.is_none() {
            drop(stdout_pipe.take());
            drop(stderr_pipe.take());
            let _ = child.kill();
            let _ = child.wait();
        }
        handle.mark_exited();

        let end = monotonic_seconds();
        acc.flush_pending(end);
        if interrupted {
            return ProcessResult {
                stdout: String::new(),
                stderr: "interrupted".to_string(),
                returncode: -9,
                timed_out: false,
                cancelled: true,
                stdout_lines: None,
                end_monotonic: Some(end),
            };
        }
        return ProcessResult {
            stdout: norm_bytes(&acc.stdout_buf),
            stderr: norm_bytes(&acc.stderr_buf),
            returncode: 124,
            timed_out: true,
            cancelled: false,
            stdout_lines: Some(acc.lines),
            end_monotonic: Some(end),
        };
    }
}

#[cfg(not(unix))]
fn communicate(child: &mut Child, handle: &ProcessHandle, deadline: Instant) -> ProcessResult {
    use std::io::Read;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };

    let acc = Arc::new(Mutex::new(LineAccumulator::new()));
    let stopped = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();

    if let Some(mut out) = child.stdout.take() {
        let acc = Arc::clone(&acc);
        let stopped = Arc::clone(&stopped);
        readers.push(std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while !stopped.load(Ordering::Relaxed) {
                match out.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut guard) = acc.lock() {
                            guard.push_stdout(&buf[..n]);
                        }
                    }
                }
            }
            if let Ok(mut guard) = acc.lock() {
                guard.flush_pending(monotonic_seconds());
            }
        }));
    }

    if let Some(mut err) = child.stderr.take() {
        let acc = Arc::clone(&acc);
        let stopped = Arc::clone(&stopped);
        readers.push(std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while !stopped.load(Ordering::Relaxed) {
                match err.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut guard) = acc.lock() {
                            guard.push_stderr(&buf[..n]);
                        }
                    }
                }
            }
        }));
    }

    let mut exit_status: Option<ExitStatus> = None;
    let mut interrupted = false;
    loop {
        if let Ok(Some(st)) = child.try_wait() {
            exit_status = Some(st);
            break;
        }
        if cancel::requested() {
            interrupted = true;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    if exit_status.is_none() {
        cancel::kill_handle(handle);
        let _ = child.wait();
        stopped.store(true, Ordering::SeqCst);
    }
    handle.mark_exited();

    for reader in readers {
        let _ = reader.join();
    }

    let end = monotonic_seconds();
    let mut guard = acc.lock().unwrap_or_else(|e| e.into_inner());
    guard.flush_pending(end);

    if let Some(status) = exit_status {
        let killed = cancel::was_killed(handle.id());
        return ProcessResult {
            stdout: norm_bytes(&guard.stdout_buf),
            stderr: norm_bytes(&guard.stderr_buf),
            returncode: exit_code_of(status),
            timed_out: false,
            cancelled: killed,
            stdout_lines: Some(guard.lines.clone()),
            end_monotonic: Some(end),
        };
    }

    if interrupted {
        ProcessResult {
            stdout: String::new(),
            stderr: "interrupted".to_string(),
            returncode: -9,
            timed_out: false,
            cancelled: true,
            stdout_lines: None,
            end_monotonic: Some(end),
        }
    } else {
        ProcessResult {
            stdout: norm_bytes(&guard.stdout_buf),
            stderr: norm_bytes(&guard.stderr_buf),
            returncode: 124,
            timed_out: true,
            cancelled: false,
            stdout_lines: Some(guard.lines.clone()),
            end_monotonic: Some(end),
        }
    }
}
