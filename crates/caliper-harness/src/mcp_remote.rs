//! Remote (`http`/`sse`) MCP preflight: one `initialize` request that fails only on
//! what would also cost the agent its tools (docs/adr/0035).

use std::error::Error as _;
use std::io::{BufRead, BufReader};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use ureq::{Agent, ErrorKind, Request, Response, Transport};

use crate::base::HarnessError;
use crate::mcp::{
    init_params, modern_meta, server_error, stop_if_cancelled, PreflightOptions, ResolvedMcpServer,
    SseMcp, MODERN_VERSION,
};

const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(50);
const PROXY_VARS: [&str; 3] = ["http_proxy", "https_proxy", "all_proxy"];

/// The part of [`PreflightOptions`] that outlives the caller on the exchange thread.
#[derive(Clone, Copy)]
struct RemoteClient {
    speaks_modern: bool,
    sse: SseMcp,
    signs_in: bool,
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
    options: &PreflightOptions<'_>,
    deadline: Instant,
) -> Result<(), HarnessError> {
    // Caliper doesn't follow proxy settings, so its own direct request would prove nothing.
    if behind_proxy() && !is_loopback(server) {
        return Ok(());
    }
    let client = RemoteClient {
        speaks_modern: options.speaks_modern,
        sse: options.sse,
        signs_in: options.signs_in,
    };
    let mut delays = RETRY_DELAYS.iter();
    loop {
        match attempt(server, client, deadline)? {
            Verdict::Pass => return Ok(()),
            Verdict::Broken(detail) => return Err(server_error(name, &detail)),
            Verdict::Transient(detail) => match delays.next() {
                Some(&delay) if Instant::now() + delay < deadline => pause(delay)?,
                _ => return Err(server_error(name, &detail)),
            },
        }
    }
}

/// Reads the host's variables: attempts get none, but an agent can take its proxy from
/// its own settings file.
fn behind_proxy() -> bool {
    std::env::vars_os().any(|(key, value)| {
        !value.is_empty()
            && PROXY_VARS
                .iter()
                .any(|var| key.to_string_lossy().eq_ignore_ascii_case(var))
    })
}

fn is_loopback(server: &ResolvedMcpServer) -> bool {
    let url = server.url.as_deref().unwrap_or("");
    ureq::get(url)
        .request_url()
        .is_ok_and(|u| matches!(u.host(), "localhost" | "127.0.0.1" | "[::1]"))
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
        // Redirects stay unfollowed, so declared credentials never reach another host.
        let agent = ureq::AgentBuilder::new()
            .timeout(limit)
            .redirects(0)
            .build();
        if client.sse == SseMcp::ByType && server.transport == "sse" {
            let _ = tx.send(sse_exchange(&agent, &server, client));
            return;
        }
        let (verdict, session) = exchange(&agent, &server, client);
        let _ = tx.send(verdict);
        if let Some(id) = session {
            let _ = request(&agent, "DELETE", &server, "application/json")
                .set("Mcp-Session-Id", &id)
                .timeout(Duration::from_secs(2))
                .call();
        }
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
        req = req.set(key, value.trim()); // agents strip a secret's trailing newline
    }
    req.set("Accept", accept)
}

fn post(
    agent: &Agent,
    server: &ResolvedMcpServer,
    body: &Value,
    headers: &[(&str, &str)],
) -> Result<Response, Verdict> {
    let mut req = request(agent, "POST", server, "application/json, text/event-stream")
        .set("Content-Type", "application/json");
    for (key, value) in headers {
        req = req.set(key, value);
    }
    answered(req.send_string(&body.to_string()))
}

fn answered(sent: Result<Response, ureq::Error>) -> Result<Response, Verdict> {
    match sent {
        Ok(resp) | Err(ureq::Error::Status(_, resp)) => Ok(resp),
        Err(ureq::Error::Transport(err)) => Err(transport_verdict(&err)),
    }
}

/// Send `initialize`, and return the verdict with any session left to close.
fn exchange(
    agent: &Agent,
    server: &ResolvedMcpServer,
    client: RemoteClient,
) -> (Verdict, Option<String>) {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": init_params()});
    let resp = match post(agent, server, &body, &[]) {
        Ok(resp) => resp,
        Err(verdict) => return (verdict, None),
    };
    if let Some(verdict) = status_verdict(&resp, server, client) {
        return (verdict, None);
    }
    let status = resp.status();
    let session = resp.header("Mcp-Session-Id").map(str::to_string);
    let streamed = is_event_stream(&resp);
    let verdict = match read_reply(resp) {
        Some(reply) if reply["result"]["protocolVersion"].is_string() => Verdict::Pass,
        Some(reply) if reply["error"].is_object() => {
            rejection_verdict(&reply["error"], agent, server, client)
        }
        _ if matches!(status, 400 | 404 | 405) && opens_sse_endpoint(agent, server) => {
            if client.sse == SseMcp::Unsupported {
                Verdict::Broken(
                    "speaks only the older HTTP+SSE transport, which this backend's agent \
                     cannot connect to."
                        .to_string(),
                )
            } else {
                Verdict::Pass
            }
        }
        _ => match status {
            200..=299 if streamed => {
                Verdict::Transient("closed its stream before answering initialize".to_string())
            }
            200..=299 => Verdict::Broken(
                "did not answer initialize with an MCP response. Check its url.".to_string(),
            ),
            _ => Verdict::Broken(format!(
                "answered initialize with HTTP {status}. Check its url and headers."
            )),
        },
    };
    (verdict, session)
}

