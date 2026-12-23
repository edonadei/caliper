//! Remote (`http`/`sse`) MCP preflight: one `initialize` request that fails only on
//! what would also cost the agent its tools (docs/adr/0035).

use std::collections::BTreeMap;
use std::error::Error as _;
use std::io::{BufRead, BufReader};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use caliper_runtime::cancel;
use serde_json::{json, Value};
use ureq::{Agent, ErrorKind, Request, Response, Transport};

use crate::base::HarnessError;
use crate::mcp::{init_params, McpPreflightInterrupted, ResolvedMcpServer, MODERN_VERSION};

const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(50);
const PROXY_VARS: [&str; 3] = ["http_proxy", "https_proxy", "all_proxy"];

/// How the backend's agent connects to a remote server.
#[derive(Clone, Copy)]
pub(crate) struct RemoteClient {
    pub speaks_modern: bool,
    pub signs_in: bool,
}

enum Verdict {
    /// The server works, or the answer doesn't prove that the agent can't use it.
    Pass,
    Transient(String),
    Broken(String),
}

/// Stop on a remote server that is down, refuses its declared credentials, or isn't MCP.
pub(crate) fn check(
    server: &ResolvedMcpServer,
    name: &str,
    env: Option<&BTreeMap<String, String>>,
    client: RemoteClient,
    deadline: Instant,
) -> Result<(), HarnessError> {
    // Caliper doesn't follow proxy settings, so its own direct request would prove nothing.
    if behind_proxy(env) {
        return Ok(());
    }
    let fail = |detail: String| {
        Err(HarnessError::Configuration(format!(
            "MCP server '{name}' {detail}"
        )))
    };
    let mut delays = RETRY_DELAYS.iter();
    loop {
        match attempt(server, client, deadline)? {
            Verdict::Pass => return Ok(()),
            Verdict::Broken(detail) => return fail(detail),
            Verdict::Transient(detail) => match delays.next() {
                Some(&delay) if Instant::now() + delay < deadline => pause(delay)?,
                _ => return fail(detail),
            },
        }
    }
}

fn behind_proxy(env: Option<&BTreeMap<String, String>>) -> bool {
    let is_proxy = |key: &str, value: &str| {
        !value.is_empty() && PROXY_VARS.iter().any(|var| key.eq_ignore_ascii_case(var))
    };
    match env {
        Some(env) => env.iter().any(|(k, v)| is_proxy(k, v)),
        None => std::env::vars_os()
            .any(|(k, v)| is_proxy(&k.to_string_lossy(), v.to_string_lossy().as_ref())),
    }
}

fn stop_if_cancelled() -> Result<(), HarnessError> {
    if cancel::requested() {
        return Err(HarnessError::PreflightInterrupted(McpPreflightInterrupted));
    }
    Ok(())
}

fn pause(delay: Duration) -> Result<(), HarnessError> {
    let end = Instant::now() + delay;
    while Instant::now() < end {
        stop_if_cancelled()?;
        std::thread::sleep(POLL);
    }
    Ok(())
}

/// Run one exchange on its own thread, so a stalled server can't hold up cancellation.
fn attempt(
    server: &ResolvedMcpServer,
    client: RemoteClient,
    deadline: Instant,
) -> Result<Verdict, HarnessError> {
    let limit = REQUEST_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()));
    let end = Instant::now() + limit;
    let (tx, rx) = mpsc::sync_channel(1);
    let server = server.clone();
    std::thread::spawn(move || {
        let _ = tx.send(exchange(&server, client, limit));
    });
    loop {
        stop_if_cancelled()?;
        match rx.recv_timeout(POLL) {
            Ok(verdict) => return Ok(verdict),
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < end => {}
            Err(_) => {
                return Ok(Verdict::Transient(format!(
                    "did not answer initialize within {:.0} seconds",
                    limit.as_secs_f64()
                )))
            }
        }
    }
}

fn request(agent: &Agent, method: &str, server: &ResolvedMcpServer, accept: &str) -> Request {
    let url = server.url.as_deref().unwrap_or("");
    let mut req = agent
        .request(method, url)
        .set("User-Agent", "caliper-preflight");
    for (key, value) in &server.headers {
        req = req.set(key, value);
    }
    req.set("Accept", accept)
}

