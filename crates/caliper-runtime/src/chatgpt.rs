//! Caliper's Sign in with ChatGPT OAuth login for codex (docs/adr/0039).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use caliper_core::{config_home, json_dict, json_dict_file};
use fs2::FileExt as _;
use rand::rngs::OsRng;
use rand::RngCore as _;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tiny_http::{Method, Response, Server};
use url::{form_urlencoded, Url};
use uuid::Uuid;

use crate::fs_util::write_private;

/// OAuth resource audience requested during Sign in with ChatGPT.
pub const RESOURCE: &str = "https://api.openai.com/v1";

/// Scope required to authorize using the user's ChatGPT plan.
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";

/// CLI command suggested when the stored ChatGPT login has lapsed.
pub const LOGIN_COMMAND: &[&str] = &["caliper", "login", "chatgpt"];

/// Default OpenAI auth origin.
pub const DEFAULT_AUTH_ORIGIN: &str = "https://auth.openai.com";

/// Default preferred loopback callback port (falls back to an ephemeral port if unavailable).
pub const DEFAULT_CALLBACK_PORT: u16 = 1455;

static THREAD_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Error raised during interactive [`ChatGPTAccount::sign_in`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct ChatGPTLoginError(pub String);

/// Error raised while obtaining an access token or signing out.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ChatGPTAuthError {
    /// Non-lapsed configuration or transient transport/server error.
    #[error("{0}")]
    ConfigError(String),
    /// Stored login has lapsed or lacks required scope; user must re-run `caliper login chatgpt`.
    #[error("{message}")]
    LoginRequired {
        message: String,
        backend: String,
        command: Vec<String>,
    },
}

/// Clock source returning Unix epoch seconds as `f64`.
pub type ClockFn = Arc<dyn Fn() -> f64 + Send + Sync>;

fn system_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Return the default [`ChatGPTAccount`] backed by [`caliper_core::config_home`].
pub fn chatgpt_account() -> ChatGPTAccount {
    ChatGPTAccount::new(config_home())
}

/// Manages Caliper's Sign in with ChatGPT OAuth credentials on disk (`chatgpt.json`).
#[derive(Clone)]
pub struct ChatGPTAccount {
    home: PathBuf,
    path: PathBuf,
    auth_origin: String,
    callback_port: u16,
    clock: ClockFn,
    retry_delays: Vec<Duration>,
    login_timeout: Duration,
}

