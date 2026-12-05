"""Caliper's Sign in with ChatGPT OAuth login for codex (docs/adr/0039)."""

from __future__ import annotations

import base64
import hashlib
import json
import os
import secrets
import sys
import threading
import time
import uuid
from collections.abc import Callable, Generator
from contextlib import contextmanager, suppress
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib import error, parse, request

from caliper.config import config_home
from caliper.harness.base import HarnessConfigurationError, LoginRequired

AUTH_ORIGIN = "https://auth.openai.com"
RESOURCE = "https://api.openai.com/v1"
PLAN_SCOPE = "chatgpt.tokens.use.direct"
LOGIN_COMMAND = ["caliper", "login", "chatgpt"]
_CALLBACK_PATH = "/auth/callback"
_THREAD_LOCK = threading.Lock()


class ChatGPTLoginError(RuntimeError):
    """Signing in or out did not complete."""


def chatgpt_account() -> ChatGPTAccount:
    return ChatGPTAccount(config_home())


class ChatGPTAccount:
    """One ChatGPT login stored as ``chatgpt.json`` beside ``host-id`` under ``home``."""

    def __init__(
        self,
        home: Path,
        *,
        auth_origin: str = AUTH_ORIGIN,
        callback_port: int = 1455,
        clock: Callable[[], float] = time.time,
    ) -> None:
        self._home, self._clock = Path(home), clock
        self._origin, self._callback_port = auth_origin, callback_port
        self._token_url = f"{auth_origin}/api/accounts/oauth/token"
        self.path = self._home / "chatgpt.json"

    @property
    def signed_in(self) -> bool:
        return self.path.is_file()

    def sign_in(self, open_browser: Callable[[str], object]) -> str:
        """Run browser PKCE sign-in, store tokens, and return email or subject."""
        saved = self._load() if self.signed_in else {}
        client_id = saved.get("client_id")
        state, nonce = secrets.token_urlsafe(32), secrets.token_urlsafe(32)
        verifier = secrets.token_urlsafe(64)
        digest = hashlib.sha256(verifier.encode()).digest()
        challenge = base64.urlsafe_b64encode(digest).rstrip(b"=").decode()
        with _callback(self._callback_port) as (redirect_uri, done, reply):
            params = {
                "client_id": client_id or "dynamic_agent_client",
                "ext_agent_host_id": self._host_id(),
                "response_type": "code",
                "redirect_uri": redirect_uri,
                "scope": f"openid profile email offline_access resource.invoke {PLAN_SCOPE}",
                "resource": RESOURCE,
                "state": state,
                "nonce": nonce,
                "code_challenge_method": "S256",
                "code_challenge": challenge,
                "login_hint" if client_id else "agent_name_hint": (
                    saved.get("email", "") if client_id else "Caliper"
                ),
            }
            open_browser(
                f"{self._origin}/api/accounts/authorize?{parse.urlencode(params)}"
            )
            if not done.wait(300):
                raise ChatGPTLoginError("No sign-in arrived within 5 minutes.")

        if reply.get("state") != state:
            raise ChatGPTLoginError("The sign-in reply did not match this sign-in.")
        if "error" in reply:
            raise ChatGPTLoginError(f"ChatGPT did not sign you in ({reply['error']}).")
        issued = reply.get("client_id")
        if client_id and issued and issued != client_id:
            raise ChatGPTLoginError(
                "ChatGPT answered for another caliper registration."
            )
        if not (client_id := client_id or issued):
            raise ChatGPTLoginError("ChatGPT did not finish registering caliper.")

        form = {
            "grant_type": "authorization_code",
            "client_id": client_id,
            "code": reply.get("code", ""),
            "code_verifier": verifier,
            "redirect_uri": redirect_uri,
            "resource": RESOURCE,
        }
        try:
            status, tokens = _http_json(self._token_url, form)
        except OSError as exc:
            raise ChatGPTLoginError(f"Could not reach {self._origin}: {exc}") from exc
        if status != 200:
            raise ChatGPTLoginError(
                f"ChatGPT refused sign-in ({_error_code(tokens) or status})."
            )

        identity = self._identity(tokens.get("id_token"), client_id, nonce)
        if saved.get("subject") not in (None, identity["sub"]):
            raise ChatGPTLoginError(
                "Different ChatGPT account; run `caliper logout chatgpt` first."
            )
        if PLAN_SCOPE not in tokens.get("scope", "").split():
            raise ChatGPTLoginError(
                "Plan usage not allowed; run `caliper login chatgpt` and allow it."
            )
        base = {
            "client_id": client_id,
            "issuer": identity["iss"],
            "subject": identity["sub"],
            "email": identity.get("email"),
        }
        with self._locked():
            self._save(_with_tokens(base, tokens, self._clock()))
        return identity.get("email") or identity["sub"]

    def _identity(self, id_token: str | None, client_id: str, nonce: str) -> dict:
        """Validate ID token claims over TLS (OIDC Core 3.1.3.7)."""
        try:
            part = id_token.split(".")[1] if isinstance(id_token, str) else ""
            claims = json.loads(base64.urlsafe_b64decode(part + "===="))
        except (IndexError, ValueError) as exc:
            raise ChatGPTLoginError("ChatGPT returned no usable ID token.") from exc
        if not isinstance(claims, dict):
            raise ChatGPTLoginError("ChatGPT returned no usable ID token.")
        aud, exp = claims.get("aud"), claims.get("exp")
        if (
            claims.get("iss") != self._origin
            or client_id not in (aud if isinstance(aud, list) else [aud])
            or claims.get("nonce") != nonce
            or not isinstance(exp, (int, float))
            or exp < self._clock()
            or not claims.get("sub")
        ):
            raise ChatGPTLoginError("ChatGPT returned an ID token for another sign-in.")
        return claims

    def access_token(self, *, lasting: int) -> str:
        """Return an access token valid for at least ``lasting`` more seconds."""
        with self._locked():
            rec = self._load()
            if rec.get("lapsed"):
                raise _lapsed(rec["lapsed"])
            if PLAN_SCOPE not in rec.get("scope", "").split():
                raise _lapsed("it may not use your ChatGPT plan")
            left = rec["expires_at"] - self._clock()
            if left < lasting and left < 0.9 * rec.get("lifetime", 0):
                rec = self._refresh(rec)
            return rec["access_token"]

    @contextmanager
    def _locked(self) -> Generator[None, None, None]:
        self._home.mkdir(parents=True, exist_ok=True)
        with _THREAD_LOCK, (self._home / "chatgpt.lock").open("a+b") as fh:
            if sys.platform == "win32":
                import msvcrt

                fh.seek(0)
                while True:
                    try:
                        msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
                        break
                    except OSError:
                        time.sleep(0.05)
                try:
                    yield
                finally:
                    fh.seek(0)
                    msvcrt.locking(fh.fileno(), msvcrt.LK_UNLCK, 1)
                return
            import fcntl

            fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
            try:
                yield
            finally:
                fcntl.flock(fh.fileno(), fcntl.LOCK_UN)

    def _refresh(self, rec: dict) -> dict:
        form = {
            "grant_type": "refresh_token",
            "client_id": rec["client_id"],
            "refresh_token": rec["refresh_token"],
            "resource": RESOURCE,
        }
        status, body = _http_json(self._token_url, form, retry=True, retry_429=True)
        code = _error_code(body)
        if status is None or status >= 500 or status == 429:
            err = status or code or "no reply"
            raise HarnessConfigurationError(
                f"Could not refresh ChatGPT login ({self._origin}: {err})."
            )
        if code == "invalid_client":
            raise HarnessConfigurationError(
                "ChatGPT registration invalid (invalid_client). "
                "Run `caliper logout chatgpt`, then `caliper login chatgpt`."
            )
        if status != 200 or not body.get("access_token"):
            reason = code or f"HTTP {status}"
            self._save({**rec, "lapsed": reason})
            raise _lapsed(reason)
        rec = _with_tokens(rec, body, self._clock())
        self._save(rec)
        return rec

    def sign_out(self) -> bool:
        """Revoke the refresh token at OpenAI and delete local credentials."""
        with self._locked():
            rec = self._load()
            status, discovery = _http_json(
                f"{self._origin}/.well-known/openid-configuration", retry=True
            )
            endpoint = discovery.get("revocation_endpoint") if status == 200 else None
            form = {
                "token": rec["refresh_token"],
                "token_type_hint": "refresh_token",
                "client_id": rec["client_id"],
            }
            revoked = (
                isinstance(endpoint, str)
                and _http_json(endpoint, form, retry=True)[0] == 200
            )
            self.path.unlink()
        return revoked

    def _host_id(self) -> str:
        path = self._home / "host-id"
        if not path.is_file():
            _write_private(path, f"urn:uuid:{uuid.uuid4()}\n")
        return path.read_text(encoding="utf-8").strip()

    def _load(self) -> dict:
        return json.loads(self.path.read_text(encoding="utf-8"))

    def _save(self, rec: dict) -> None:
        _write_private(self.path, json.dumps(rec, indent=2) + "\n")


