#!/usr/bin/env python3
"""Verify jm-daemon OAuth2/OIDC login (night slice 21).

A local mock OAuth provider (discovery + authorize + token +
userinfo, PKCE S256 checked server-side) stands in for a real
IdP; the daemon is configured with it as the `custom` provider
via the Console API. Proves:
  - unconfigured provider: no entry in auth/config, start page
    says unconfigured
  - Console save: client_secret stored daemon-side, never echoed
  - full flow authorize -> callback -> new user + session cookie
  - known identity logs into the same account
  - state tampering and state replay both rejected
  - same-email merge only when provider AND local email verified;
    unverified-provider and unverified-local branches rejected
    with explanation, no session issued
  - disabled provider disappears from auth/config
Then headless Chromium: bitable login gate shows the OAuth
button (configured), clicking it completes the mock flow and
lands logged-in; Console users tab shows the OAuth config cards.
Screenshots: docs/screenshots/61-bitable-oauth-gate.png,
62-console-oauth.png.

Real GitHub/Google are NOT exercised (no real client
credentials); presets only get config-shape checks.
Run after `cargo build -p jm-daemon` and building apps/bitable.
"""
import base64
import glob
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = 18797
MOCK_PORT = 18798
CDP_PORT = 19229
ORIGIN = f"http://127.0.0.1:{PORT}"
MOCK = f"http://127.0.0.1:{MOCK_PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-oauth-data-")

# Mock provider state: identity the next authorize grants.
IDENTITY = {"sub": "mock-1", "email": "carol@example.com", "email_verified": True}
CODES = {}  # code -> (challenge, identity snapshot)


class MockProvider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def _json(self, obj, status=200):
        body = json.dumps(obj).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        q = dict(urllib.parse.parse_qsl(u.query))
        if u.path == "/.well-known/openid-configuration":
            self._json({
                "issuer": MOCK,
                "authorization_endpoint": f"{MOCK}/authorize",
                "token_endpoint": f"{MOCK}/token",
                "userinfo_endpoint": f"{MOCK}/userinfo",
            })
        elif u.path == "/authorize":
            assert q.get("response_type") == "code", q
            assert q.get("code_challenge_method") == "S256", q
            assert q.get("code_challenge"), "PKCE challenge missing"
            assert q.get("state"), "state missing"
            assert q.get("nonce"), "nonce missing"
            code = f"code-{len(CODES) + 1}-{int(time.time() * 1000)}"
            CODES[code] = (q["code_challenge"], dict(IDENTITY))
            loc = q["redirect_uri"] + "?" + urllib.parse.urlencode(
                {"code": code, "state": q["state"]})
            self.send_response(302)
            self.send_header("Location", loc)
            self.end_headers()
        elif u.path == "/userinfo":
            token = self.headers.get("Authorization", "")
            assert token.startswith("Bearer mock-access-"), token
            code = token.removeprefix("Bearer mock-access-")
            self._json(CODES[code][1])
        else:
            self._json({"error": "not found"}, 404)

    def do_POST(self):
        u = urllib.parse.urlparse(self.path)
        length = int(self.headers.get("Content-Length", 0))
        form = dict(urllib.parse.parse_qsl(self.rfile.read(length).decode()))
        if u.path != "/token":
            self._json({"error": "not found"}, 404)
            return
        assert form.get("grant_type") == "authorization_code", form
        assert form.get("client_id") == "mock-client", form
        assert form.get("client_secret") == "mock-secret-123", "secret not sent"
        challenge, _ = CODES[form["code"]]
        digest = hashlib.sha256(form["code_verifier"].encode()).digest()
        computed = base64.urlsafe_b64encode(digest).rstrip(b"=").decode()
        assert computed == challenge, "PKCE verifier mismatch"
        self._json({"access_token": f"mock-access-{form['code']}",
                    "token_type": "Bearer", "expires_in": 3600})


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def http(method, url, body=None, headers=None):
    if url.startswith("/"):
        url = ORIGIN + url
    req = urllib.request.Request(
        url, method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Content-Type": "application/json", **(headers or {})},
    )
    try:
        with OPENER.open(req, timeout=15) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def jbody(raw):
    return json.loads(raw) if raw else {}


