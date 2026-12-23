mod common;

use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use caliper_core::McpServer;
use caliper_harness::mcp::{
    interpolate, preflight_servers, resolve_declared_paths, resolve_servers,
    McpPreflightInterrupted, PreflightOptions, SseMcp,
};
use caliper_harness::HarnessError;
use caliper_runtime::cancel;
use indexmap::IndexMap;
use serde_json::{json, Value};
use tempfile::TempDir;

use common::{
    echo_server_fixture, global_lock, json_type, mcp_stdio, python_bin, EnvGuard, FakeHttpMcp,
    HttpReply, HTTP_INIT,
};

const TOOL_INIT: &str = r#"{'protocolVersion': '2025-03-26', 'capabilities': {'tools': {}}, 'serverInfo': {'name': 'test', 'version': '1'}}"#;
const EMPTY_INIT: &str = r#"{'protocolVersion': '2025-03-26', 'capabilities': {}, 'serverInfo': {'name': 'test', 'version': '1'}}"#;
const TOOLS_REPLY: &str = concat!(
    "sys.stdin.readline()\n",
    "request = json.loads(sys.stdin.readline())\n",
    "print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': {'tools': []}}), flush=True)\n",
    "sys.stdin.readline()\n",
);

fn write_py(dir: &Path, name: &str, code: &str) -> IndexMap<String, McpServer> {
    let script = dir.join(name);
    fs::write(&script, code).unwrap();
    let mut map = IndexMap::new();
    map.insert(
        name.trim_end_matches(".py").to_string(),
        mcp_stdio(python_bin(), vec![script.to_str().unwrap()]),
    );
    map
}

fn modern_server(
    dir: &Path,
    discover_reply: &str,
    tools_reply: &str,
) -> IndexMap<String, McpServer> {
    let code = format!(
        concat!(
            "import json, sys\n",
            "for line in sys.stdin:\n",
            "    request = json.loads(line)\n",
            "    if 'id' not in request: continue\n",
            "    if request['method'] == 'initialize':\n",
            "        body = {{'error': {{'code': -32601, 'message': 'Method not found'}}}}\n",
            "    elif request['params']['_meta']['io.modelcontextprotocol/protocolVersion'] != '2026-07-28':\n",
            "        sys.exit(2)\n",
            "    elif request['method'] == 'server/discover':\n",
            "        body = {discover_reply}\n",
            "    else:\n",
            "        body = {tools_reply}\n",
            "    print(json.dumps({{'jsonrpc': '2.0', 'id': request['id'], **body}}), flush=True)\n",
        ),
        discover_reply = discover_reply,
        tools_reply = tools_reply,
    );
    write_py(dir, "modern.py", &code)
}

#[test]
fn resolve_servers_interpolates_env_url_headers_and_refuses_unset() {
    let _lock = global_lock();
    let mut env = EnvGuard::new();
    env.set("CALIPER_TEST_MCP_TOKEN", "sk-secret");
    env.set("CALIPER_TEST_MCP_HOST", "mcp.example.com");
    env.remove("CALIPER_TEST_MCP_MISSING");

    let mut declared = IndexMap::new();
    let mut stdio = mcp_stdio("python3", vec!["server.py"]);
    stdio.env.insert(
        "API_TOKEN".to_string(),
        "${CALIPER_TEST_MCP_TOKEN}".to_string(),
    );
    declared.insert("weather".to_string(), stdio);

    let mut remote = McpServer::remote("sse", "https://${CALIPER_TEST_MCP_HOST}/gdrive");
    remote.headers.insert(
        "Authorization".to_string(),
        "Bearer ${CALIPER_TEST_MCP_TOKEN}".to_string(),
    );
    declared.insert("gdrive".to_string(), remote);
    declared.insert("bare".to_string(), McpServer::stdio("python3"));

    let resolved = resolve_servers(Some(&declared)).unwrap();
    assert_eq!(resolved["weather"].env["API_TOKEN"], "sk-secret");
    assert_eq!(
        Value::Object(resolved["weather"].entry()),
        json!({"command": "python3", "args": ["server.py"], "env": {"API_TOKEN": "sk-secret"}})
    );
    assert_eq!(
        Value::Object(resolved["gdrive"].entry()),
        json!({"url": "https://mcp.example.com/gdrive", "headers": {"Authorization": "Bearer sk-secret"}})
    );
    assert_eq!(
        Value::Object(resolved["bare"].entry()),
        json!({"command": "python3"})
    );

    let err = interpolate("${CALIPER_TEST_MCP_MISSING}", "weather", "env.TOKEN").unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("CALIPER_TEST_MCP_MISSING"));
    assert!(msg.contains("weather"));
    assert!(msg.contains("env.TOKEN"));
}

