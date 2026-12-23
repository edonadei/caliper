//! Shared MCP path anchoring, secret interpolation, merging, and preflight (docs/adr/0009, 0011, 0035).

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use caliper_core::{McpServer, RunContext};
use caliper_runtime::cancel::{self, ProcessHandle};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use thiserror::Error;

use crate::base::HarnessError;
use crate::mcp_remote;
use crate::path_util::resolve_path;

const KNOWN_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
pub(crate) const MODERN_VERSION: &str = "2026-07-28";
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0; // 2^53 - 1

fn env_var_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").expect("valid env var regex"))
}

/// Cooperative cancellation while checking a declared MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("MCP preflight interrupted")]
pub struct McpPreflightInterrupted;

/// Anchor explicitly relative (`./` or `../`) stdio `command` and `args` paths to `spec_dir`.
pub fn resolve_declared_paths(
    declared: &IndexMap<String, McpServer>,
    spec_dir: &Path,
) -> IndexMap<String, McpServer> {
    let fix = |val: &str| -> String {
        if val.starts_with("./") || val.starts_with("../") {
            resolve_path(&spec_dir.join(val))
                .to_string_lossy()
                .into_owned()
        } else {
            val.to_string()
        }
    };

    let mut out = IndexMap::with_capacity(declared.len());
    for (name, srv) in declared {
        if srv.is_remote() {
            out.insert(name.clone(), srv.clone());
            continue;
        }
        let mut updated = srv.clone();
        updated.command = srv.command.as_deref().map(fix);
        updated.args = srv.args.iter().map(|a| fix(a)).collect();
        out.insert(name.clone(), updated);
    }
    out
}

/// Resolve `${VAR}` references in `value` from the current process environment (docs/adr/0009).
pub fn interpolate(
    value: &str,
    server_name: &str,
    field_label: &str,
) -> Result<String, HarnessError> {
    let re = env_var_re();
    let mut out = String::with_capacity(value.len());
    let mut last = 0;
    for caps in re.captures_iter(value) {
        let m = caps.get(0).expect("full match");
        let var = caps.get(1).expect("var capture").as_str();
        out.push_str(&value[last..m.start()]);
        match std::env::var(var) {
            Ok(resolved) => out.push_str(&resolved),
            Err(_) => {
                return Err(HarnessError::Configuration(format!(
                    "MCP server '{server_name}' needs env var {var} (referenced by {field_label}), \
                     but it is not set.\n\nexport {var}=... and rerun caliper."
                )));
            }
        }
        last = m.end();
    }
    out.push_str(&value[last..]);
    Ok(out)
}

/// Alias for [`interpolate`].
pub fn interpolate_value(
    value: &str,
    server_name: &str,
    field_label: &str,
) -> Result<String, HarnessError> {
    interpolate(value, server_name, field_label)
}

/// Declared MCP server with all `${VAR}` references resolved to concrete strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMcpServer {
    pub transport: String,
    pub is_remote: bool,
    pub url: Option<String>,
    pub headers: IndexMap<String, String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: IndexMap<String, String>,
}

impl ResolvedMcpServer {
    /// Render the default MCP server JSON entry (omitting empty optional collections).
    pub fn entry(&self) -> Map<String, Value> {
        let mut out = Map::new();
        if self.is_remote {
            if let Some(ref url) = self.url {
                out.insert("url".to_string(), Value::String(url.clone()));
            }
            if !self.headers.is_empty() {
                let hdrs: Map<String, Value> = self
                    .headers
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                    .collect();
                out.insert("headers".to_string(), Value::Object(hdrs));
            }
        } else {
            if let Some(ref cmd) = self.command {
                out.insert("command".to_string(), Value::String(cmd.clone()));
            }
            if !self.args.is_empty() {
                out.insert(
                    "args".to_string(),
                    Value::Array(self.args.iter().cloned().map(Value::String).collect()),
                );
            }
            if !self.env.is_empty() {
                let env_map: Map<String, Value> = self
                    .env
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                    .collect();
                out.insert("env".to_string(), Value::Object(env_map));
            }
        }
        out
    }
}