impl ChatGPTAccount {
    /// Construct an account rooted at `home` with default auth origin, port, and wall clock.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        let path = home.join("chatgpt.json");
        Self {
            home,
            path,
            auth_origin: DEFAULT_AUTH_ORIGIN.to_string(),
            callback_port: DEFAULT_CALLBACK_PORT,
            clock: Arc::new(system_clock),
            retry_delays: vec![
                Duration::from_secs(1),
                Duration::from_secs(3),
                Duration::ZERO,
            ],
            login_timeout: Duration::from_secs(300),
        }
    }

    /// Override the OAuth issuer / auth origin URL (e.g. for local test servers).
    pub fn with_auth_origin(mut self, origin: impl Into<String>) -> Self {
        self.auth_origin = origin.into();
        self
    }

    /// Override the preferred loopback callback port (`0` selects an ephemeral port immediately).
    pub fn with_callback_port(mut self, port: u16) -> Self {
        self.callback_port = port;
        self
    }

    /// Inject a custom wall clock (returns Unix epoch seconds).
    pub fn with_clock(mut self, clock: ClockFn) -> Self {
        self.clock = clock;
        self
    }

    /// Override retry backoff schedule (default `[1s, 3s, 0s]`; tests can pass zero durations).
    pub fn with_retry_delays(mut self, delays: Vec<Duration>) -> Self {
        self.retry_delays = if delays.is_empty() {
            vec![Duration::ZERO]
        } else {
            delays
        };
        self
    }

    /// Override how long [`ChatGPTAccount::sign_in`] waits for the loopback callback.
    pub fn with_login_timeout(mut self, timeout: Duration) -> Self {
        self.login_timeout = timeout;
        self
    }

    /// Directory holding `chatgpt.json`, `chatgpt.lock`, and `host-id`.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Path to `chatgpt.json`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return `true` when `chatgpt.json` exists on disk.
    pub fn signed_in(&self) -> bool {
        self.path.is_file()
    }

    /// Run the interactive PKCE OAuth flow, opening `open_browser` with the authorize URL.
    ///
    /// Returns the signed-in account's email (or subject if email is absent).
    pub fn sign_in<F>(&self, open_browser: F) -> Result<String, ChatGPTLoginError>
    where
        F: FnOnce(&str),
    {
        let saved = json_dict_file(&self.path).unwrap_or_default();
        let saved_cid = saved
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let state = token_urlsafe(32);
        let nonce = token_urlsafe(32);
        let verifier = token_urlsafe(64);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

        let host_path = self.home.join("host-id");
        if !host_path.is_file() {
            write_private(&host_path, &format!("urn:uuid:{}\n", Uuid::new_v4()))
                .map_err(|err| ChatGPTLoginError(format!("Failed to save host-id: {err}")))?;
        }
        let host_id = fs::read_to_string(&host_path)
            .map_err(|err| ChatGPTLoginError(format!("Failed to read host-id: {err}")))?
            .trim()
            .to_string();

        let server = Server::http(("127.0.0.1", self.callback_port))
            .or_else(|_| Server::http(("127.0.0.1", 0)))
            .map_err(|err| ChatGPTLoginError(format!("Failed to bind callback server: {err}")))?;
        let port = server
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .ok_or_else(|| ChatGPTLoginError("Failed to determine callback port.".to_string()))?;

        let callback_state =
            Arc::new((Mutex::new(None::<HashMap<String, String>>), Condvar::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let srv_state = Arc::clone(&callback_state);
        let srv_shutdown = Arc::clone(&shutdown);

        let server_thread = thread::Builder::new()
            .name("caliper-chatgpt-callback".to_string())
            .spawn(move || {
                while !srv_shutdown.load(Ordering::SeqCst) {
                    match server.recv_timeout(Duration::from_millis(50)) {
                        Ok(Some(req)) => {
                            let is_get = req.method() == &Method::Get;
                            let parsed = Url::parse(&format!("http://127.0.0.1{}", req.url()));
                            let (lock, cvar) = &*srv_state;
                            let already_done =
                                lock.lock().unwrap_or_else(|e| e.into_inner()).is_some();
                            let ok = is_get
                                && !already_done
                                && parsed.as_ref().is_ok_and(|u| u.path() == "/auth/callback");
                            if ok {
                                let url = parsed.expect("checked ok");
                                let mut params = HashMap::new();
                                for (k, v) in url.query_pairs() {
                                    params
                                        .entry(k.into_owned())
                                        .or_insert_with(|| v.into_owned());
                                }
                                let resp = Response::from_string(
                                    "Signed in to caliper. You can close this tab.\n",
                                )
                                .with_status_code(200);
                                let _ = req.respond(resp);
                                let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                                *slot = Some(params);
                                cvar.notify_all();
                                return;
                            } else {
                                let _ = req.respond(Response::empty(404));
                            }
                        }
                        Ok(None) => {}
                        Err(_) => return,
                    }
                }
            })
            .map_err(|err| ChatGPTLoginError(format!("Failed to start callback thread: {err}")))?;

        let _server_guard = CallbackServerGuard {
            shutdown: Arc::clone(&shutdown),
            handle: Some(server_thread),
        };

        let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
        let scope = format!("openid profile email offline_access resource.invoke {PLAN_SCOPE}");
        let mut query = form_urlencoded::Serializer::new(String::new());
        query
            .append_pair(
                "client_id",
                saved_cid.as_deref().unwrap_or("dynamic_agent_client"),
            )
            .append_pair("ext_agent_host_id", &host_id)
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("scope", &scope)
            .append_pair("resource", RESOURCE)
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", &challenge);
        if saved_cid.is_some() {
            let email_hint = saved.get("email").and_then(Value::as_str).unwrap_or("");
            query.append_pair("login_hint", email_hint);
        } else {
            query.append_pair("agent_name_hint", "Caliper");
        }
        let authorize_url = format!(
            "{}/api/accounts/authorize?{}",
            self.auth_origin,
            query.finish()
        );

        open_browser(&authorize_url);

        let reply = wait_for_callback(&callback_state, self.login_timeout);
        drop(_server_guard);

        let reply = reply
            .ok_or_else(|| ChatGPTLoginError("No sign-in arrived within 5 minutes.".into()))?;

        require(
            reply.get("state").map(String::as_str) == Some(state.as_str()),
            "Sign-in state mismatch.",
        )?;
        if let Some(err) = reply.get("error") {
            return Err(ChatGPTLoginError(format!("Sign-in failed ({err}).")));
        }

        let issued = reply.get("client_id").filter(|s| !s.is_empty()).cloned();
        require(
            !(saved_cid.is_some() && issued.is_some() && issued != saved_cid),
            "Wrong caliper registration.",
        )?;
        let cid = saved_cid.or(issued).ok_or_else(|| {
            ChatGPTLoginError("ChatGPT did not finish registering caliper.".into())
        })?;

        let auth_code = reply.get("code").map(String::as_str).unwrap_or("");
        let (status, tokens, err_code) = self.token_request(
            "authorization_code",
            &cid,
            false,
            &[
                ("code", auth_code),
                ("code_verifier", &verifier),
                ("redirect_uri", &redirect_uri),
            ],
        );
        if status != Some(200) {
            let detail = err_code
                .or_else(|| status.map(|s| s.to_string()))
                .unwrap_or_else(|| "None".to_string());
            return Err(ChatGPTLoginError(format!("Sign-in refused ({detail}).")));
        }

        let id_token = tokens.get("id_token").and_then(Value::as_str);
        let claims = self.validate_identity(id_token, &cid, &nonce)?;
        let sub = claims
            .get("sub")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let email = claims
            .get("email")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let iss = claims
            .get("iss")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let prev_subject = saved.get("subject").and_then(Value::as_str);
        require(
            prev_subject.is_none() || prev_subject == Some(sub.as_str()),
            "Different ChatGPT account; run `caliper logout chatgpt` first.",
        )?;

        let granted_scope = tokens.get("scope").and_then(Value::as_str).unwrap_or("");
        require(
            granted_scope.split_whitespace().any(|s| s == PLAN_SCOPE),
            "Plan usage not allowed; re-login to allow.",
        )?;

        let mut base = Map::new();
        base.insert("client_id".to_string(), Value::String(cid));
        base.insert("issuer".to_string(), Value::String(iss));
        base.insert("subject".to_string(), Value::String(sub.clone()));
        base.insert(
            "email".to_string(),
            match &email {
                Some(e) => Value::String(e.clone()),
                None => Value::Null,
            },
        );

        let _lock = self
            .lock_account()
            .map_err(|err| ChatGPTLoginError(format!("Failed to lock account: {err}")))?;
        self.save_tokens(base, &tokens)
            .map_err(|err| ChatGPTLoginError(format!("Failed to save login: {err}")))?;

        Ok(email.unwrap_or(sub))
    }

    /// Decode and validate the JWT `id_token` payload (`iss`, `nonce`, `aud`, `exp`, `sub`).
    pub fn validate_identity(
        &self,
        id_token: Option<&str>,
        client_id: &str,
        nonce: &str,
    ) -> Result<Map<String, Value>, ChatGPTLoginError> {
        let claims = id_token
            .and_then(|tok| tok.split('.').nth(1))
            .and_then(|part| URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|raw| json_dict(&raw));
        let Some(claims) = claims else {
            return Err(ChatGPTLoginError(
                "ChatGPT returned no usable ID token.".to_string(),
            ));
        };

        let iss_ok = claims.get("iss").and_then(Value::as_str) == Some(self.auth_origin.as_str());
        let nonce_ok = claims.get("nonce").and_then(Value::as_str) == Some(nonce);
        let aud_ok = match claims.get("aud") {
            Some(Value::String(s)) => s == client_id,
            Some(Value::Array(arr)) => arr.iter().any(|item| item.as_str() == Some(client_id)),
            _ => false,
        };
        let exp_ok = claims
            .get("exp")
            .and_then(Value::as_f64)
            .is_some_and(|exp| exp >= (self.clock)());
        let sub_ok = claims
            .get("sub")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());

        require(
            iss_ok && nonce_ok && aud_ok && exp_ok && sub_ok,
            "ChatGPT returned an ID token for another sign-in.",
        )?;
        Ok(claims)
    }

    /// Return a valid access token expected to last at least `lasting` seconds, refreshing if needed.
    pub fn access_token(&self, lasting: i64) -> Result<String, ChatGPTAuthError> {
        let _lock = self.lock_account()?;
        let mut rec = self.read_record()?;

        if let Some(reason) = rec
            .get("lapsed")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Err(lapsed(reason));
        }

        let scope = rec.get("scope").and_then(Value::as_str).unwrap_or("");
        if !scope.split_whitespace().any(|s| s == PLAN_SCOPE) {
            return Err(lapsed("it may not use your ChatGPT plan"));
        }

        let expires_at = rec.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0);
        let lifetime = rec.get("lifetime").and_then(Value::as_f64).unwrap_or(0.0);
        let left = expires_at - (self.clock)();

        if left < (lasting as f64) && left < 0.9 * lifetime {
            let rtok = rec
                .get("refresh_token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let cid = rec
                .get("client_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let (status, body, code) =
                self.token_request("refresh_token", &cid, true, &[("refresh_token", &rtok)]);

            if status.is_none() || status.is_some_and(|s| s >= 500 || s == 429) {
                let err = status
                    .map(|s| s.to_string())
                    .or(code)
                    .unwrap_or_else(|| "no reply".to_string());
                return Err(ChatGPTAuthError::ConfigError(format!(
                    "Refresh failed ({err})."
                )));
            }
            if code.as_deref() == Some("invalid_client") {
                return Err(ChatGPTAuthError::ConfigError(
                    "Invalid client; run `caliper logout chatgpt`, then login.".to_string(),
                ));
            }
            let has_access = body
                .get("access_token")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if status != Some(200) || !has_access {
                let reason = code.unwrap_or_else(|| format!("HTTP {}", status.unwrap_or(0)));
                rec.insert("lapsed".to_string(), Value::String(reason.clone()));
                let serialized = serde_json::to_string(&Value::Object(rec))
                    .map_err(|err| ChatGPTAuthError::ConfigError(err.to_string()))?;
                write_private(&self.path, &serialized)
                    .map_err(|err| ChatGPTAuthError::ConfigError(err.to_string()))?;
                return Err(lapsed(&reason));
            }
            rec = self.save_tokens(rec, &body)?;
        }

        rec.get("access_token")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                ChatGPTAuthError::ConfigError("Missing access_token in chatgpt.json".into())
            })
    }

    /// Revoke the stored refresh token (best-effort) and remove `chatgpt.json` from disk.
    ///
    /// Returns `Ok(true)` if the revocation endpoint returned HTTP 200, `Ok(false)` otherwise.
    pub fn sign_out(&self) -> Result<bool, ChatGPTAuthError> {
        let _lock = self.lock_account()?;
        let rec = self.read_record()?;

        let disc_url = format!("{}/.well-known/openid-configuration", self.auth_origin);
        let (status, disc, _) = self.http_json(&disc_url, None, true);
        let ep = if status == Some(200) {
            disc.get("revocation_endpoint").and_then(Value::as_str)
        } else {
            None
        };

        let cid = rec.get("client_id").and_then(Value::as_str).unwrap_or("");
        let tok = rec
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        let revoked = match ep {
            Some(url) if url.starts_with("http://") || url.starts_with("https://") => {
                let form = [
                    ("token", tok),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", cid),
                ];
                self.http_json(url, Some(&form), true).0 == Some(200)
            }
            _ => false,
        };

        fs::remove_file(&self.path).map_err(|err| {
            ChatGPTAuthError::ConfigError(format!("Failed to remove login: {err}"))
        })?;
        Ok(revoked)
    }

    fn read_record(&self) -> Result<Map<String, Value>, ChatGPTAuthError> {
        let raw = fs::read_to_string(&self.path).map_err(|err| {
            ChatGPTAuthError::ConfigError(format!("Failed to read chatgpt.json: {err}"))
        })?;
        json_dict(&raw).ok_or_else(|| {
            ChatGPTAuthError::ConfigError("Invalid JSON object in chatgpt.json".to_string())
        })
    }

    fn lock_account(&self) -> Result<AccountLock<'_>, ChatGPTAuthError> {
        fs::create_dir_all(&self.home).map_err(|err| {
            ChatGPTAuthError::ConfigError(format!("Failed to create config dir: {err}"))
        })?;
        let thread_guard = THREAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(self.home.join("chatgpt.lock"))
            .map_err(|err| {
                ChatGPTAuthError::ConfigError(format!("Failed to open lock file: {err}"))
            })?;
        file.lock_exclusive().map_err(|err| {
            ChatGPTAuthError::ConfigError(format!("Failed to acquire lock: {err}"))
        })?;
        Ok(AccountLock {
            file,
            _thread_guard: thread_guard,
        })
    }

    fn save_tokens(
        &self,
        mut rec: Map<String, Value>,
        tok: &Map<String, Value>,
    ) -> Result<Map<String, Value>, ChatGPTAuthError> {
        let now = (self.clock)();
        let life = tok
            .get("expires_in")
            .and_then(Value::as_f64)
            .unwrap_or(3600.0);

        rec.entry("token_type".to_string())
            .or_insert_with(|| Value::String("Bearer".to_string()));
        rec.entry("scope".to_string())
            .or_insert_with(|| Value::String(String::new()));
        rec.entry("refresh_token".to_string())
            .or_insert(Value::Null);

        for key in [
            "access_token",
            "id_token",
            "refresh_token",
            "token_type",
            "scope",
        ] {
            if let Some(val) = tok.get(key) {
                if is_truthy_json(val) {
                    rec.insert(key.to_string(), val.clone());
                }
            }
        }
        rec.insert("expires_at".to_string(), Value::from(now + life));
        rec.insert("lifetime".to_string(), Value::from(life));
        rec.insert("saved_at".to_string(), Value::from(now));

        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Object(rec.clone()))
                .map_err(|err| ChatGPTAuthError::ConfigError(err.to_string()))?
        );
        write_private(&self.path, &text)
            .map_err(|err| ChatGPTAuthError::ConfigError(err.to_string()))?;
        Ok(rec)
    }

    fn token_request(
        &self,
        grant: &str,
        cid: &str,
        retry: bool,
        extra: &[(&str, &str)],
    ) -> (Option<u16>, Map<String, Value>, Option<String>) {
        let mut form = Vec::with_capacity(3 + extra.len());
        form.push(("grant_type", grant));
        form.push(("client_id", cid));
        form.push(("resource", RESOURCE));
        form.extend_from_slice(extra);
        let url = format!("{}/api/accounts/oauth/token", self.auth_origin);
        self.http_json(&url, Some(&form), retry)
    }

    fn http_json(
        &self,
        url: &str,
        form: Option<&[(&str, &str)]>,
        retry: bool,
    ) -> (Option<u16>, Map<String, Value>, Option<String>) {
        let single = [Duration::ZERO];
        let delays: &[Duration] = if retry { &self.retry_delays } else { &single };
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(30))
            .build();

        for (idx, &delay) in delays.iter().enumerate() {
            let is_last = idx + 1 == delays.len();
            let mut status: Option<u16> = None;
            let mut raw = String::new();
            let mut body = Map::new();

            let response = match form {
                Some(pairs) => agent.post(url).send_form(pairs),
                None => agent.get(url).call(),
            };
            match response {
                Ok(resp) => {
                    status = Some(resp.status());
                    raw = resp.into_string().unwrap_or_default();
                }
                Err(ureq::Error::Status(code, resp)) => {
                    status = Some(code);
                    raw = resp.into_string().unwrap_or_default();
                }
                Err(ureq::Error::Transport(err)) => {
                    body.insert("error".to_string(), Value::String(err.to_string()));
                }
            }

            if let Some(parsed) = json_dict(&raw) {
                body = parsed;
            }

            let terminal_status = status.is_some_and(|s| s < 500 && s != 429);
            if terminal_status || is_last {
                let code = extract_error_code(&body);
                return (status, body, code);
            }
            if !delay.is_zero() {
                thread::sleep(delay);
            }
        }
        (None, Map::new(), None)
    }
}