#[test]
fn resolve_declared_paths_anchors_relative_stdio_paths() {
    let tmp = TempDir::new().unwrap();
    let spec_dir = tmp.path().join("specs");
    fs::create_dir_all(&spec_dir).unwrap();
    let mut declared = IndexMap::new();
    declared.insert(
        "echo".to_string(),
        mcp_stdio(
            "./bin/server",
            vec![
                "./servers/weather.py",
                "../shared/data",
                "bare",
                "/absolute",
            ],
        ),
    );
    declared.insert(
        "remote".to_string(),
        McpServer::remote("http", "https://example.com/mcp"),
    );

    let anchored = resolve_declared_paths(&declared, &spec_dir);
    let canon_specs = common::canon(&spec_dir);
    let canon_root = common::canon(tmp.path());

    assert_eq!(
        anchored["echo"].command.as_deref(),
        Some(canon_specs.join("bin").join("server").to_str().unwrap())
    );
    assert_eq!(
        anchored["echo"].args,
        vec![
            canon_specs
                .join("servers")
                .join("weather.py")
                .to_string_lossy()
                .into_owned(),
            canon_root
                .join("shared")
                .join("data")
                .to_string_lossy()
                .into_owned(),
            "bare".to_string(),
            "/absolute".to_string(),
        ]
    );
    // Original map was not mutated
    assert_eq!(declared["echo"].args[0], "./servers/weather.py");
    assert_eq!(
        anchored["remote"].url.as_deref(),
        Some("https://example.com/mcp")
    );
}

#[test]
fn preflight_accepts_real_bundled_echo_server_fixture() {
    let _lock = global_lock();
    cancel::reset();

    let fixture = echo_server_fixture();
    let mut servers = IndexMap::new();
    servers.insert(
        "echo".to_string(),
        mcp_stdio(python_bin(), vec![fixture.to_str().unwrap()]),
    );

    preflight_servers(&servers, PreflightOptions::default()).unwrap();
    // Modern-speaking backend also succeeds via fallback on echo_server.py
    let modern_opts = PreflightOptions {
        speaks_modern: true,
        ..Default::default()
    };
    preflight_servers(&servers, modern_opts).unwrap();
}

#[test]
fn preflight_handles_notifications_ping_and_resource_only_server() {
    let _lock = global_lock();
    cancel::reset();
    let tmp = TempDir::new().unwrap();

    // Server sends notifications + colliding ping before answering initialize
    let ping_code = format!(
        "import json, sys\n\
         request = json.loads(sys.stdin.readline())\n\
         print(json.dumps({{'jsonrpc': '2.0', 'method': 'notifications/message', 'params': {{'level': 'info'}}}}), flush=True)\n\
         print(json.dumps({{'jsonrpc': '2.0', 'id': request['id'], 'method': 'ping'}}), flush=True)\n\
         reply = json.loads(sys.stdin.readline())\n\
         if reply != {{'jsonrpc': '2.0', 'id': request['id'], 'result': {{}}}}: sys.exit(2)\n\
         print(json.dumps({{'jsonrpc': '2.0', 'id': request['id'], 'result': {TOOL_INIT}}}), flush=True)\n\
         {TOOLS_REPLY}"
    );
    let servers = write_py(tmp.path(), "ping.py", &ping_code);
    preflight_servers(&servers, PreflightOptions::default()).unwrap();

    // Resource-only server (no tools capability) does not get tools/list
    let res_code = "import json, sys, threading\n\
        request = json.loads(sys.stdin.readline())\n\
        print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': {'protocolVersion': '2025-03-26', 'capabilities': {'resources': {}}, 'serverInfo': {'name': 'test', 'version': '1'}}}), flush=True)\n\
        threading.Event().wait()\n";
    let res_servers = write_py(tmp.path(), "resources.py", res_code);
    preflight_servers(&res_servers, PreflightOptions::default()).unwrap();
}