/// Open a `type: sse` server the way an agent that honours the type does: with a GET only.
fn sse_exchange(agent: &Agent, server: &ResolvedMcpServer, client: RemoteClient) -> Verdict {
    let resp = match answered(request(agent, "GET", server, "text/event-stream").call()) {
        Ok(resp) => resp,
        Err(verdict) => return verdict,
    };
    if let Some(verdict) = status_verdict(&resp, server, client) {
        return verdict;
    }
    let status = resp.status();
    if names_endpoint(resp) {
        return Verdict::Pass;
    }
    Verdict::Broken(format!(
        "did not open an SSE stream (HTTP {status}). Check its url, or use type: http if it \
         speaks Streamable HTTP."
    ))
}

/// What the status alone settles, before the body is read.
fn status_verdict(
    resp: &Response,
    server: &ResolvedMcpServer,
    client: RemoteClient,
) -> Option<Verdict> {
    let status = resp.status();
    match status {
        401 | 403 if client.signs_in && may_need_sign_in(resp, server) => Some(Verdict::Pass),
        401 | 403 => Some(Verdict::Broken(format!(
            "refused the connection with HTTP {status}. Check the credentials in its headers."
        ))),
        // Parallel attempts can trip a rate limit that the agent itself wouldn't.
        300..=399 | 429 => Some(Verdict::Pass),
        500..=599 => Some(Verdict::Transient(format!(
            "answered initialize with HTTP {status}"
        ))),
        _ => None,
    }
}

/// Whether the user's own login could fix a refusal. With other headers declared, such as an
/// API key, only a server that asks for a bearer token qualifies.
fn may_need_sign_in(resp: &Response, server: &ResolvedMcpServer) -> bool {
    let asks_for_bearer = || {
        resp.all("WWW-Authenticate")
            .iter()
            .any(|v| v.trim_start().to_ascii_lowercase().starts_with("bearer"))
    };
    !declares_authorization(server) && (server.headers.is_empty() || asks_for_bearer())
}

fn rejection_verdict(
    error: &Value,
    agent: &Agent,
    server: &ResolvedMcpServer,
    client: RemoteClient,
) -> Verdict {
    // How a 2026-07-28 server turns down `initialize`: its own error range, or no such method.
    let modern = matches!(error["code"].as_i64(), Some(-32022..=-32020 | -32601));
    if client.speaks_modern && (modern || discovers_modern(agent, server)) {
        return Verdict::Pass;
    }
    if modern && !client.speaks_modern {
        return Verdict::Broken(format!(
            "rejected initialize. It may speak only MCP {MODERN_VERSION}, which this backend's \
             agent cannot connect to."
        ));
    }
    Verdict::Broken(format!("rejected initialize with error {}", error["code"]))
}

/// A 2026-07-28 server may turn down `initialize` with any error, so ask it directly.
fn discovers_modern(agent: &Agent, server: &ResolvedMcpServer) -> bool {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": modern_meta()},
    });
    let headers = [
        ("MCP-Protocol-Version", MODERN_VERSION),
        ("Mcp-Method", "server/discover"),
    ];
    post(agent, server, &body, &headers)
        .ok()
        .and_then(read_reply)
        .and_then(|r| r["result"]["supportedVersions"].as_array().cloned())
        .is_some_and(|versions| versions.iter().any(|v| v == MODERN_VERSION))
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
        _ if cause.contains("certificate expired") => {
            Verdict::Broken("has an expired TLS certificate".to_string())
        }
        // The agent may trust a certificate that Caliper's bundled roots can't verify.
        _ if cause.contains("invalid peer certificate") => Verdict::Pass,
        kind if cause.is_empty() => Verdict::Transient(format!("could not be reached: {kind}")),
        kind => Verdict::Transient(format!("could not be reached: {kind} ({cause})")),
    }
}

fn is_event_stream(resp: &Response) -> bool {
    resp.content_type() == "text/event-stream"
}

fn read_reply(resp: Response) -> Option<Value> {
    if !is_event_stream(&resp) {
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
    request(agent, "GET", server, "text/event-stream")
        .call()
        .is_ok_and(names_endpoint)
}

fn names_endpoint(resp: Response) -> bool {
    is_event_stream(&resp)
        && BufReader::new(resp.into_reader())
            .lines()
            .map_while(Result::ok)
            .any(|line| {
                line.strip_prefix("event:")
                    .is_some_and(|e| e.trim() == "endpoint")
            })
}