def header_of(headers, name):
    for k, v in headers.items():
        if k.lower() == name.lower():
            return v
    raise KeyError(name)


def set_cookie(headers):
    for k, v in headers.items():
        if k.lower() == "set-cookie":
            return v
    return ""


def master_token():
    with open(os.path.join(DATA_DIR, "master-token")) as f:
        return f.read().strip()


def app_token(app):
    status, _, body = http("GET", f"/apps/{app}/")
    assert status == 200, (app, status)
    m = re.search(rb'__JM_APP__=\{[^}]*token:"([^"]+)"', body)
    assert m, f"no injected token for {app}"
    return m.group(1).decode()


def oauth_flow(return_to="/apps/bitable/"):
    """start -> mock authorize -> callback; returns callback
    (status, headers, body)."""
    status, headers, _ = http(
        "GET", "/api/projects/bitable/auth/oauth/custom/start?return_to="
        + urllib.parse.quote(return_to))
    assert status == 302, ("start", status)
    state_cookie = set_cookie(headers).split(";")[0]
    assert state_cookie.startswith("jm_oauth_state="), state_cookie
    authorize_url = header_of(headers, "Location")
    assert authorize_url.startswith(f"{MOCK}/authorize?"), authorize_url
    status, headers, _ = http("GET", authorize_url)
    assert status == 302, ("authorize", status)
    callback_url = header_of(headers, "Location")
    status, headers, body = http("GET", callback_url,
                                 headers={"Cookie": state_cookie})
    return status, headers, body, callback_url, state_cookie


class Cdp:
    def __init__(self, ws_url):
        self.sock = ws_connect(ws_url)
        self.next_id = 0

    def call(self, method, **params):
        self.next_id += 1
        mid = self.next_id
        ws_send(self.sock, json.dumps({"id": mid, "method": method, "params": params}))
        while True:
            msg = json.loads(ws_recv(self.sock))
            if msg.get("id") == mid:
                if "error" in msg:
                    raise RuntimeError(f"{method}: {msg['error']}")
                return msg.get("result", {})

    def eval(self, expr):
        result = self.call("Runtime.evaluate", expression=expr,
                           returnByValue=True, awaitPromise=True)
        if "exceptionDetails" in result:
            raise RuntimeError(f"eval failed: {expr[:120]}")
        return result.get("result", {}).get("value")

    def wait_for(self, expr, desc, timeout=25):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            try:
                if self.eval(f"!!({expr})"):
                    print(f"ok: {desc}")
                    return
            except Exception as e:
                # Navigation destroys the JS context / document.body
                # is briefly null mid-redirect: not-yet, not failure.
                # The condition must still hold before the timeout.
                last = e
            time.sleep(0.4)
        raise AssertionError(
            f"FAIL: timeout waiting for {desc} (last eval error: {last})")

    def screenshot(self, path):
        self.call("Page.enable")
        shot = self.call("Page.captureScreenshot", format="png")
        with open(path, "wb") as f:
            f.write(base64.b64decode(shot["data"]))
        print(f"ok: screenshot {path}")


def find_chromium():
    for pattern in (
        "~/.cache/ms-playwright/chromium-*/chrome-linux64/chrome",
        "~/.cache/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-linux64/chrome-headless-shell",
    ):
        hits = sorted(glob.glob(os.path.expanduser(pattern)))
        if hits:
            return hits[-1]
    for name in ("chromium", "chromium-browser", "google-chrome"):
        path = shutil.which(name)
        if path:
            return path
    raise RuntimeError("no chromium found")