#[test]
fn preflight_validates_legacy_envelopes_versions_tools_and_exit() {
    let _lock = global_lock();
    cancel::reset();
    let tmp = TempDir::new().unwrap();

    // Exits right after initialize -> rejected
    let one_reply = format!(
        "import json, sys\n\
         request = json.loads(sys.stdin.readline())\n\
         print(json.dumps({{'jsonrpc': '2.0', 'id': request['id'], 'result': {EMPTY_INIT}}}), flush=True)\n"
    );
    let err = preflight_servers(
        &write_py(tmp.path(), "exits.py", &one_reply),
        PreflightOptions::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("MCP server 'exits'"));

    // Invalid protocolVersion
    let bad_ver = "import json, sys\n\
        request = json.loads(sys.stdin.readline())\n\
        print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': {'protocolVersion': 'unsupported', 'capabilities': {}, 'serverInfo': {'name': 't', 'version': '1'}}}), flush=True)\n\
        sys.stdin.readline()\n";
    let err2 = preflight_servers(
        &write_py(tmp.path(), "badver.py", bad_ver),
        PreflightOptions::default(),
    )
    .unwrap_err();
    assert!(err2.to_string().contains("invalid initialization"));

    // Legacy null error beside result is tolerated
    let null_err = format!(
        "import json, sys\n\
         request = json.loads(sys.stdin.readline())\n\
         print(json.dumps({{'jsonrpc': '2.0', 'id': request['id'], 'error': None, 'result': {TOOL_INIT}}}), flush=True)\n\
         {TOOLS_REPLY}"
    );
    preflight_servers(
        &write_py(tmp.path(), "nullerr.py", &null_err),
        PreflightOptions::default(),
    )
    .unwrap();

    // Result + non-null error is rejected
    let both_err = format!(
        "import json, sys\n\
         request = json.loads(sys.stdin.readline())\n\
         print(json.dumps({{'jsonrpc': '2.0', 'id': request['id'], 'error': {{'code': -32603, 'message': 'boom'}}, 'result': {TOOL_INIT}}}), flush=True)\n\
         sys.stdin.readline()\n"
    );
    let err3 = preflight_servers(
        &write_py(tmp.path(), "both.py", &both_err),
        PreflightOptions::default(),
    )
    .unwrap_err();
    assert!(err3.to_string().contains("sent an invalid"));

    // Malformed tool entry (missing inputSchema)
    let bad_tool = format!(
        "import json, sys\n\
         request = json.loads(sys.stdin.readline())\n\
         print(json.dumps({{'jsonrpc': '2.0', 'id': request['id'], 'result': {TOOL_INIT}}}), flush=True)\n\
         sys.stdin.readline()\n\
         req2 = json.loads(sys.stdin.readline())\n\
         print(json.dumps({{'jsonrpc': '2.0', 'id': req2['id'], 'result': {{'tools': [{{'name': 'echo'}}]}}}}), flush=True)\n\
         sys.stdin.readline()\n"
    );
    let err4 = preflight_servers(
        &write_py(tmp.path(), "badtool.py", &bad_tool),
        PreflightOptions::default(),
    )
    .unwrap_err();
    assert!(err4
        .to_string()
        .contains("listed a tool without a name and inputSchema"));
}