/// Interpolate declared MCP servers at the harness boundary.
pub fn resolve_servers(
    declared: Option<&IndexMap<String, McpServer>>,
) -> Result<IndexMap<String, ResolvedMcpServer>, HarnessError> {
    let mut out = IndexMap::new();
    let Some(servers) = declared else {
        return Ok(out);
    };
    for (name, srv) in servers {
        if srv.is_remote() {
            let raw_url = srv.url.as_deref().unwrap_or("");
            let url = interpolate(raw_url, name, "url")?;
            let mut headers = IndexMap::with_capacity(srv.headers.len());
            for (k, v) in &srv.headers {
                let label = format!("headers.{k}");
                headers.insert(k.clone(), interpolate(v, name, &label)?);
            }
            out.insert(
                name.clone(),
                ResolvedMcpServer {
                    transport: srv.transport.clone(),
                    is_remote: true,
                    url: Some(url),
                    headers,
                    command: None,
                    args: Vec::new(),
                    env: IndexMap::new(),
                },
            );
        } else {
            let mut env = IndexMap::with_capacity(srv.env.len());
            for (k, v) in &srv.env {
                let label = format!("env.{k}");
                env.insert(k.clone(), interpolate(v, name, &label)?);
            }
            out.insert(
                name.clone(),
                ResolvedMcpServer {
                    transport: srv.transport.clone(),
                    is_remote: false,
                    url: None,
                    headers: IndexMap::new(),
                    command: srv.command.clone(),
                    args: srv.args.clone(),
                    env,
                },
            );
        }
    }
    Ok(out)
}

