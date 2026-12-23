//! Shared test harnesses, judges, fixtures, and environment guards for `caliper-harness` tests.

#![allow(dead_code)]

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use caliper_core::{
    AttemptResult, ConversationTurn, EvalSpec, JudgeResult, McpServer, PlantedTurn, PromptResult,
    RunContext, SandboxConfig, SkillEntry, SkillRef, TaskSpec, TokenUsage,
};
use caliper_domain::attempt::AttemptWorkdirLike;
use caliper_harness::{HarnessBackend, HarnessError, Judge};
use indexmap::IndexMap;

/// Serialize tests within a test binary that mutate process-global env vars or `cancel` state.
pub fn global_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// RAII env var override that restores the prior value on drop.
pub struct EnvGuard {
    saved: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    pub fn new() -> Self {
        Self { saved: Vec::new() }
    }

    pub fn set(&mut self, key: &str, val: &str) {
        self.save_once(key);
        std::env::set_var(key, val);
        #[cfg(windows)]
        if key == "HOME" {
            self.save_once("USERPROFILE");
            std::env::set_var("USERPROFILE", val);
        }
    }

    pub fn remove(&mut self, key: &str) {
        self.save_once(key);
        std::env::remove_var(key);
    }

    fn save_once(&mut self, key: &str) {
        if !self.saved.iter().any(|(k, _)| k == key) {
            self.saved.push((key.to_string(), std::env::var(key).ok()));
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, old) in self.saved.iter().rev() {
            match old {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

pub fn canon(path: &Path) -> PathBuf {
    let p = std::fs::canonicalize(path).unwrap();
    #[cfg(windows)]
    if let Some(raw) = p.to_str() {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

pub fn python_bin() -> &'static str {
    if cfg!(windows) {
        "python"
    } else {
        "python3"
    }
}

/// Write a Python fake-CLI script that executes on both Unix (`0o755`) and Windows (`.cmd` shim).
pub fn write_python_cli(path: &Path, body: &str) -> PathBuf {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_path_buf()
    }
    #[cfg(windows)]
    {
        let py_path = path.with_extension("py");
        let cmd_path = path.with_extension("cmd");
        std::fs::write(&py_path, body).unwrap();
        let py_exe = std::env::var_os("PATH")
            .and_then(|p| {
                std::env::split_paths(&p)
                    .map(|dir| dir.join("python.exe"))
                    .find(|cand| cand.is_file())
            })
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "python".to_string());
        let py_name = py_path.file_name().unwrap().to_string_lossy();
        let shim = format!("@echo off\r\n\"{py_exe}\" \"%~dp0\\{py_name}\" %*\r\n");
        std::fs::write(&cmd_path, shim).unwrap();
        cmd_path
    }
}

pub fn echo_server_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/mcp/echo_server.py")
        .canonicalize()
        .expect("echo_server.py fixture must exist")
}

pub fn run_context(isolated_home: impl Into<String>, workdir: impl Into<String>) -> RunContext {
    RunContext {
        task_id: "task-001".to_string(),
        attempt: 1,
        prompt: "Do the thing".to_string(),
        skill_refs: Vec::new(),
        model: None,
        timeout: 30,
        isolated_home: isolated_home.into(),
        workdir: workdir.into(),
        extra_path: Vec::new(),
        forbidden_files: Vec::new(),
        mcp_servers: None,
        user_customizations: false,
        spec_mcp_names: BTreeSet::new(),
        spec_skill_names: BTreeSet::new(),
        history: None,
    }
}

pub fn agent_result(output: &str) -> AttemptResult {
    let mut res = AttemptResult::new(
        vec![ConversationTurn::new("assistant", output)],
        output,
        0,
        0.05,
    );
    res.usage = Some(TokenUsage {
        input_tokens: Some(10),
        output_tokens: Some(5),
        cache_read_tokens: None,
        cache_creation_tokens: None,
    });
    res
}

pub fn failed_result(error: &str) -> AttemptResult {
    let mut res = AttemptResult::new(Vec::new(), "", 1, 0.05);
    res.error = Some(error.to_string());
    res
}

pub fn simple_task(id: &str, name: &str) -> TaskSpec {
    TaskSpec {
        id: id.to_string(),
        name: name.to_string(),
        history: None,
        prompt: "Do the thing".to_string(),
        expect: None,
        assert_script: Some("assert True".to_string()),
        activates: None,
        setup: None,
        cleanup: None,
    }
}

pub fn simple_spec(tasks: Vec<TaskSpec>) -> EvalSpec {
    EvalSpec {
        skills: Vec::new(),
        sandbox: SandboxConfig::default(),
        mcp: IndexMap::new(),
        user_customizations: None,
        tasks,
        has_mcp_field: false,
    }
}

pub fn write_skill(dir: &Path, name: &str, body: &str) -> PathBuf {
    let skill_dir = dir.join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    let md = skill_dir.join("SKILL.md");
    std::fs::write(
        &md,
        format!("---\nname: {name}\ndescription: test\n---\n\n{body}\n"),
    )
    .unwrap();
    md
}

pub fn skill_entry(rel: &str) -> SkillEntry {
    SkillEntry::Path(rel.to_string())
}

pub fn skill_ref(name: &str, md: PathBuf) -> SkillRef {
    SkillRef::from_path(name, md)
}

/// One request a [`FakeHttpMcp`] received.
#[derive(Debug, Clone)]
pub struct HttpCall {
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpCall {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A local HTTP server that answers every request with `reply`: status, headers, body.
pub struct FakeHttpMcp {
    pub url: String,
    server: Arc<tiny_http::Server>,
    calls: Arc<Mutex<Vec<HttpCall>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

pub type HttpReply = (u16, Vec<(&'static str, String)>, String);

impl FakeHttpMcp {
    pub fn new(reply: impl Fn(&HttpCall) -> HttpReply + Send + 'static) -> Self {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (srv, log) = (server.clone(), calls.clone());
        let thread = std::thread::spawn(move || {
            for mut req in srv.incoming_requests() {
                let mut body = String::new();
                req.as_reader().read_to_string(&mut body).unwrap();
                let call = HttpCall {
                    method: req.method().to_string(),
                    headers: req
                        .headers()
                        .iter()
                        .map(|h| (h.field.to_string(), h.value.to_string()))
                        .collect(),
                    body,
                };
                let (status, headers, text) = reply(&call);
                log.lock().unwrap().push(call);
                let mut resp = tiny_http::Response::from_string(text).with_status_code(status);
                for (k, v) in headers {
                    resp.add_header(tiny_http::Header::from_bytes(k, v).unwrap());
                }
                let _ = req.respond(resp);
            }
        });
        Self {
            url: format!("http://{}/mcp", server.server_addr()),
            server,
            calls,
            thread: Some(thread),
        }
    }

    /// A healthy server that answers `initialize` in plain JSON.
    pub fn healthy() -> Self {
        Self::new(|_| (200, json_type(), HTTP_INIT.to_string()))
    }

    pub fn calls(&self) -> Vec<HttpCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl Drop for FakeHttpMcp {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub const HTTP_INIT: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"t","version":"1"}}}"#;

pub fn json_type() -> Vec<(&'static str, String)> {
    vec![("Content-Type", "application/json".to_string())]
}

pub fn mcp_stdio(cmd: &str, args: Vec<&str>) -> McpServer {
    let mut s = McpServer::stdio(cmd);
    s.args = args.into_iter().map(str::to_string).collect();
    s
}

type RunHandler = Box<dyn Fn(&RunContext) -> Result<AttemptResult, HarnessError> + Send + Sync>;
type PromptHandler =
    Box<dyn Fn(&str, &Path, u64) -> Result<PromptResult, HarnessError> + Send + Sync>;

/// Configurable in-memory harness for runner, environment, and judge tests.
pub struct ScriptedHarness {
    pub name: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub supports_mcp: bool,
    pub mcp_unsupported_hint: Option<String>,
    pub supports_history: bool,
    pub history_unsupported_hint: Option<String>,
    pub activation_tools: HashSet<String>,
    pub cli_version: Option<String>,
    pub contexts: Arc<Mutex<Vec<RunContext>>>,
    pub prompts: Arc<Mutex<Vec<String>>>,
    pub calls: Arc<AtomicUsize>,
    run_handler: RunHandler,
    prompt_handler: PromptHandler,
}

impl Default for ScriptedHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptedHarness {
    pub fn new() -> Self {
        Self {
            name: "scripted".to_string(),
            model: None,
            effort: None,
            supports_mcp: false,
            mcp_unsupported_hint: None,
            supports_history: false,
            history_unsupported_hint: None,
            activation_tools: HashSet::new(),
            cli_version: None,
            contexts: Arc::new(Mutex::new(Vec::new())),
            prompts: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(AtomicUsize::new(0)),
            run_handler: Box::new(|_| Ok(agent_result("done"))),
            prompt_handler: Box::new(|_, _, _| {
                Ok(PromptResult::new(
                    r#"{"mode": "verdict", "passed": true, "reasoning": "ok"}"#,
                ))
            }),
        }
    }

    pub fn with_result(mut self, res: AttemptResult) -> Self {
        self.run_handler = Box::new(move |_| Ok(res.clone()));
        self
    }

    pub fn with_run_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(&RunContext) -> Result<AttemptResult, HarnessError> + Send + Sync + 'static,
    {
        self.run_handler = Box::new(f);
        self
    }

    pub fn with_prompt_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(&str, &Path, u64) -> Result<PromptResult, HarnessError> + Send + Sync + 'static,
    {
        self.prompt_handler = Box::new(f);
        self
    }

    pub fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    pub fn recorded_contexts(&self) -> Vec<RunContext> {
        self.contexts.lock().unwrap().clone()
    }

    pub fn recorded_prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }
}

impl HarnessBackend for ScriptedHarness {
    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    fn supports_mcp(&self) -> bool {
        self.supports_mcp
    }

    fn mcp_unsupported_hint(&self) -> Option<&str> {
        self.mcp_unsupported_hint.as_deref()
    }

    fn supports_history(&self) -> bool {
        self.supports_history
    }

    fn history_unsupported_hint(&self) -> Option<&str> {
        self.history_unsupported_hint.as_deref()
    }

    fn activation_tool_names(&self) -> HashSet<String> {
        self.activation_tools.clone()
    }

    fn cli_version(&self, _prompt: bool) -> Option<String> {
        self.cli_version.clone()
    }

    fn run(&self, ctx: &RunContext) -> Result<AttemptResult, HarnessError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.contexts.lock().unwrap().push(ctx.clone());
        (self.run_handler)(ctx)
    }

    fn run_prompt(
        &self,
        prompt: &str,
        cwd: &Path,
        timeout: u64,
    ) -> Result<PromptResult, HarnessError> {
        self.prompts.lock().unwrap().push(prompt.to_string());
        (self.prompt_handler)(prompt, cwd, timeout)
    }
}

type EvalHandler = Box<
    dyn Fn(
            &TaskSpec,
            &[ConversationTurn],
            &dyn AttemptWorkdirLike,
            Option<&[PlantedTurn]>,
        ) -> Result<JudgeResult, HarnessError>
        + Send
        + Sync,
>;

/// Configurable in-memory judge for runner tests.
pub struct ScriptedJudge {
    pub backend: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub prompt_version: Option<String>,
    pub cli_version: Option<String>,
    pub calls: Arc<AtomicUsize>,
    handler: EvalHandler,
}

impl Default for ScriptedJudge {
    fn default() -> Self {
        Self::new(true)
    }
}

impl ScriptedJudge {
    pub fn new(passed: bool) -> Self {
        Self {
            backend: "test".to_string(),
            model: None,
            effort: None,
            prompt_version: None,
            cli_version: None,
            calls: Arc::new(AtomicUsize::new(0)),
            handler: Box::new(move |_, _, _, _| Ok(JudgeResult::new(passed))),
        }
    }

    pub fn with_eval_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(
                &TaskSpec,
                &[ConversationTurn],
                &dyn AttemptWorkdirLike,
                Option<&[PlantedTurn]>,
            ) -> Result<JudgeResult, HarnessError>
            + Send
            + Sync
            + 'static,
    {
        self.handler = Box::new(f);
        self
    }

    pub fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Judge for ScriptedJudge {
    fn backend(&self) -> &str {
        &self.backend
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    fn prompt_version(&self) -> Option<&str> {
        self.prompt_version.as_deref()
    }

    fn cli_version(&self) -> Option<String> {
        self.cli_version.clone()
    }

    fn evaluate(
        &self,
        task: &TaskSpec,
        transcript: &[ConversationTurn],
        workdir: &dyn AttemptWorkdirLike,
        history: Option<&[PlantedTurn]>,
    ) -> Result<JudgeResult, HarnessError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        (self.handler)(task, transcript, workdir, history)
    }
}