#[test]
fn preflight_modern_2026_07_28_gating_validation_and_fallback() {
    let _lock = global_lock();
    cancel::reset();
    let tmp = TempDir::new().unwrap();

    let disc_ok =
        "{'result': {'supportedVersions': ['2026-07-28'], 'capabilities': {'tools': {}}}}";
    let tools_ok =
        "{'result': {'resultType': 'complete', 'tools': [], 'ttlMs': 1.0, 'cacheScope': 'public'}}";

    let srv = modern_server(tmp.path(), disc_ok, tools_ok);

    // Accepted when speaks_modern = true
    let modern_opts = PreflightOptions {
        speaks_modern: true,
        ..Default::default()
    };
    preflight_servers(&srv, modern_opts).unwrap();

    // Rejected with exact message when speaks_modern = false
    let err = preflight_servers(&srv, PreflightOptions::default()).unwrap_err();
    assert_eq!(
        err.to_string(),
        "MCP server 'modern' speaks only MCP 2026-07-28, which this backend's agent cannot connect \
         to. Use a server that also answers initialize, or a backend that speaks 2026-07-28."
    );

    // -32022 unsupported version with data.supported
    let disc_32022 = "{'error': {'code': -32022, 'message': 'Unsupported', 'data': {'supported': ['2027-01-01']}}}";
    let err2 = preflight_servers(
        &modern_server(tmp.path(), disc_32022, tools_ok),
        modern_opts,
    )
    .unwrap_err();
    assert_eq!(
        err2.to_string(),
        "MCP server 'modern' does not support MCP 2026-07-28 (it supports 2027-01-01)"
    );

    // Modern tool-list field validation (dropped by Claude Code)
    for bad_tools in [
        "{'result': {'resultType': 'partial', 'tools': [], 'ttlMs': 0, 'cacheScope': 'public'}}",
        "{'result': {'resultType': 'complete', 'tools': [], 'ttlMs': 1.5, 'cacheScope': 'public'}}",
        "{'result': {'resultType': 'complete', 'tools': [], 'ttlMs': -1, 'cacheScope': 'public'}}",
        "{'result': {'resultType': 'complete', 'tools': [], 'ttlMs': 2**60, 'cacheScope': 'public'}}",
        "{'result': {'resultType': 'complete', 'tools': [], 'ttlMs': 0, 'cacheScope': 'shared'}}",
    ] {
        let e = preflight_servers(
            &modern_server(tmp.path(), disc_ok, bad_tools),
            modern_opts,
        )
        .unwrap_err();
        assert_eq!(
            e.to_string(),
            "MCP server 'modern' listed tools with an invalid resultType, ttlMs or cacheScope"
        );
    }

    // Modern reply with `error: null` is rejected
    let tools_null_err = "{'result': {'resultType': 'complete', 'tools': []}, 'error': None}";
    let e_null = preflight_servers(
        &modern_server(tmp.path(), disc_ok, tools_null_err),
        modern_opts,
    )
    .unwrap_err();
    assert_eq!(e_null.to_string(), "MCP server 'modern' did not list tools");

    // Legacy server that exits on server/discover gets restarted cleanly on fresh process
    let exit_on_discover = format!(
        concat!(
            "import json, sys\n",
            "for line in sys.stdin:\n",
            "    req = json.loads(line)\n",
            "    if 'id' not in req: continue\n",
            "    if req['method'] == 'initialize':\n",
            "        body = {{'result': {tool_init}}}\n",
            "    elif req['method'] == 'tools/list':\n",
            "        body = {{'result': {{'tools': []}}}}\n",
            "    else:\n",
            "        sys.exit(1)\n",
            "    print(json.dumps({{'jsonrpc': '2.0', 'id': req['id'], **body}}), flush=True)\n",
        ),
        tool_init = TOOL_INIT,
    );
    preflight_servers(
        &write_py(tmp.path(), "exitdisc.py", &exit_on_discover),
        modern_opts,
    )
    .unwrap();
}

