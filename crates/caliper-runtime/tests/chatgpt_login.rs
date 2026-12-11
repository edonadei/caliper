use std::collections::HashMap;
#[cfg(unix)]
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use caliper_runtime::chatgpt::{
    ChatGPTAccount, ChatGPTAuthError, ChatGPTLoginError, ClockFn, PLAN_SCOPE, RESOURCE,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tiny_http::{Header, Method, Response, Server};
use url::{form_urlencoded, Url};

fn full_scope() -> String {
    format!("openid profile email offline_access resource.invoke {PLAN_SCOPE}")
}

fn make_jwt(claims: &Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"alg": "RS256"})).unwrap());
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
    format!("{header}.{payload}.c2lnbmF0dXJl")
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

struct FakeClock {
    ahead: Mutex<f64>,
}

impl FakeClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ahead: Mutex::new(0.0),
        })
    }

    fn advance(&self, delta: f64) {
        *self.ahead.lock().unwrap() += delta;
    }

    fn as_fn(self: &Arc<Self>) -> ClockFn {
        let clock = Arc::clone(self);
        Arc::new(move || now_secs() + *clock.ahead.lock().unwrap())
    }
}

struct FakeAuthState {
    origin: String,
    client_id: String,
    email: String,
    subject: String,
    granted_scope: String,
    expires_in: i64,
    authorize_params: Vec<HashMap<String, String>>,
    token_requests: Vec<HashMap<String, String>>,
    revoked: Vec<HashMap<String, String>>,
    refresh_error: Option<(u16, Value)>,
    refresh_delay: Duration,
    deny: bool,
    codes: HashMap<String, HashMap<String, String>>,
    live_refresh: Option<String>,
    serial: u64,
}

