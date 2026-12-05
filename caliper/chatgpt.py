"""Caliper's Sign in with ChatGPT OAuth login for codex (docs/adr/0039)."""

from __future__ import annotations

import base64
import hashlib
import json
import secrets
import sys
import threading
import time
import uuid
from collections.abc import Callable, Generator
from contextlib import contextmanager, suppress
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib import error, parse, request

from caliper.config import config_home
from caliper.harness import base as hb

if sys.platform == "win32":
    import msvcrt
else:
    import fcntl

RESOURCE = "https://api.openai.com/v1"
PLAN_SCOPE = "chatgpt.tokens.use.direct"
LOGIN_COMMAND = ["caliper", "login", "chatgpt"]
_THREAD_LOCK = threading.Lock()


class ChatGPTLoginError(RuntimeError): ...


def chatgpt_account() -> ChatGPTAccount:
    return ChatGPTAccount(config_home())


def _require(ok: object, message: str) -> None:
    if not ok:
        raise ChatGPTLoginError(message)


@dataclass
class ChatGPTAccount:
    home: Path
    auth_origin: str = "https://auth.openai.com"
    callback_port: int = 1455
    clock: Callable[[], float] = time.time

    def __post_init__(self) -> None:
        self.home = Path(self.home)
        self.path = self.home / "chatgpt.json"

    def _token(self, grant: str, cid: str, retry: bool = False, **extra: str):
        form = {"grant_type": grant, "client_id": cid, "resource": RESOURCE, **extra}
        return _http_json(f"{self.auth_origin}/api/accounts/oauth/token", form, retry)

    @property
    def signed_in(self) -> bool:
        return self.path.is_file()

    def sign_in(self, open_browser: Callable[[str], object]) -> str:
        saved = hb.json_dict(self.path) or {}
        cid = saved.get("client_id")
        state, nonce, verifier = (secrets.token_urlsafe(n) for n in (32, 32, 64))
        digest = hashlib.sha256(verifier.encode()).digest()
        challenge = base64.urlsafe_b64encode(digest).rstrip(b"=").decode()
        host_path = self.home / "host-id"
        if not host_path.is_file():
            hb.write_private(host_path, f"urn:uuid:{uuid.uuid4()}\n")

        reply, done = dict[str, str](), threading.Event()

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None: ...

            def do_GET(self) -> None:
                url = parse.urlparse(self.path)
                ok = url.path == "/auth/callback" and not done.is_set()
                self.send_response(200 if ok else 404)
                self.end_headers()
                if ok:
                    qs = parse.parse_qs(url.query)
                    reply.update((k, v[0]) for k, v in qs.items())
                    self.wfile.write(b"Signed in to caliper. You can close this tab.\n")
                    done.set()

        try:
            srv = HTTPServer(("127.0.0.1", self.callback_port), Handler)
        except OSError:
            srv = HTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=srv.serve_forever, args=(0.05,), daemon=True).start()
        try:
            redirect_uri = f"http://127.0.0.1:{srv.server_port}/auth/callback"
            params = {
                "client_id": cid or "dynamic_agent_client",
                "ext_agent_host_id": host_path.read_text("utf-8").strip(),
                "response_type": "code",
                "redirect_uri": redirect_uri,
                "scope": f"openid profile email offline_access resource.invoke {PLAN_SCOPE}",
                "resource": RESOURCE,
                "state": state,
                "nonce": nonce,
                "code_challenge_method": "S256",
                "code_challenge": challenge,
            }
            hint_k = "login_hint" if cid else "agent_name_hint"
            params[hint_k] = saved.get("email", "") if cid else "Caliper"
            query = parse.urlencode(params)
            open_browser(f"{self.auth_origin}/api/accounts/authorize?{query}")
            _require(done.wait(300), "No sign-in arrived within 5 minutes.")
        finally:
            srv.shutdown()
            srv.server_close()

        _require(reply.get("state") == state, "Sign-in state mismatch.")
        _require("error" not in reply, f"Sign-in failed ({reply.get('error')}).")
        issued = reply.get("client_id")
        _require(not (cid and issued and issued != cid), "Wrong caliper registration.")
        if not (cid := cid or issued):
            raise ChatGPTLoginError("ChatGPT did not finish registering caliper.")

        status, tokens, code = self._token(
            "authorization_code",
            cid,
            code=reply.get("code", ""),
            code_verifier=verifier,
            redirect_uri=redirect_uri,
        )
        _require(status == 200, f"Sign-in refused ({code or status}).")

        claims = self._identity(tokens.get("id_token"), cid, nonce)
        sub, email, iss = claims["sub"], claims.get("email"), claims["iss"]
        _require(
            saved.get("subject") in (None, sub),
            "Different ChatGPT account; run `caliper logout chatgpt` first.",
        )
        scope = tokens.get("scope", "").split()
        _require(PLAN_SCOPE in scope, "Plan usage not allowed; re-login to allow.")
        base = {"client_id": cid, "issuer": iss, "subject": sub, "email": email}
        with self._locked():
            self._save_tokens(base, tokens)
        return email or sub

    def _identity(self, id_token: str | None, client_id: str, nonce: str) -> dict:
        claims = None
        with suppress(IndexError, ValueError):
            part = id_token.split(".")[1] if isinstance(id_token, str) else ""
            claims = hb.json_dict(base64.urlsafe_b64decode(part + "====").decode())
        if claims is None:
            raise ChatGPTLoginError("ChatGPT returned no usable ID token.")
        aud, exp = claims.get("aud"), claims.get("exp")
        ok = (
            (claims.get("iss"), claims.get("nonce")) == (self.auth_origin, nonce)
            and client_id in (aud if isinstance(aud, list) else [aud])
            and isinstance(exp, (int, float))
            and exp >= self.clock()
            and claims.get("sub")
        )
        _require(ok, "ChatGPT returned an ID token for another sign-in.")
        return claims

    def access_token(self, *, lasting: int) -> str:
        with self._locked():
            rec = json.loads(self.path.read_text("utf-8"))
            if rec.get("lapsed"):
                raise _lapsed(rec["lapsed"])
            if PLAN_SCOPE not in rec.get("scope", "").split():
                raise _lapsed("it may not use your ChatGPT plan")
            left = rec["expires_at"] - self.clock()
            if left < lasting and left < 0.9 * rec.get("lifetime", 0):
                rtok = rec["refresh_token"]
                status, body, code = self._token(
                    "refresh_token", rec["client_id"], True, refresh_token=rtok
                )
                if status is None or status >= 500 or status == 429:
                    err = status or code or "no reply"
                    raise hb.HarnessConfigurationError(f"Refresh failed ({err}).")
                if code == "invalid_client":
                    msg = "Invalid client; run `caliper logout chatgpt`, then login."
                    raise hb.HarnessConfigurationError(msg)
                if status != 200 or not body.get("access_token"):
                    reason = code or f"HTTP {status}"
                    hb.write_private(self.path, json.dumps(rec | {"lapsed": reason}))
                    raise _lapsed(reason)
                rec = self._save_tokens(rec, body)
            return rec["access_token"]

    @contextmanager
    def _locked(self) -> Generator[None, None, None]:
        self.home.mkdir(parents=True, exist_ok=True)
        with _THREAD_LOCK, (self.home / "chatgpt.lock").open("a+b") as fh:
            if sys.platform == "win32":
                fh.seek(0)
                while True:
                    with suppress(OSError):
                        msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
                        break
                    time.sleep(0.05)
                try:
                    yield
                finally:
                    fh.seek(0)
                    msvcrt.locking(fh.fileno(), msvcrt.LK_UNLCK, 1)
                return
            fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
            try:
                yield
            finally:
                fcntl.flock(fh.fileno(), fcntl.LOCK_UN)

    def sign_out(self) -> bool:
        with self._locked():
            rec = json.loads(self.path.read_text("utf-8"))
            disc_url = f"{self.auth_origin}/.well-known/openid-configuration"
            status, disc, _ = _http_json(disc_url, retry=True)
            ep = disc.get("revocation_endpoint") if status == 200 else None
            cid, tok = rec["client_id"], rec["refresh_token"]
            form = {"token": tok, "token_type_hint": "refresh_token", "client_id": cid}
            revoked = (
                isinstance(ep, str)
                and ep.startswith(("http://", "https://"))
                and _http_json(ep, form, retry=True)[0] == 200
            )
            self.path.unlink()
        return revoked

    def _save_tokens(self, rec: dict, tok: dict) -> dict:
        now, life = self.clock(), float(tok.get("expires_in", 3600))
        keys = ("access_token", "id_token", "refresh_token", "token_type", "scope")
        rec = {"token_type": "Bearer", "scope": "", "refresh_token": None} | rec
        rec |= {k: tok[k] for k in keys if tok.get(k)}
        rec |= {"expires_at": now + life, "lifetime": life, "saved_at": now}
        hb.write_private(self.path, json.dumps(rec, indent=2) + "\n")
        return rec


def _lapsed(reason: str) -> hb.LoginRequired:
    msg = f"Your ChatGPT login has lapsed ({reason}). Run `{' '.join(LOGIN_COMMAND)}`."
    return hb.LoginRequired(msg, backend="codex", command=LOGIN_COMMAND)


def _http_json(url: str, form: dict[str, str] | None = None, retry: bool = False):
    data = parse.urlencode(form).encode() if form else None
    for delay in (1, 3, 0) if retry else (0,):
        status: int | None = None
        raw, body = b"", {}
        try:
            with request.urlopen(request.Request(url, data), timeout=30) as reply:
                status, raw = reply.status, reply.read()
        except error.HTTPError as exc:
            status, raw = exc.code, exc.read()
        except (OSError, ValueError) as exc:
            body = {"error": str(exc)}
        body = hb.json_dict(raw.decode(errors="replace")) or body
        if (status is not None and status < 500 and status != 429) or not delay:
            err = body.get("error")
            code = err.get("code") if isinstance(err, dict) else err
            return status, body, code if isinstance(code, str) else None
        time.sleep(delay)
    return None, {}, None