#[test]
fn preflight_timeout_shared_deadline_and_cancellation() {
    let _lock = global_lock();
    cancel::reset();
    let tmp = TempDir::new().unwrap();

    // Shared deadline across two slow servers (1.0s each -> ~2.0s total > 1.6s budget)
    let slow_code = format!(
        "import json, sys, time\n\
         req = json.loads(sys.stdin.readline())\n\
         time.sleep(1.0)\n\
         print(json.dumps({{'jsonrpc': '2.0', 'id': req['id'], 'result': {EMPTY_INIT}}}), flush=True)\n\
         sys.stdin.readline()\n\
         sys.stdin.readline()\n"
    );
    let script = tmp.path().join("slow.py");
    fs::write(&script, &slow_code).unwrap();
    let mut pair = IndexMap::new();
    pair.insert(
        "first".to_string(),
        mcp_stdio(python_bin(), vec![script.to_str().unwrap()]),
    );
    pair.insert(
        "second".to_string(),
        mcp_stdio(python_bin(), vec![script.to_str().unwrap()]),
    );
    let opts = PreflightOptions {
        timeout: 1.6,
        ..Default::default()
    };
    let err = preflight_servers(&pair, opts).unwrap_err();
    assert!(
        err.to_string().contains("MCP server 'second'"),
        "expected second server to hit shared deadline, got: {err}"
    );

    // Cancellation interrupts stalled preflight quickly and skips the next server
    let ready = tmp.path().join("ready");
    let second = tmp.path().join("second");
    let stalled = tmp.path().join("stalled.py");
    fs::write(
        &stalled,
        "import pathlib, sys, time\npathlib.Path(sys.argv[1]).write_text('started')\ntime.sleep(30)\n",
    )
    .unwrap();
    let mut stalled_servers = IndexMap::new();
    stalled_servers.insert(
        "first".to_string(),
        mcp_stdio(
            python_bin(),
            vec![stalled.to_str().unwrap(), ready.to_str().unwrap()],
        ),
    );
    stalled_servers.insert(
        "second".to_string(),
        mcp_stdio(
            python_bin(),
            vec![stalled.to_str().unwrap(), second.to_str().unwrap()],
        ),
    );

    cancel::reset();
    let handle = thread::spawn(move || {
        let o = PreflightOptions {
            timeout: 10.0,
            ..Default::default()
        };
        preflight_servers(&stalled_servers, o)
    });

    let wait_start = Instant::now();
    while !ready.exists() && wait_start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(ready.exists());
    cancel::request();

    let res = handle.join().unwrap();
    cancel::reset();
    assert_eq!(
        res,
        Err(HarnessError::PreflightInterrupted(McpPreflightInterrupted))
    );
    assert!(!second.exists());
}

const PROXY_VARS: [&str; 6] = [
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
];

/// Remote preflight skips itself behind a proxy, so drop any the test host sets.
fn without_proxy() -> EnvGuard {
    let mut env = EnvGuard::new();
    for var in PROXY_VARS {
        env.remove(var);
    }
    env
}

fn remote(url: &str, headers: &[(&str, &str)]) -> IndexMap<String, McpServer> {
    let mut server = McpServer::remote("http", url);
    for (k, v) in headers {
        server.headers.insert(k.to_string(), v.to_string());
    }
    IndexMap::from([("gdrive".to_string(), server)])
}

/// Preflight a remote server that gives every request the same answer.
fn preflight_reply(reply: HttpReply, opts: PreflightOptions<'_>) -> Result<(), HarnessError> {
    let http = FakeHttpMcp::new(move |_| reply.clone());
    preflight_servers(&remote(&http.url, &[]), opts)
}