fn exchange(server: &ResolvedMcpServer, client: RemoteClient, limit: Duration) -> Verdict {
    // Redirects stay unfollowed, so declared credentials never reach another host.
    let agent = ureq::AgentBuilder::new()
        .timeout(limit)
        .redirects(0)
        .build();
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": init_params()});
    let sent = request(
        &agent,
        "POST",
        server,
        "application/json, text/event-stream",
    )
    .set("Content-Type", "application/json")
    .send_string(&body.to_string());
    let resp = match sent {
        Ok(resp) | Err(ureq::Error::Status(_, resp)) => resp,
        Err(ureq::Error::Transport(err)) => return transport_verdict(&err),
    };

    let status = resp.status();
    match status {
        401 | 403 if client.signs_in && !declares_authorization(server) => return Verdict::Pass,
        401 | 403 => {
            return Verdict::Broken(format!(
                "refused the connection with HTTP {status}. Check the credentials in its headers."
            ))
        }
        // Parallel attempts can trip a rate limit that the agent itself wouldn't.
        300..=399 | 429 => return Verdict::Pass,
        500..=599 => return Verdict::Transient(format!("answered initialize with HTTP {status}")),
        _ => {}
    }

    let session = resp.header("Mcp-Session-Id").map(str::to_string);
    let streamed = resp.content_type() == "text/event-stream";
    let reply = read_reply(resp, streamed);
    if let Some(id) = session {
        let _ = request(&agent, "DELETE", server, "application/json")
            .set("Mcp-Session-Id", &id)
            .timeout(Duration::from_secs(2))
            .call();
    }

    if reply
        .as_ref()
        .is_some_and(|r| r["result"]["protocolVersion"].is_string())
    {
        return Verdict::Pass;
    }
    let error_code = reply.as_ref().and_then(|r| r["error"]["code"].as_i64());
    // How a 2026-07-28 server turns down `initialize`: its own error range, or no such method.
    if matches!(error_code, Some(-32022..=-32020 | -32601)) {
        return if client.speaks_modern {
            Verdict::Pass
        } else {
            Verdict::Broken(format!(
                "rejected initialize. It may speak only MCP {MODERN_VERSION}, which this \
                 backend's agent cannot connect to."
            ))
        };
    }
    if matches!(status, 400 | 404 | 405) && opens_sse_endpoint(&agent, server) {
        return Verdict::Pass;
    }
    match status {
        200..=299 if streamed && reply.is_none() => {
            Verdict::Transient("closed its stream before answering initialize".to_string())
        }
        200..=299 => Verdict::Broken(
            "did not answer initialize with an MCP response. Check its url.".to_string(),
        ),
        _ => Verdict::Broken(format!(
            "answered initialize with HTTP {status}. Check its url and headers."
        )),
    }
}

fn declares_authorization(server: &ResolvedMcpServer) -> bool {
    server
        .headers
        .keys()
        .any(|key| key.eq_ignore_ascii_case("authorization"))
}

/// Describe a transport failure without its URL or headers, which can hold secrets.
fn transport_verdict(err: &Transport) -> Verdict {
    let cause = err.source().map(ToString::to_string).unwrap_or_default();
    match err.kind() {
        ErrorKind::InvalidUrl | ErrorKind::UnknownScheme | ErrorKind::BadHeader => {
            Verdict::Broken("has an invalid url or header".to_string())
        }
        // The agent may trust a private CA that Caliper's bundled roots don't include.
        _ if cause.contains("invalid peer certificate") => Verdict::Pass,
        kind if cause.is_empty() => Verdict::Transient(format!("could not be reached: {kind}")),
        kind => Verdict::Transient(format!("could not be reached: {kind} ({cause})")),
    }
}

fn read_reply(resp: Response, streamed: bool) -> Option<Value> {
    if !streamed {
        return serde_json::from_str(&resp.into_string().ok()?).ok();
    }
    let mut data = String::new();
    for line in BufReader::new(resp.into_reader()).lines() {
        let line = line.ok()?;
        if let Some(chunk) = line.strip_prefix("data:") {
            data.push_str(chunk);
            data.push('\n');
        } else if line.is_empty() {
            if let Ok(msg) = serde_json::from_str::<Value>(&data) {
                if msg.get("result").is_some() || msg.get("error").is_some() {
                    return Some(msg);
                }
            }
            data.clear();
        }
    }
    None
}

/// The 2024-11-05 transport refuses the POST and names its real endpoint on a GET stream.
fn opens_sse_endpoint(agent: &Agent, server: &ResolvedMcpServer) -> bool {
    let Ok(resp) = request(agent, "GET", server, "text/event-stream").call() else {
        return false;
    };
    resp.content_type() == "text/event-stream"
        && BufReader::new(resp.into_reader())
            .lines()
            .map_while(Result::ok)
            .any(|line| {
                line.strip_prefix("event:")
                    .is_some_and(|e| e.trim() == "endpoint")
            })
}