/// Merge user MCP servers under declared ones when `user_customizations` is enabled,
/// keeping ablated spec servers excluded (docs/adr/0028).
pub fn merge_user_servers(
    user_servers: Option<&Value>,
    declared: &Map<String, Value>,
    ctx: &RunContext,
) -> Map<String, Value> {
    if !ctx.user_customizations {
        return declared.clone();
    }
    let Some(user_map) = user_servers.and_then(Value::as_object) else {
        return declared.clone();
    };
    let mut merged = Map::new();
    for (k, v) in user_map {
        if !ctx.spec_mcp_names.contains(k) {
            merged.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in declared {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

/// How a backend's agent reaches a server on the older HTTP+SSE transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseMcp {
    Unsupported,
    /// Tries Streamable HTTP first, whatever the spec's `type`.
    Fallback,
    /// Goes straight to SSE for `type: sse`, and falls back to it for `type: http`.
    ByType,
}

/// Options controlling MCP server preflight.
#[derive(Debug, Clone, Copy)]
pub struct PreflightOptions<'a> {
    pub extra_path: &'a [String],
    pub env: Option<&'a BTreeMap<String, String>>,
    pub cwd: Option<&'a Path>,
    pub timeout: f64,
    pub speaks_modern: bool,
    pub sse: SseMcp,
    /// The agent can sign in to a remote server itself, so a 401 or 403 may not be a failure.
    pub signs_in: bool,
}

impl Default for PreflightOptions<'_> {
    fn default() -> Self {
        Self {
            extra_path: &[],
            env: None,
            cwd: None,
            timeout: 15.0,
            speaks_modern: false,
            sse: SseMcp::Fallback,
            signs_in: false,
        }
    }
}

/// Verify each declared MCP server answers before the agent starts (docs/adr/0035).
pub fn preflight_servers(
    declared: &IndexMap<String, McpServer>,
    options: PreflightOptions<'_>,
) -> Result<(), HarnessError> {
    let timeout = options.timeout.max(0.0);
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    let resolved = resolve_servers(Some(declared))?;

    for (name, server) in &resolved {
        stop_if_cancelled()?;
        if server.is_remote {
            mcp_remote::check(server, name, &options, deadline)?;
            continue;
        }

        if options.speaks_modern {
            let mut need_fresh_legacy = false;
            {
                let mut sess = Session::spawn(server, name, &options, deadline, timeout)?;
                match sess.probe()? {
                    Some(resp) => {
                        if let Some(disc) = sess.discovery(&resp)? {
                            let caps = disc
                                .get("capabilities")
                                .and_then(Value::as_object)
                                .cloned()
                                .unwrap_or_default();
                            sess.check_tools(&caps, Some(modern_meta()))?;
                            sess.still_running("discovery")?;
                        } else {
                            sess.legacy(None)?;
                        }
                    }
                    None => {
                        need_fresh_legacy = true;
                    }
                }
            }
            if need_fresh_legacy {
                let mut sess = Session::spawn(server, name, &options, deadline, timeout)?;
                sess.legacy(None)?;
            }
        } else {
            let mut sess = Session::spawn(server, name, &options, deadline, timeout)?;
            let resp = sess
                .call("initialize", Some(init_params()), CallMode::Normal)
                .map_err(|e| e.into_harness_error(name))?;
            if resp.contains_key("result") {
                sess.legacy(Some(resp))?;
                continue;
            }
            let probe_resp = sess.probe()?;
            let speaks_modern_only = match probe_resp {
                Some(r) => sess.discovery(&r)?.is_some(),
                None => false,
            };
            if speaks_modern_only {
                return Err(sess.fail(&format!(
                    "speaks only MCP {MODERN_VERSION}, which this backend's agent cannot connect \
                     to. Use a server that also answers initialize, or a backend that speaks {MODERN_VERSION}."
                )));
            }
            return Err(sess.fail("rejected initialize"));
        }
    }

    Ok(())
}

pub(crate) fn stop_if_cancelled() -> Result<(), HarnessError> {
    if cancel::requested() {
        return Err(HarnessError::PreflightInterrupted(McpPreflightInterrupted));
    }
    Ok(())
}

pub(crate) fn server_error(name: &str, detail: &str) -> HarnessError {
    HarnessError::Configuration(format!("MCP server '{name}' {detail}"))
}

fn client_info() -> Value {
    json!({"name": "caliper-preflight", "version": "1"})
}

pub(crate) fn init_params() -> Value {
    json!({
        "protocolVersion": "2025-03-26",
        "capabilities": {},
        "clientInfo": client_info(),
    })
}

pub(crate) fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_VERSION,
        "io.modelcontextprotocol/clientInfo": client_info(),
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

fn format_g(val: f64) -> String {
    if val.fract() == 0.0 && val.abs() < 1e15 {
        format!("{}", val as i64)
    } else {
        format!("{val}")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallMode {
    Normal,
    Notify,
    Discover,
}

enum CallError {
    Harness(HarnessError),
    ProtocolIo(String),
}

impl CallError {
    fn into_harness_error(self, server_name: &str) -> HarnessError {
        match self {
            Self::Harness(err) => err,
            Self::ProtocolIo(exc) => HarnessError::Configuration(format!(
                "MCP server '{server_name}' failed to start: {exc}"
            )),
        }
    }
}

struct SessionIo {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

struct Session {
    child: Child,
    handle: ProcessHandle,
    _track: cancel::TrackGuard,
    _tmp: tempfile::TempDir,
    io: Option<SessionIo>,
    name: String,
    deadline: Instant,
    timeout: f64,
    next_id: u64,
}

impl Session {
    fn spawn(
        srv: &ResolvedMcpServer,
        name: &str,
        options: &PreflightOptions<'_>,
        deadline: Instant,
        timeout: f64,
    ) -> Result<Self, HarnessError> {
        let tmp = tempfile::Builder::new()
            .prefix("caliper-mcp-preflight-")
            .tempdir()
            .map_err(|e| {
                HarnessError::Configuration(format!("MCP server '{name}' failed to start: {e}"))
            })?;

        let mut proc_env = match options.env {
            Some(env) => env.clone(),
            None => {
                let sep = if cfg!(windows) { ";" } else { ":" };
                let mut parts: Vec<String> = options.extra_path.to_vec();
                parts.push(std::env::var("PATH").unwrap_or_default());
                let mut m = BTreeMap::new();
                m.insert(
                    "HOME".to_string(),
                    tmp.path().to_string_lossy().into_owned(),
                );
                m.insert("PATH".to_string(), parts.join(sep));
                #[cfg(windows)]
                if let Ok(sr) = std::env::var("SystemRoot") {
                    m.insert("SystemRoot".to_string(), sr);
                }
                m
            }
        };
        for (k, v) in &srv.env {
            proc_env.insert(k.clone(), v.clone());
        }

        let raw_cmd = srv.command.as_deref().unwrap_or("");
        let cwd = options.cwd.unwrap_or_else(|| tmp.path());
        let resolved_cmd = which::which_in(raw_cmd, proc_env.get("PATH"), cwd)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| raw_cmd.to_string());

        let mut command = Command::new(&resolved_cmd);
        command
            .args(&srv.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .current_dir(cwd)
            .env_clear()
            .envs(&proc_env);

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid puts the preflight MCP server in its own session/pgrp for clean teardown.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        let mut child = command.spawn().map_err(|e| {
            HarnessError::Configuration(format!("MCP server '{name}' failed to start: {e}"))
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            HarnessError::Configuration(format!("MCP server '{name}' failed to start: no stdin"))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            HarnessError::Configuration(format!("MCP server '{name}' failed to start: no stdout"))
        })?;

        let handle = ProcessHandle::for_child(&child);
        let track = cancel::track_handle(&handle, true, None);

        Ok(Self {
            child,
            handle,
            _track: track,
            _tmp: tmp,
            io: Some(SessionIo {
                stdin,
                stdout: BufReader::new(stdout),
            }),
            name: name.to_string(),
            deadline,
            timeout,
            next_id: 0,
        })
    }

    fn fail(&self, detail: &str) -> HarnessError {
        server_error(&self.name, detail)
    }

    fn unsupported(&self, supported: Option<&Value>) -> HarnessError {
        let extra = match supported.and_then(Value::as_array) {
            Some(list) if !list.is_empty() => {
                let items: Vec<String> = list
                    .iter()
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect();
                format!(" (it supports {})", items.join(", "))
            }
            _ => String::new(),
        };
        self.fail(&format!("does not support MCP {MODERN_VERSION}{extra}"))
    }

    fn call(
        &mut self,
        method: &str,
        params: Option<Value>,
        mode: CallMode,
    ) -> Result<Map<String, Value>, CallError> {
        let notify = mode == CallMode::Notify;
        let discover = mode == CallMode::Discover;

        let mut req = Map::new();
        req.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
        req.insert("method".to_string(), Value::String(method.to_string()));
        let req_id = if !notify {
            self.next_id += 1;
            req.insert("id".to_string(), Value::from(self.next_id));
            Some(self.next_id)
        } else {
            None
        };
        if let Some(p) = params {
            req.insert("params".to_string(), p);
        }

        let Some(mut io_pair) = self.io.take() else {
            return Err(CallError::Harness(self.fail("closed unexpectedly")));
        };

        let srv_name = self.name.clone();
        let method_owned = method.to_string();
        let (tx, rx) = mpsc::sync_channel::<(Result<Map<String, Value>, CallError>, SessionIo)>(1);

        std::thread::spawn(move || {
            let send = |stdin: &mut ChildStdin, msg: &Value| -> io::Result<()> {
                let line = serde_json::to_string(msg)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                stdin.write_all(line.as_bytes())?;
                stdin.write_all(b"\n")?;
                stdin.flush()
            };

            let result = (|| -> Result<Map<String, Value>, CallError> {
                send(&mut io_pair.stdin, &Value::Object(req))
                    .map_err(|e| CallError::ProtocolIo(e.to_string()))?;
                if notify {
                    return Ok(Map::new());
                }

                let mut line = String::new();
                loop {
                    line.clear();
                    let n = io_pair
                        .stdout
                        .read_line(&mut line)
                        .map_err(|e| CallError::ProtocolIo(e.to_string()))?;
                    if n == 0 {
                        if cancel::requested() {
                            return Err(CallError::Harness(HarnessError::PreflightInterrupted(
                                McpPreflightInterrupted,
                            )));
                        }
                        return Err(CallError::Harness(HarnessError::Configuration(format!(
                            "MCP server '{srv_name}' exited before answering {method_owned}"
                        ))));
                    }
                    let parsed: Value = serde_json::from_str(&line)
                        .map_err(|e| CallError::ProtocolIo(e.to_string()))?;
                    let Value::Object(resp) = parsed else {
                        return Err(CallError::Harness(HarnessError::Configuration(format!(
                            "MCP server '{srv_name}' sent an invalid response"
                        ))));
                    };
                    if resp.contains_key("method") && resp.contains_key("id") {
                        let is_ping = resp.get("method").and_then(Value::as_str) == Some("ping");
                        let reply = if is_ping {
                            json!({
                                "jsonrpc": "2.0",
                                "id": resp.get("id").cloned().unwrap_or(Value::Null),
                                "result": {}
                            })
                        } else {
                            json!({
                                "jsonrpc": "2.0",
                                "id": resp.get("id").cloned().unwrap_or(Value::Null),
                                "error": {"code": -32601, "message": "Method not found"}
                            })
                        };
                        send(&mut io_pair.stdin, &reply)
                            .map_err(|e| CallError::ProtocolIo(e.to_string()))?;
                    } else if let Some(expected_id) = req_id {
                        if resp.get("id").and_then(Value::as_u64) == Some(expected_id) {
                            let bad_ver =
                                resp.get("jsonrpc").and_then(Value::as_str) != Some("2.0");
                            let both = resp.contains_key("result")
                                && resp.get("error").is_some_and(|v| !v.is_null());
                            if bad_ver || both {
                                return Err(CallError::Harness(HarnessError::Configuration(
                                    format!(
                                        "MCP server '{srv_name}' sent an invalid response to {method_owned}"
                                    ),
                                )));
                            }
                            return Ok(resp);
                        }
                    }
                }
            })();
            let _ = tx.send((result, io_pair));
        });

        let verb = if notify { "accept" } else { "answer" };
        let limit = if discover { 3.0 } else { self.timeout };
        let dl = if discover {
            self.deadline.min(Instant::now() + Duration::from_secs(3))
        } else {
            self.deadline
        };

        loop {
            if cancel::requested() {
                return Err(CallError::Harness(HarnessError::PreflightInterrupted(
                    McpPreflightInterrupted,
                )));
            }
            let now = Instant::now();
            if now >= dl {
                return Err(CallError::Harness(self.fail(&format!(
                    "did not {verb} {method} within {} seconds",
                    format_g(limit)
                ))));
            }
            let wait = (dl - now).min(Duration::from_millis(50));
            match rx.recv_timeout(wait) {
                Ok((res, recovered_io)) => {
                    self.io = Some(recovered_io);
                    return res;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(CallError::Harness(
                        self.fail(&format!("exited before answering {method}")),
                    ));
                }
            }
        }
    }

    fn probe(&mut self) -> Result<Option<Map<String, Value>>, HarnessError> {
        let params = json!({"_meta": modern_meta()});
        match self.call("server/discover", Some(params), CallMode::Discover) {
            Ok(resp) => Ok(Some(resp)),
            Err(CallError::Harness(err)) if err.is_cancelled() => Err(err),
            Err(CallError::Harness(HarnessError::Configuration(_)))
            | Err(CallError::ProtocolIo(_)) => Ok(None),
            Err(CallError::Harness(other)) => Err(other),
        }
    }

    fn discovery(
        &self,
        resp: &Map<String, Value>,
    ) -> Result<Option<Map<String, Value>>, HarnessError> {
        if let Some(err) = resp.get("error").and_then(Value::as_object) {
            if err.get("code").and_then(Value::as_i64) == Some(-32022) {
                let supported = err
                    .get("data")
                    .and_then(Value::as_object)
                    .and_then(|d| d.get("supported"));
                return Err(self.unsupported(supported));
            }
        }
        let Some(res) = resp.get("result").and_then(Value::as_object) else {
            return Ok(None);
        };
        let Some(versions) = res.get("supportedVersions").and_then(Value::as_array) else {
            return Ok(None);
        };
        if !res.get("capabilities").is_some_and(Value::is_object) || resp.contains_key("error") {
            return Ok(None);
        }
        let supports_modern = versions.iter().any(|v| v.as_str() == Some(MODERN_VERSION));
        if !supports_modern {
            return Err(self.unsupported(res.get("supportedVersions")));
        }
        Ok(Some(res.clone()))
    }

    fn check_tools(
        &mut self,
        caps: &Map<String, Value>,
        meta: Option<Value>,
    ) -> Result<(), HarnessError> {
        if !caps.contains_key("tools") {
            return Ok(());
        }
        let params = meta.as_ref().map(|m| json!({"_meta": m}));
        let resp = self
            .call("tools/list", params, CallMode::Normal)
            .map_err(|e| e.into_harness_error(&self.name))?;
        let res = resp.get("result").and_then(Value::as_object);
        let tools = res.and_then(|r| r.get("tools")).and_then(Value::as_array);
        let Some(res) = res else {
            return Err(self.fail("did not list tools"));
        };
        let Some(tools) = tools else {
            return Err(self.fail("did not list tools"));
        };
        if meta.is_some() && resp.contains_key("error") {
            return Err(self.fail("did not list tools"));
        }
        let all_valid_tools = tools.iter().all(|t| {
            t.as_object().is_some_and(|obj| {
                obj.get("name").is_some_and(Value::is_string)
                    && obj.get("inputSchema").is_some_and(Value::is_object)
            })
        });
        if !all_valid_tools {
            return Err(self.fail("listed a tool without a name and inputSchema"));
        }
        if meta.is_none() {
            return Ok(());
        }

        let ok_result_type = match res.get("resultType") {
            None => true,
            Some(Value::String(s)) => s == "complete",
            Some(_) => false,
        };
        let ok_ttl = match res.get("ttlMs") {
            None => true,
            Some(Value::Number(n)) => {
                if let Some(u) = n.as_u64() {
                    (u as f64) <= MAX_SAFE_INTEGER
                } else if let Some(i) = n.as_i64() {
                    i >= 0 && (i as f64) <= MAX_SAFE_INTEGER
                } else if let Some(f) = n.as_f64() {
                    f.is_finite() && (0.0..=MAX_SAFE_INTEGER).contains(&f) && f.fract() == 0.0
                } else {
                    false
                }
            }
            Some(_) => false,
        };
        let ok_scope = match res.get("cacheScope") {
            None => true,
            Some(Value::String(s)) => s == "public" || s == "private",
            Some(_) => false,
        };
        if !ok_result_type || !ok_ttl || !ok_scope {
            return Err(self.fail("listed tools with an invalid resultType, ttlMs or cacheScope"));
        }
        Ok(())
    }

    fn still_running(&mut self, stage: &str) -> Result<(), HarnessError> {
        let end = Instant::now() + Duration::from_millis(50);
        while Instant::now() < end {
            if let Ok(Some(_)) = self.child.try_wait() {
                self.handle.mark_exited();
                return Err(self.fail(&format!("exited after {stage}")));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Ok(Some(_)) = self.child.try_wait() {
            self.handle.mark_exited();
            return Err(self.fail(&format!("exited after {stage}")));
        }
        Ok(())
    }

    fn legacy(&mut self, initial: Option<Map<String, Value>>) -> Result<(), HarnessError> {
        let resp = match initial {
            Some(r) => r,
            None => {
                let r = self
                    .call("initialize", Some(init_params()), CallMode::Normal)
                    .map_err(|e| e.into_harness_error(&self.name))?;
                if !r.contains_key("result") {
                    return Err(self.fail("rejected initialize"));
                }
                r
            }
        };
        let res = resp.get("result").and_then(Value::as_object);
        let caps = res
            .and_then(|r| r.get("capabilities"))
            .and_then(Value::as_object);
        let info = res
            .and_then(|r| r.get("serverInfo"))
            .and_then(Value::as_object);
        let valid_info = info.is_some_and(|i| {
            i.get("name").is_some_and(Value::is_string)
                && i.get("version").is_some_and(Value::is_string)
        });
        let valid_ver = res
            .and_then(|r| r.get("protocolVersion"))
            .and_then(Value::as_str)
            .is_some_and(|v| KNOWN_VERSIONS.contains(&v));
        if !valid_info || !valid_ver {
            return Err(self.fail("returned an invalid initialization"));
        }
        let Some(caps) = caps.cloned() else {
            return Err(self.fail("returned an invalid initialization"));
        };
        self.call("notifications/initialized", None, CallMode::Notify)
            .map_err(|e| e.into_harness_error(&self.name))?;
        self.check_tools(&caps, None)?;
        self.still_running("initialization")?;
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.io.take());
        terminate_preflight_child(&mut self.child, &self.handle);
    }
}

fn terminate_preflight_child(child: &mut Child, handle: &ProcessHandle) {
    #[cfg(unix)]
    {
        let pgid = child.id() as libc::pid_t;
        if pgid > 0 {
            // Give cooperative servers a chance to flush on SIGTERM before SIGKILLing the tree.
            // SAFETY: killpg targets the dedicated session/pgrp created by setsid().
            unsafe {
                let _ = libc::killpg(pgid, libc::SIGTERM);
            }
            let _ = wait_child_timeout(child, Duration::from_secs(1));
        }
    }

    // Kill the process group and every tracked/live descendant (no env scan since tag is None).
    cancel::kill_handle(handle);

    if !wait_child_timeout(child, Duration::from_secs(1)) {
        let _ = child.kill();
        let _ = wait_child_timeout(child, Duration::from_secs(1));
    }
    handle.mark_exited();
}

fn wait_child_timeout(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return true,
            Ok(None) => {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}