fn closed_port_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}/k3y", listener.local_addr().unwrap())
}

#[test]
fn preflight_remote_accepts_json_and_sse_and_closes_the_session() {
    let _lock = global_lock();
    cancel::reset();
    let _env = without_proxy();

    let http = FakeHttpMcp::new(|_| {
        let mut headers = json_type();
        headers.push(("Mcp-Session-Id", "s1".to_string()));
        (200, headers, HTTP_INIT.to_string())
    });
    let servers = remote(&http.url, &[("Authorization", "Bearer tok\n")]);
    preflight_servers(&servers, PreflightOptions::default()).unwrap();
    // The session is closed after the verdict, so a slow DELETE can't hold up the run.
    let start = Instant::now();
    while http.calls().len() < 2 && start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    let calls = http.calls();
    let methods: Vec<&str> = calls.iter().map(|c| c.method.as_str()).collect();
    assert_eq!(methods, ["POST", "DELETE"]);
    assert!(calls[0].body.contains("\"initialize\""));
    assert_eq!(calls[0].header("Authorization"), Some("Bearer tok"));
    assert_eq!(
        calls[0].header("Accept"),
        Some("application/json, text/event-stream")
    );
    assert_eq!(calls[1].header("Mcp-Session-Id"), Some("s1"));

    let sse = vec![("Content-Type", "text/event-stream".to_string())];
    let stream = format!(
        ": hi\nid: 0\ndata:\n\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"x\"}}\n\ndata: {HTTP_INIT}\n\n"
    );
    preflight_reply((200, sse, stream), PreflightOptions::default()).unwrap();
}

#[test]
fn preflight_remote_refused_credentials_stop_unless_the_agent_can_sign_in() {
    let _lock = global_lock();
    cancel::reset();
    let _env = without_proxy();
    let signs_in = PreflightOptions {
        signs_in: true,
        ..Default::default()
    };

    for status in [401, 403] {
        let http = FakeHttpMcp::new(move |_| (status, vec![], String::new()));
        let anonymous = remote(&http.url, &[]);
        let with_token = remote(&http.url, &[("authorization", "Bearer s3cr3t")]);

        preflight_servers(&anonymous, signs_in).unwrap();
        for (servers, opts) in [
            (&anonymous, PreflightOptions::default()),
            (&with_token, PreflightOptions::default()),
            (&with_token, signs_in),
        ] {
            assert_eq!(
                preflight_servers(servers, opts).unwrap_err().to_string(),
                format!(
                    "MCP server 'gdrive' refused the connection with HTTP {status}. Check the \
                     credentials in its headers."
                )
            );
        }
    }
}

#[test]
fn preflight_remote_retries_transient_failures_and_reports_a_down_server() {
    let _lock = global_lock();
    cancel::reset();
    let _env = without_proxy();

    let seen = std::sync::atomic::AtomicUsize::new(0);
    let http =
        FakeHttpMcp::new(
            move |_| match seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => (503, vec![], String::new()),
                _ => (200, json_type(), HTTP_INIT.to_string()),
            },
        );
    preflight_servers(&remote(&http.url, &[]), PreflightOptions::default()).unwrap();
    assert_eq!(http.calls().len(), 2);

    let short = PreflightOptions {
        timeout: 1.0,
        ..Default::default()
    };
    let down = remote(&closed_port_url(), &[("Authorization", "Bearer s3cr3t")]);
    // Windows takes about 2 seconds to refuse a closed port, so leave room for every retry.
    let patient = PreflightOptions {
        timeout: 30.0,
        ..Default::default()
    };
    let err = preflight_servers(&down, patient).unwrap_err().to_string();
    assert!(
        err.starts_with("MCP server 'gdrive' could not be reached: Connection Failed"),
        "{err}"
    );
    assert!(!err.contains("k3y") && !err.contains("s3cr3t"), "{err}");

    let err = preflight_reply((503, vec![], String::new()), short).unwrap_err();
    assert_eq!(
        err.to_string(),
        "MCP server 'gdrive' answered initialize with HTTP 503"
    );
}