def main():
    mock = ThreadingHTTPServer(("127.0.0.1", MOCK_PORT), MockProvider)
    threading.Thread(target=mock.serve_forever, daemon=True).start()
    daemon = subprocess.Popen(
        [os.path.join(ROOT, "target/debug/jm-daemon"),
         "--addr", f"127.0.0.1:{PORT}", "--data-dir", DATA_DIR,
         "--apps-dir", os.path.join(ROOT, "apps"),
         "--single-domain", "--public-url", ORIGIN],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    chrome = None
    try:
        for _ in range(50):
            try:
                if http("GET", "/health")[0] == 200:
                    break
            except Exception:
                pass
            time.sleep(0.2)
        else:
            raise RuntimeError("daemon did not come up")

        bh = {"Authorization": f"Bearer {app_token('bitable')}"}
        auth = "/api/projects/bitable/auth"

        # --- unconfigured: no entry point -------------------------
        status, _, body = http("GET", f"{auth}/config", headers=bh)
        check(jbody(body)["oauth_providers"] == [],
              "unconfigured: auth/config lists no OAuth providers")
        status, _, body = http("GET", f"{auth}/oauth/custom/start")
        check(status == 400 and "未配置" in body.decode(),
              "unconfigured: start page says not configured")

        # --- console login + configure custom provider ------------
        status, headers, body = http("POST", "/console/login",
                                     {"token": master_token()})
        console_cookie = set_cookie(headers).split(";")[0]
        ch = {"Cookie": console_cookie, "X-CSRF-Token": jbody(body)["csrf"]}
        status, _, body = http(
            "PUT", "/api/console/projects/bitable/oauth-providers/custom",
            {"display_name": "Mock", "issuer": MOCK,
             "client_id": "mock-client", "client_secret": "mock-secret-123",
             "enabled": True}, ch)
        check(status == 200 and jbody(body)["provider"]["configured"] is True,
              "console saves custom provider (issuer discovery)")
        check(b"mock-secret-123" not in body, "secret not echoed on save")
        status, _, body = http(
            "GET", "/api/console/projects/bitable/oauth-providers",
            headers={"Cookie": console_cookie})
        check(b"mock-secret-123" not in body
              and jbody(body)["providers"][2]["has_client_secret"] is True,
              "console list: has_client_secret only, no secret value")
        # GitHub/Google presets: config shape only (no real flow).
        for preset in ("github", "google"):
            status, _, body = http(
                "PUT", f"/api/console/projects/bitable/oauth-providers/{preset}",
                {"client_id": "preset-id", "client_secret": "preset-secret",
                 "enabled": False}, ch)
            p = jbody(body)["provider"]
            check(status == 200 and p["callback_path"].endswith(
                f"/auth/oauth/{preset}/callback") and not p["configured"],
                f"{preset} preset saved disabled, callback path correct")
        status, _, body = http("GET", f"{auth}/config", headers=bh)
        providers = jbody(body)["oauth_providers"]
        check(len(providers) == 1 and providers[0]["id"] == "custom"
              and providers[0]["label"] == "Mock",
              "auth/config lists only the enabled configured provider")

        # --- full flow: new user ----------------------------------
        status, headers, body, callback_url, state_cookie = oauth_flow()
        check(status == 302 and header_of(headers, "Location") == "/apps/bitable/",
              "callback redirects to return_to")
        session_cookie = set_cookie(headers).split(";")[0]
        check(session_cookie.startswith("jm_user_bitable="),
              "callback sets per-project session cookie")
        status, _, body = http("GET", f"{auth}/me",
                               headers={**bh, "Cookie": session_cookie})
        carol = jbody(body)["user"]
        check(carol["email"] == "carol@example.com" and carol["role"] == "admin"
              and carol["email_verified"] is True,
              "OAuth creates first user as verified admin")

        # --- known identity: same account --------------------------
        status, headers, _, _, _ = oauth_flow()
        session2 = set_cookie(headers).split(";")[0]
        status, _, body = http("GET", f"{auth}/me",
                               headers={**bh, "Cookie": session2})
        check(jbody(body)["user"]["id"] == carol["id"],
              "known identity logs into the same account")

        # --- state tamper + replay ---------------------------------
        status, headers, _ = http(
            "GET", "/api/projects/bitable/auth/oauth/custom/start")
        cookie = set_cookie(headers).split(";")[0]
        status, headers, _ = http("GET", header_of(headers, "Location"))
        cb = header_of(headers, "Location")
        tampered = re.sub(r"state=[^&]+", "state=jm_oauth_forged", cb)
        status, _, body = http("GET", tampered, headers={"Cookie": cookie})
        check(status == 400 and "state" in body.decode(),
              "tampered state rejected")
        # The genuine callback still works once (flow not consumed
        # by the tampered attempt), then replay is rejected.
        status, _, _, _, _ = (0, None, None, None, None)
        status, headers, _ = http("GET", cb, headers={"Cookie": cookie})
        check(status == 302, "genuine callback succeeds after tamper attempt")
        status, _, body = http("GET", cb, headers={"Cookie": cookie})
        check(status == 400, "replayed state/callback rejected")

        # --- merge: both emails verified ---------------------------
        status, _, body = http("POST", f"{auth}/register",
                               {"email": "dave@example.com",
                                "password": "dave-pass-123"}, bh)
        dave = jbody(body)["user"]
        check(dave["email_verified"] is False, "dave starts unverified")
        status, _, _ = http(
            "PATCH", f"/api/console/projects/bitable/users/{dave['id']}",
            {"email_verified": True}, ch)
        check(status == 200, "console manually verifies dave")
        IDENTITY.update(sub="mock-dave", email="dave@example.com",
                        email_verified=True)
        status, headers, _, _, _ = oauth_flow()
        check(status == 302, "verified+verified same email merges")
        merged_cookie = set_cookie(headers).split(";")[0]
        status, _, body = http("GET", f"{auth}/me",
                               headers={**bh, "Cookie": merged_cookie})
        check(jbody(body)["user"]["id"] == dave["id"],
              "merge lands in the existing account")
        status, _, _ = http("POST", f"{auth}/login",
                            {"email": "dave@example.com",
                             "password": "dave-pass-123"}, bh)
        check(status == 200, "password login still works after merge")

        # --- no merge: provider email unverified -------------------
        http("POST", f"{auth}/register",
             {"email": "erin@example.com", "password": "erin-pass-123"}, bh)
        IDENTITY.update(sub="mock-erin", email="erin@example.com",
                        email_verified=False)
        status, headers, body, _, _ = oauth_flow()
        check(status == 400 and "未自动合并" in body.decode()
              and "jm_user_bitable=" not in set_cookie(headers),
              "unverified provider email: merge refused, no session")

        # --- no merge: local email unverified ----------------------
        http("POST", f"{auth}/register",
             {"email": "frank@example.com", "password": "frank-pass-123"}, bh)
        IDENTITY.update(sub="mock-frank", email="frank@example.com",
                        email_verified=True)
        status, headers, body, _, _ = oauth_flow()
        check(status == 400 and "本地账号邮箱尚未验证" in body.decode(),
              "unverified local email: merge refused with explanation")

        # --- new user via OAuth (member) ----------------------------
        IDENTITY.update(sub="mock-gina", email="gina@example.com",
                        email_verified=True)
        status, headers, _, _, _ = oauth_flow()
        gina_cookie = set_cookie(headers).split(";")[0]
        status, _, body = http("GET", f"{auth}/me",
                               headers={**bh, "Cookie": gina_cookie})
        check(jbody(body)["user"]["role"] == "member",
              "later OAuth user is member")

        # --- browser: login gate button + click-through -------------
        http("PUT", "/api/console/projects/bitable/auth-settings",
             {"require_auth": True}, ch)
        IDENTITY.update(sub="mock-1", email="carol@example.com",
                        email_verified=True)
        chrome = subprocess.Popen(
            [find_chromium(), "--headless=new", "--disable-gpu",
             "--no-sandbox", f"--remote-debugging-port={CDP_PORT}",
             "--window-size=1280,900",
             f"--user-data-dir={tempfile.mkdtemp(prefix='jm-oauth-chrome-')}",
             "about:blank"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        ws_url = None
        for _ in range(50):
            try:
                with urllib.request.urlopen(
                        f"http://127.0.0.1:{CDP_PORT}/json/list", timeout=5) as r:
                    targets = json.loads(r.read())
                ws_url = next(t["webSocketDebuggerUrl"] for t in targets
                              if t["type"] == "page")
                break
            except Exception:
                time.sleep(0.2)
        cdp = Cdp(ws_url)
        cdp.call("Page.enable")
        cdp.call("Page.navigate", url=f"{ORIGIN}/apps/bitable/")
        cdp.wait_for(
            "document.querySelector('#jm-login-oauth button[data-oauth=\"custom\"]')",
            "bitable login gate shows OAuth button")
        check("使用 Mock 登录" in cdp.eval(
            "document.querySelector('#jm-login-oauth').textContent"),
            "OAuth button labeled with provider display name")
        cdp.screenshot(os.path.join(
            ROOT, "docs/screenshots/61-bitable-oauth-gate.png"))
        cdp.eval("document.querySelector('#jm-login-oauth button').click()")
        cdp.wait_for(
            "!document.querySelector('#jm-login-overlay') && "
            "document.body.textContent.length > 50",
            "OAuth click-through lands logged in (gate gone)", timeout=30)
        # Console users tab OAuth cards.
        cdp.eval(f"fetch('/console/login', {{method:'POST',"
                 f"headers:{{'Content-Type':'application/json'}},"
                 f"body: JSON.stringify({{token: {json.dumps(master_token())}}})}})"
                 f".then(r=>r.json()).then(d=>{{localStorage.setItem('jm-csrf', d.csrf);}})")
        time.sleep(1)
        cdp.call("Page.navigate", url=f"{ORIGIN}/console")
        cdp.wait_for("document.querySelector('[data-tab=\"users\"]')",
                     "console loads")
        cdp.eval("document.querySelector('[data-tab=\"users\"]').click()")
        cdp.wait_for(
            "document.querySelector('#oauth-body') && "
            "document.querySelector('#oauth-body').textContent.includes('OAuth 登录')",
            "console users tab shows OAuth config section")
        check(cdp.eval(
            "document.querySelector('#oauth-custom-client-id').value") == "mock-client",
            "console shows saved client_id")
        check(cdp.eval(
            "document.querySelector('#oauth-custom-secret').value") == "",
            "console secret field empty (never echoed)")
        cdp.eval("document.querySelector('#oauth-body').scrollIntoView()")
        time.sleep(0.6)
        cdp.screenshot(os.path.join(
            ROOT, "docs/screenshots/62-console-oauth.png"))

        # --- disable: entry disappears ------------------------------
        status, _, _ = http(
            "PUT", "/api/console/projects/bitable/oauth-providers/custom",
            {"display_name": "Mock", "issuer": MOCK,
             "client_id": "mock-client", "client_secret": "",
             "enabled": False}, ch)
        check(status == 200, "console disables provider (empty secret kept)")
        status, _, body = http("GET", f"{auth}/config", headers=bh)
        check(jbody(body)["oauth_providers"] == [],
              "disabled provider: no entry in auth/config")
        status, _, body = http("GET", f"{auth}/oauth/custom/start")
        check(status == 400, "disabled provider: start refused")

        print("\nALL OAUTH CHECKS PASSED")
    finally:
        if chrome:
            chrome.terminate()
        daemon.terminate()
        mock.shutdown()


if __name__ == "__main__":
    main()