struct FakeAuth {
    state: Arc<Mutex<FakeAuthState>>,
    origin: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeAuth {
    fn start() -> Self {
        let server = Arc::new(Server::http(("127.0.0.1", 0)).unwrap());
        let port = server.server_addr().to_ip().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let state = Arc::new(Mutex::new(FakeAuthState {
            origin: origin.clone(),
            client_id: "client-issued-1".to_string(),
            email: "you@example.com".to_string(),
            subject: "user-sub-1".to_string(),
            granted_scope: full_scope(),
            expires_in: 3600,
            authorize_params: Vec::new(),
            token_requests: Vec::new(),
            revoked: Vec::new(),
            refresh_error: None,
            refresh_delay: Duration::ZERO,
            deny: false,
            codes: HashMap::new(),
            live_refresh: None,
            serial: 0,
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let srv_state = Arc::clone(&state);
        let srv_shutdown = Arc::clone(&shutdown);
        let srv = Arc::clone(&server);

        let handle = thread::spawn(move || {
            while !srv_shutdown.load(Ordering::SeqCst) {
                match srv.recv_timeout(Duration::from_millis(30)) {
                    Ok(Some(req)) => {
                        let st = Arc::clone(&srv_state);
                        thread::spawn(move || handle_request(req, &st));
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        });

        Self {
            state,
            origin,
            shutdown,
            handle: Some(handle),
        }
    }

    fn close(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for FakeAuth {
    fn drop(&mut self) {
        self.close();
    }
}

fn json_response(status: u16, body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    let payload = serde_json::to_vec(body).unwrap();
    Response::from_data(payload)
        .with_status_code(status)
        .with_header(Header::from_bytes("Content-Type", "application/json").unwrap())
}

fn parse_form(raw: &str) -> HashMap<String, String> {
    form_urlencoded::parse(raw.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn issue_tokens(st: &mut FakeAuthState, nonce: Option<&str>) -> Value {
    st.serial += 1;
    let refresh = format!("refresh-{}", st.serial);
    st.live_refresh = Some(refresh.clone());
    let mut claims = json!({
        "iss": st.origin,
        "aud": st.client_id,
        "sub": st.subject,
        "email": st.email,
        "exp": (now_secs() as i64) + 3600,
    });
    if let Some(n) = nonce {
        claims["nonce"] = Value::String(n.to_string());
    }
    json!({
        "access_token": format!("access-{}", st.serial),
        "refresh_token": refresh,
        "id_token": make_jwt(&claims),
        "token_type": "Bearer",
        "expires_in": st.expires_in,
        "scope": st.granted_scope,
    })
}

fn handle_request(mut req: tiny_http::Request, state: &Arc<Mutex<FakeAuthState>>) {
    let parsed = Url::parse(&format!("http://127.0.0.1{}", req.url())).unwrap();
    match (req.method(), parsed.path()) {
        (&Method::Get, "/api/accounts/authorize") => {
            let params: HashMap<String, String> = parsed
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            let redirect = {
                let mut st = state.lock().unwrap();
                st.authorize_params.push(params.clone());
                let code = format!("code-{}", st.authorize_params.len());
                st.codes.insert(code.clone(), params.clone());
                let mut reply = form_urlencoded::Serializer::new(String::new());
                if st.deny {
                    reply
                        .append_pair("error", "access_denied")
                        .append_pair("state", &params["state"]);
                } else {
                    reply
                        .append_pair("code", &code)
                        .append_pair("state", &params["state"])
                        .append_pair("scope", &st.granted_scope);
                }
                if params.get("client_id").map(String::as_str) == Some("dynamic_agent_client") {
                    reply.append_pair("client_id", &st.client_id);
                }
                format!("{}?{}", params["redirect_uri"], reply.finish())
            };
            let resp =
                Response::empty(302).with_header(Header::from_bytes("Location", redirect).unwrap());
            let _ = req.respond(resp);
        }
        (&Method::Get, "/.well-known/openid-configuration") => {
            let origin = state.lock().unwrap().origin.clone();
            let _ = req.respond(json_response(
                200,
                &json!({"revocation_endpoint": format!("{origin}/oauth/revoke")}),
            ));
        }
        (&Method::Post, "/api/accounts/oauth/token") => {
            let mut raw = String::new();
            let _ = req.as_reader().read_to_string(&mut raw);
            let form = parse_form(&raw);

            if form.get("grant_type").map(String::as_str) == Some("authorization_code") {
                let resp = {
                    let mut st = state.lock().unwrap();
                    st.token_requests.push(form.clone());
                    let params = st.codes.remove(&form["code"]).expect("known auth code");
                    let challenge =
                        URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes()));
                    assert_eq!(challenge, params["code_challenge"]);
                    assert_eq!(form["redirect_uri"], params["redirect_uri"]);
                    assert_eq!(form["client_id"], st.client_id);
                    let tokens = issue_tokens(&mut st, Some(&params["nonce"]));
                    json_response(200, &tokens)
                };
                let _ = req.respond(resp);
                return;
            }

            let delay = {
                let mut st = state.lock().unwrap();
                st.token_requests.push(form.clone());
                st.refresh_delay
            };
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            let resp = {
                let mut st = state.lock().unwrap();
                if let Some((status, ref body)) = st.refresh_error {
                    json_response(status, body)
                } else if form.get("refresh_token") != st.live_refresh.as_ref() {
                    json_response(400, &json!({"error": "refresh_token_reused"}))
                } else {
                    let tokens = issue_tokens(&mut st, None);
                    json_response(200, &tokens)
                }
            };
            let _ = req.respond(resp);
        }
        (&Method::Post, "/oauth/revoke") => {
            let mut raw = String::new();
            let _ = req.as_reader().read_to_string(&mut raw);
            let form = parse_form(&raw);
            state.lock().unwrap().revoked.push(form);
            let _ = req.respond(Response::empty(200));
        }
        _ => {
            let _ = req.respond(json_response(404, &json!({})));
        }
    }
}

fn browser(url: &str) {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();
    let _ = agent.get(url).call().expect("browser follow redirect");
}

fn make_account(auth: &FakeAuth, home: &Path, clock: Option<&Arc<FakeClock>>) -> ChatGPTAccount {
    let mut acct = ChatGPTAccount::new(home)
        .with_auth_origin(&auth.origin)
        .with_callback_port(0)
        .with_retry_delays(vec![Duration::ZERO; 3]);
    if let Some(c) = clock {
        acct = acct.with_clock(c.as_fn());
    }
    acct
}

// ---------------------------------------------------------------------------
// Tests (mirroring tests/test_chatgpt_login.py)
// ---------------------------------------------------------------------------

#[test]
fn first_sign_in_registers_caliper_and_stores_login_with_mode_0600() {
    let auth = FakeAuth::start();
    let tmp = TempDir::new().unwrap();

    let email = make_account(&auth, tmp.path(), None)
        .sign_in(browser)
        .unwrap();
    assert_eq!(email, "you@example.com");

    let params = auth.state.lock().unwrap().authorize_params[0].clone();
    assert_eq!(params["client_id"], "dynamic_agent_client");
    assert_eq!(params["agent_name_hint"], "Caliper");
    assert!(params["ext_agent_host_id"].starts_with("urn:uuid:"));
    assert_eq!(params["scope"], full_scope());
    assert_eq!(params["resource"], RESOURCE);
    assert_eq!(params["code_challenge_method"], "S256");
    let redir = Url::parse(&params["redirect_uri"]).unwrap();
    assert_eq!(redir.host_str(), Some("127.0.0.1"));
    assert_eq!(redir.path(), "/auth/callback");

    assert!(make_account(&auth, tmp.path(), None).signed_in());
    assert_eq!(
        make_account(&auth, tmp.path(), None)
            .access_token(60)
            .unwrap(),
        "access-1"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(tmp.path().join("chatgpt.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn later_sign_in_reuses_issued_client_and_host() {
    let auth = FakeAuth::start();
    let tmp = TempDir::new().unwrap();

    make_account(&auth, tmp.path(), None)
        .sign_in(browser)
        .unwrap();
    make_account(&auth, tmp.path(), None)
        .sign_in(browser)
        .unwrap();

    let all = auth.state.lock().unwrap().authorize_params.clone();
    assert_eq!(all.len(), 2);
    let (first, again) = (&all[0], &all[1]);
    assert_eq!(again["client_id"], "client-issued-1");
    assert!(!again.contains_key("agent_name_hint"));
    assert_eq!(again["login_hint"], "you@example.com");
    assert_eq!(again["ext_agent_host_id"], first["ext_agent_host_id"]);
    assert_eq!(
        make_account(&auth, tmp.path(), None)
            .access_token(60)
            .unwrap(),
        "access-2"
    );
}

#[test]
fn sign_in_without_plan_usage_says_how_to_allow_it() {
    let auth = FakeAuth::start();
    auth.state.lock().unwrap().granted_scope =
        "openid profile email offline_access resource.invoke".to_string();
    let tmp = TempDir::new().unwrap();

    let err = make_account(&auth, tmp.path(), None)
        .sign_in(browser)
        .unwrap_err();
    assert!(err.to_string().contains("allow"));
    assert!(!make_account(&auth, tmp.path(), None).signed_in());
}

#[test]
fn token_about_to_expire_is_refreshed_and_rotation_kept() {
    let auth = FakeAuth::start();
    let tmp = TempDir::new().unwrap();
    let clock = FakeClock::new();

    make_account(&auth, tmp.path(), Some(&clock))
        .sign_in(browser)
        .unwrap();
    clock.advance(3570.0);

    assert_eq!(
        make_account(&auth, tmp.path(), Some(&clock))
            .access_token(120)
            .unwrap(),
        "access-2"
    );
    let last_req = auth
        .state
        .lock()
        .unwrap()
        .token_requests
        .last()
        .unwrap()
        .clone();
    assert_eq!(last_req["grant_type"], "refresh_token");
    assert_eq!(last_req["client_id"], "client-issued-1");
    assert_eq!(last_req["refresh_token"], "refresh-1");
    assert_eq!(last_req["resource"], RESOURCE);

    clock.advance(3570.0);
    assert_eq!(
        make_account(&auth, tmp.path(), Some(&clock))
            .access_token(120)
            .unwrap(),
        "access-3"
    );
    let next_req = auth
        .state
        .lock()
        .unwrap()
        .token_requests
        .last()
        .unwrap()
        .clone();
    assert_eq!(next_req["refresh_token"], "refresh-2");
}

#[test]
fn token_that_lasts_attempt_is_not_refreshed() {
    let auth = FakeAuth::start();
    let tmp = TempDir::new().unwrap();

    make_account(&auth, tmp.path(), None)
        .sign_in(browser)
        .unwrap();
    assert_eq!(
        make_account(&auth, tmp.path(), None)
            .access_token(120)
            .unwrap(),
        "access-1"
    );
    let grants: Vec<String> = auth
        .state
        .lock()
        .unwrap()
        .token_requests
        .iter()
        .map(|r| r["grant_type"].clone())
        .collect();
    assert_eq!(grants, vec!["authorization_code"]);
}

#[test]
fn attempts_starting_together_refresh_once() {
    let auth = FakeAuth::start();
    let tmp = TempDir::new().unwrap();
    let clock = FakeClock::new();

    make_account(&auth, tmp.path(), Some(&clock))
        .sign_in(browser)
        .unwrap();
    clock.advance(3570.0);
    auth.state.lock().unwrap().refresh_delay = Duration::from_millis(250);

    let handles: Vec<_> = (0..4)
        .map(|_| {
            let acct = make_account(&auth, tmp.path(), Some(&clock));
            thread::spawn(move || acct.access_token(120).unwrap())
        })
        .collect();
    let tokens: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    assert_eq!(tokens, vec!["access-2"; 4]);
    let refreshes = auth
        .state
        .lock()
        .unwrap()
        .token_requests
        .iter()
        .filter(|r| r["grant_type"] == "refresh_token")
        .count();
    assert_eq!(refreshes, 1);
}

#[test]
fn attempt_longer_than_token_takes_new_one_without_churning() {
    let auth = FakeAuth::start();
    let tmp = TempDir::new().unwrap();
    let clock = FakeClock::new();

    let acct = make_account(&auth, tmp.path(), Some(&clock));
    acct.sign_in(browser).unwrap();

    assert_eq!(acct.access_token(7200).unwrap(), "access-1");
    clock.advance(600.0);
    assert_eq!(acct.access_token(7200).unwrap(), "access-2");
    assert_eq!(acct.access_token(7200).unwrap(), "access-2");
}

#[test]
fn refused_refresh_asks_for_new_sign_in_and_does_not_repeat_until_relogin() {
    for code in [
        "refresh_token_reused",
        "refresh_token_expired",
        "invalid_grant",
    ] {
        let auth = FakeAuth::start();
        let tmp = TempDir::new().unwrap();
        let clock = FakeClock::new();
        make_account(&auth, tmp.path(), Some(&clock))
            .sign_in(browser)
            .unwrap();
        clock.advance(3570.0);
        auth.state.lock().unwrap().refresh_error = Some((400, json!({"error": code})));

        for _ in 0..3 {
            let err = make_account(&auth, tmp.path(), Some(&clock))
                .access_token(120)
                .unwrap_err();
            match err {
                ChatGPTAuthError::LoginRequired {
                    message,
                    backend,
                    command,
                } => {
                    assert_eq!(backend, "codex");
                    assert_eq!(command, vec!["caliper", "login", "chatgpt"]);
                    assert!(message.contains(code));
                }
                other => panic!("expected LoginRequired, got {other:?}"),
            }
        }
        assert!(make_account(&auth, tmp.path(), Some(&clock)).signed_in());
        let refreshes = auth
            .state
            .lock()
            .unwrap()
            .token_requests
            .iter()
            .filter(|r| r["grant_type"] == "refresh_token")
            .count();
        assert_eq!(refreshes, 1);

        // New sign-in clears lapsed state.
        auth.state.lock().unwrap().refresh_error = None;
        make_account(&auth, tmp.path(), Some(&clock))
            .sign_in(browser)
            .unwrap();
        assert_eq!(
            make_account(&auth, tmp.path(), Some(&clock))
                .access_token(120)
                .unwrap(),
            "access-2"
        );
    }
}

#[test]
fn unreachable_auth_server_is_not_a_lapsed_login_and_retries_three_times() {
    let auth = FakeAuth::start();
    let tmp = TempDir::new().unwrap();
    let clock = FakeClock::new();

    make_account(&auth, tmp.path(), Some(&clock))
        .sign_in(browser)
        .unwrap();
    clock.advance(3570.0);
    auth.state.lock().unwrap().refresh_error = Some((503, json!({})));

    let err = make_account(&auth, tmp.path(), Some(&clock))
        .access_token(120)
        .unwrap_err();
    assert!(matches!(err, ChatGPTAuthError::ConfigError(_)));
    let refreshes = auth
        .state
        .lock()
        .unwrap()
        .token_requests
        .iter()
        .filter(|r| r["grant_type"] == "refresh_token")
        .count();
    assert_eq!(refreshes, 3);
}

#[test]
fn unknown_client_needs_a_new_registration() {
    let auth = FakeAuth::start();
    let tmp = TempDir::new().unwrap();
    let clock = FakeClock::new();

    make_account(&auth, tmp.path(), Some(&clock))
        .sign_in(browser)
        .unwrap();
    clock.advance(3570.0);
    auth.state.lock().unwrap().refresh_error = Some((401, json!({"error": "invalid_client"})));

    let err = make_account(&auth, tmp.path(), Some(&clock))
        .access_token(120)
        .unwrap_err();
    match err {
        ChatGPTAuthError::ConfigError(msg) => assert!(msg.contains("caliper logout chatgpt")),
        other => panic!("expected ConfigError, got {other:?}"),
    }
}

#[test]
fn signing_out_revokes_session_and_offline_sign_out_still_forgets() {
    // 1. Online sign-out revokes refresh token and keeps host-id.
    let auth = FakeAuth::start();
    let tmp = TempDir::new().unwrap();
    make_account(&auth, tmp.path(), None)
        .sign_in(browser)
        .unwrap();
    assert!(make_account(&auth, tmp.path(), None).sign_out().unwrap());
    let revoked = auth.state.lock().unwrap().revoked.clone();
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0]["token"], "refresh-1");
    assert_eq!(revoked[0]["token_type_hint"], "refresh_token");
    assert_eq!(revoked[0]["client_id"], "client-issued-1");
    assert!(!make_account(&auth, tmp.path(), None).signed_in());
    assert!(tmp.path().join("host-id").is_file());

    // 2. Offline sign-out returns false but still removes chatgpt.json.
    let mut auth2 = FakeAuth::start();
    let tmp2 = TempDir::new().unwrap();
    make_account(&auth2, tmp2.path(), None)
        .sign_in(browser)
        .unwrap();
    auth2.close();
    assert!(!make_account(&auth2, tmp2.path(), None).sign_out().unwrap());
    assert!(!make_account(&auth2, tmp2.path(), None).signed_in());
}

#[test]
fn declined_sign_in_and_different_account_guard_and_port_fallback() {
    // 1. Declined sign-in stores nothing.
    let auth = FakeAuth::start();
    auth.state.lock().unwrap().deny = true;
    let tmp = TempDir::new().unwrap();
    let err = make_account(&auth, tmp.path(), None)
        .sign_in(browser)
        .unwrap_err();
    assert!(err.to_string().contains("access_denied"));
    assert!(auth.state.lock().unwrap().token_requests.is_empty());
    assert!(!make_account(&auth, tmp.path(), None).signed_in());

    // 2. Different account sign-in is rejected.
    let auth2 = FakeAuth::start();
    let tmp2 = TempDir::new().unwrap();
    make_account(&auth2, tmp2.path(), None)
        .sign_in(browser)
        .unwrap();
    auth2.state.lock().unwrap().subject = "different-user-sub".to_string();
    let err2 = make_account(&auth2, tmp2.path(), None)
        .sign_in(browser)
        .unwrap_err();
    assert!(err2.to_string().contains("Different ChatGPT account"));

    // 3. Busy callback port falls back cleanly to ephemeral port 0.
    let busy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let busy_port = busy.local_addr().unwrap().port();
    let tmp3 = TempDir::new().unwrap();
    let acct = ChatGPTAccount::new(tmp3.path())
        .with_auth_origin(&auth2.origin)
        .with_callback_port(busy_port);
    assert_eq!(acct.sign_in(browser).unwrap(), "you@example.com");
    drop(busy);
}

#[test]
fn identity_validation_covers_missing_malformed_and_claim_checks() {
    let auth = FakeAuth::start();
    let tmp = TempDir::new().unwrap();
    let acct = make_account(&auth, tmp.path(), None);

    assert_eq!(
        acct.validate_identity(None, "client-id", "nonce")
            .unwrap_err(),
        ChatGPTLoginError("ChatGPT returned no usable ID token.".to_string())
    );
    assert_eq!(
        acct.validate_identity(Some("not-a-jwt"), "client-id", "nonce")
            .unwrap_err(),
        ChatGPTLoginError("ChatGPT returned no usable ID token.".to_string())
    );

    let future_exp = (now_secs() as i64) + 3600;
    // Array aud succeeds.
    let good = make_jwt(&json!({
        "iss": auth.origin,
        "nonce": "n1",
        "aud": ["other", "client-id"],
        "exp": future_exp,
        "sub": "sub-1",
    }));
    assert!(acct
        .validate_identity(Some(&good), "client-id", "n1")
        .is_ok());

    // Expired token rejected.
    let expired = make_jwt(&json!({
        "iss": auth.origin,
        "nonce": "n1",
        "aud": "client-id",
        "exp": (now_secs() as i64) - 10,
        "sub": "sub-1",
    }));
    assert!(acct
        .validate_identity(Some(&expired), "client-id", "n1")
        .unwrap_err()
        .to_string()
        .contains("another sign-in"));

    // Wrong nonce rejected.
    let wrong_nonce = make_jwt(&json!({
        "iss": auth.origin,
        "nonce": "wrong",
        "aud": "client-id",
        "exp": future_exp,
        "sub": "sub-1",
    }));
    assert!(acct
        .validate_identity(Some(&wrong_nonce), "client-id", "n1")
        .is_err());
}