#[test]
fn preflight_remote_gates_modern_only_servers_on_the_backend() {
    let _lock = global_lock();
    cancel::reset();
    let _env = without_proxy();
    let modern = PreflightOptions {
        speaks_modern: true,
        ..Default::default()
    };
    for (status, code) in [(400, -32020), (400, -32022), (404, -32601)] {
        let body =
            format!(r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":{code},"message":"no"}}}}"#);
        let reply = (status, json_type(), body);
        preflight_reply(reply.clone(), modern).unwrap();
        let err = preflight_reply(reply, PreflightOptions::default()).unwrap_err();
        assert!(
            err.to_string().contains("may speak only MCP 2026-07-28"),
            "{err}"
        );
    }
}

#[test]
fn preflight_remote_tells_an_old_sse_server_from_a_wrong_url() {
    let _lock = global_lock();
    cancel::reset();
    let _env = without_proxy();
    let opts = PreflightOptions::default();

    let old_sse = FakeHttpMcp::new(|call| match call.method.as_str() {
        "GET" => (
            200,
            vec![("Content-Type", "text/event-stream".to_string())],
            "event: endpoint\ndata: /messages\n\n".to_string(),
        ),
        _ => (405, vec![], String::new()),
    });
    preflight_servers(&remote(&old_sse.url, &[]), opts).unwrap();
    let streamable_only = PreflightOptions {
        sse: SseMcp::Unsupported,
        ..opts
    };
    let err = preflight_servers(&remote(&old_sse.url, &[]), streamable_only).unwrap_err();
    assert!(
        err.to_string()
            .contains("speaks only the older HTTP+SSE transport"),
        "{err}"
    );

    let rejected = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"no"}}"#;
    let err = preflight_reply((200, json_type(), rejected.to_string()), opts).unwrap_err();
    assert_eq!(
        err.to_string(),
        "MCP server 'gdrive' rejected initialize with error -32602"
    );

    let err = preflight_reply((404, vec![], String::new()), opts).unwrap_err();
    assert_eq!(
        err.to_string(),
        "MCP server 'gdrive' answered initialize with HTTP 404. Check its url and headers."
    );
    let page = (200, vec![], "<html>Welcome</html>".to_string());
    let err = preflight_reply(page, opts).unwrap_err();
    assert_eq!(
        err.to_string(),
        "MCP server 'gdrive' did not answer initialize with an MCP response. Check its url."
    );
}

#[test]
fn preflight_remote_passes_what_it_cannot_judge() {
    let _lock = global_lock();
    cancel::reset();
    let mut env = without_proxy();
    let opts = PreflightOptions::default();

    preflight_reply((429, vec![], String::new()), opts).unwrap();

    let elsewhere = FakeHttpMcp::healthy();
    let to = elsewhere.url.clone();
    let redirect = FakeHttpMcp::new(move |_| (307, vec![("Location", to.clone())], String::new()));
    preflight_servers(&remote(&redirect.url, &[]), opts).unwrap();
    assert!(elsewhere.calls().is_empty(), "redirect was followed");

    // A real run passes the attempt's environment, which never holds the host's proxy.
    env.set("HTTPS_PROXY", "http://proxy.internal:3128");
    let attempt_env = std::collections::BTreeMap::new();
    let in_a_run = PreflightOptions {
        env: Some(&attempt_env),
        ..opts
    };
    preflight_servers(&remote("https://nope.invalid/mcp", &[]), in_a_run).unwrap();
    let short = PreflightOptions {
        timeout: 0.5,
        ..in_a_run
    };
    preflight_servers(&remote(&closed_port_url(), &[]), short).unwrap_err();
}