struct AccountLock<'a> {
    file: File,
    _thread_guard: MutexGuard<'a, ()>,
}

impl Drop for AccountLock<'_> {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

struct CallbackServerGuard {
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for CallbackServerGuard {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn wait_for_callback(
    state: &(Mutex<Option<HashMap<String, String>>>, Condvar),
    timeout: Duration,
) -> Option<HashMap<String, String>> {
    let (lock, cvar) = state;
    let deadline = std::time::Instant::now() + timeout;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    while guard.is_none() {
        let now = std::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let (next, _) = cvar
            .wait_timeout(guard, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        guard = next;
    }
    guard.take()
}

fn token_urlsafe(nbytes: usize) -> String {
    let mut buf = vec![0u8; nbytes];
    OsRng.fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(&buf)
}

fn require(ok: bool, message: &str) -> Result<(), ChatGPTLoginError> {
    if ok {
        Ok(())
    } else {
        Err(ChatGPTLoginError(message.to_string()))
    }
}

fn lapsed(reason: &str) -> ChatGPTAuthError {
    let message = format!(
        "Your ChatGPT login has lapsed ({reason}). Run `{}`.",
        LOGIN_COMMAND.join(" ")
    );
    ChatGPTAuthError::LoginRequired {
        message,
        backend: "codex".to_string(),
        command: LOGIN_COMMAND.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn extract_error_code(body: &Map<String, Value>) -> Option<String> {
    match body.get("error") {
        Some(Value::Object(obj)) => obj.get("code").and_then(Value::as_str).map(str::to_string),
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn is_truthy_json(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}