def _lapsed(reason: str) -> LoginRequired:
    msg = f"Your ChatGPT login has lapsed ({reason}). Run `{' '.join(LOGIN_COMMAND)}`."
    return LoginRequired(msg, backend="codex", command=LOGIN_COMMAND)


def _with_tokens(rec: dict, tok: dict, now: float) -> dict:
    life = float(tok.get("expires_in", 3600))
    return {
        **rec,
        **{k: tok[k] for k in ("access_token", "id_token") if tok.get(k)},
        "refresh_token": tok.get("refresh_token", rec.get("refresh_token")),
        "token_type": tok.get("token_type", "Bearer"),
        "scope": tok.get("scope", rec.get("scope", "")),
        "expires_at": now + life,
        "lifetime": life,
        "saved_at": now,
    }


def _http_json(
    url: str,
    form: dict[str, str] | None = None,
    *,
    retry: bool = False,
    retry_429: bool = False,
) -> tuple[int | None, dict]:
    data = parse.urlencode(form).encode() if form is not None else None
    hdrs = {"Content-Type": "application/x-www-form-urlencoded"} if form else {}
    req = request.Request(url, data=data, headers=hdrs)
    status: int | None = None
    body: dict = {}
    for delay in (1, 3, None) if retry else (None,):
        raw: bytes | None = None
        try:
            with request.urlopen(req, timeout=30) as reply:
                status, raw = reply.status, reply.read()
        except error.HTTPError as exc:
            status, raw = exc.code, exc.read()
        except OSError as exc:
            if not retry:
                raise
            status, body = None, {"error": str(exc)}
        if raw is not None:
            body = {}
            with suppress(ValueError):
                if isinstance(parsed := json.loads(raw) if raw else {}, dict):
                    body = parsed
        if status is not None and status < 500 and not (retry_429 and status == 429):
            break
        if delay is not None:
            time.sleep(delay)
    return status, body


def _error_code(body: dict) -> str | None:
    err = body.get("error")
    if isinstance(err, dict):
        err = err.get("code")
    return err if isinstance(err, str) else None


def _write_private(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.{threading.get_ident()}")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(text)
    tmp.replace(path)


@contextmanager
def _callback(
    port: int,
) -> Generator[tuple[str, threading.Event, dict[str, str]], None, None]:
    reply: dict[str, str] = {}
    done = threading.Event()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            pass

        def do_GET(self) -> None:
            url = parse.urlparse(self.path)
            ok = url.path == _CALLBACK_PATH and not done.is_set()
            page = b"Signed in to caliper. You can close this tab.\n"
            self.send_response(200 if ok else 404)
            if ok:
                reply.update({k: v[0] for k, v in parse.parse_qs(url.query).items()})
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(page)))
            self.end_headers()
            if ok:
                self.wfile.write(page)
                done.set()

    try:
        srv = HTTPServer(("127.0.0.1", port), Handler)
    except OSError:
        srv = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(
        target=srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True
    ).start()
    try:
        yield f"http://127.0.0.1:{srv.server_port}{_CALLBACK_PATH}", done, reply
    finally:
        srv.shutdown()
        srv.server_close()