#[test]
fn preflight_remote_stalled_server_yields_to_cancellation() {
    let _lock = global_lock();
    cancel::reset();
    let _env = without_proxy();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let servers = remote(&format!("http://{}", listener.local_addr().unwrap()), &[]);
    let start = Instant::now();
    let handle = thread::spawn(move || preflight_servers(&servers, PreflightOptions::default()));
    let _conn = listener.accept().unwrap();
    cancel::request();
    let res = handle.join().unwrap();
    cancel::reset();
    assert_eq!(
        res,
        Err(HarnessError::PreflightInterrupted(McpPreflightInterrupted))
    );
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn preflight_remote_api_key_refusal_passes_only_when_the_server_offers_bearer_auth() {
    let _lock = global_lock();
    cancel::reset();
    let _env = without_proxy();
    let signs_in = PreflightOptions {
        signs_in: true,
        ..Default::default()
    };
    let key = [("X-Api-Key", "s3cr3t")];

    let http = FakeHttpMcp::new(|_| (401, vec![], String::new()));
    let err = preflight_servers(&remote(&http.url, &key), signs_in).unwrap_err();
    assert!(err.to_string().contains("HTTP 401"), "{err}");

    let bearer = vec![("WWW-Authenticate", "Bearer realm=\"x\"".to_string())];
    let http = FakeHttpMcp::new(move |_| (401, bearer.clone(), String::new()));
    preflight_servers(&remote(&http.url, &key), signs_in).unwrap();
}

#[test]
fn preflight_remote_asks_a_server_that_rejects_initialize_whether_it_is_modern() {
    let _lock = global_lock();
    cancel::reset();
    let _env = without_proxy();
    let http = FakeHttpMcp::new(|call| {
        let modern = call.header("MCP-Protocol-Version") == Some("2026-07-28")
            && call.header("Mcp-Method") == Some("server/discover");
        let reply = if modern {
            r#""result":{"supportedVersions":["2026-07-28"],"capabilities":{}}"#
        } else {
            r#""error":{"code":-32602,"message":"no"}"#
        };
        let status = if modern { 200 } else { 400 };
        (
            status,
            json_type(),
            format!(r#"{{"jsonrpc":"2.0","id":1,{reply}}}"#),
        )
    });
    let servers = remote(&http.url, &[]);
    let modern = PreflightOptions {
        speaks_modern: true,
        ..Default::default()
    };
    preflight_servers(&servers, modern).unwrap();
    let err = preflight_servers(&servers, PreflightOptions::default()).unwrap_err();
    assert!(err.to_string().contains("error -32602"), "{err}");
}

#[test]
fn preflight_remote_opens_a_declared_sse_server_with_a_get_when_the_agent_does() {
    let _lock = global_lock();
    cancel::reset();
    let _env = without_proxy();
    let by_type = PreflightOptions {
        sse: SseMcp::ByType,
        ..Default::default()
    };
    let declared_sse =
        |url: &str| IndexMap::from([("old".to_string(), McpServer::remote("sse", url))]);

    let sse_only = FakeHttpMcp::new(|call| match call.method.as_str() {
        "GET" => (
            200,
            vec![("Content-Type", "text/event-stream".to_string())],
            "event: endpoint\ndata: /messages\n\n".to_string(),
        ),
        _ => (403, vec![], String::new()),
    });
    preflight_servers(&declared_sse(&sse_only.url), by_type).unwrap();
    assert_eq!(sse_only.calls().len(), 1);

    let streamable = FakeHttpMcp::new(|call| match call.method.as_str() {
        "POST" => (200, json_type(), HTTP_INIT.to_string()),
        _ => (405, vec![], String::new()),
    });
    let err = preflight_servers(&declared_sse(&streamable.url), by_type).unwrap_err();
    assert!(err.to_string().contains("use type: http"), "{err}");
    // Every other backend ignores the type and speaks Streamable HTTP first.
    preflight_servers(&declared_sse(&streamable.url), PreflightOptions::default()).unwrap();
}
