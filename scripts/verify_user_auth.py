#!/usr/bin/env python3
"""Verify jm-daemon end-user auth (per-project accounts).

Starts only jm-daemon in single-domain server mode on a scratch
port/data dir, then proves the auth matrix over HTTP:
  - register (first user admin, later member), weak password and
    bad email rejected, duplicate registration vague 409
  - login errors uniform for unknown email / wrong password /
    disabled account; login rate limiting kicks in
  - require_auth off: app token alone reads/writes (local base)
  - require_auth on (Console switch): app token alone gets 401
    auth_required on data/fn/ai; user session (header or cookie)
    passes; master token bypasses; base.user reaches functions
  - sessions revoked by logout, password change, Console
    disable and Console password reset; last-admin guard
  - cross-project isolation: same email is a separate account,
    sessions do not cross projects
Then plain headless Chromium: bitable standalone shows the login
gate, logging in renders the app and data loads, reload stays
logged in; Console users tab renders.
Screenshots: docs/screenshots/32-bitable-login-gate.png,
33-bitable-logged-in.png, 34-console-users.png.

Run after `cargo build -p jm-daemon` and building apps/bitable.
"""
import base64
import glob
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cdp_probe import ws_connect, ws_recv, ws_send  # noqa: E402

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORT = 18789
CDP_PORT = 19224
ORIGIN = f"http://127.0.0.1:{PORT}"
DATA_DIR = tempfile.mkdtemp(prefix="jm-auth-data-")


def check(cond, desc):
    if not cond:
        raise AssertionError(f"FAIL: {desc}")
    print(f"ok: {desc}")


def http(method, path, body=None, headers=None):
    req = urllib.request.Request(
        ORIGIN + path,
        method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Content-Type": "application/json", **(headers or {})},
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def jbody(raw):
    return json.loads(raw) if raw else {}


def master_token():
    with open(os.path.join(DATA_DIR, "master-token")) as f:
        return f.read().strip()


def app_token(app):
    status, _, body = http("GET", f"/apps/{app}/")
    assert status == 200, (app, status)
    m = re.search(rb'__JM_APP__=\{[^}]*token:"([^"]+)"', body)
    assert m, f"no injected token for {app}"
    return m.group(1).decode()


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
        result = self.call(
            "Runtime.evaluate", expression=expr, returnByValue=True, awaitPromise=True
        )
        inner = result.get("result", {})
        if "exceptionDetails" in result:
            raise RuntimeError(f"eval failed: {expr[:120]} -> {result['exceptionDetails']}")
        return inner.get("value")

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
            f"FAIL: timeout waiting for {desc} ({expr}; last eval error: {last})")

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
    daemon = subprocess.Popen(
        [
            os.path.join(ROOT, "target/debug/jm-daemon"),
            "--addr", f"127.0.0.1:{PORT}",
            "--data-dir", DATA_DIR,
            "--apps-dir", os.path.join(ROOT, "apps"),
            "--single-domain",
            "--public-url", ORIGIN,
        ],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
    )
    chrome = None
    try:
        for _ in range(50):
            try:
                status, _, _ = http("GET", "/health")
                if status == 200:
                    break
            except Exception:
                pass
            time.sleep(0.2)
        else:
            raise RuntimeError("daemon did not come up")

        bitable = app_token("bitable")
        notes = app_token("notes")
        bh = {"Authorization": f"Bearer {bitable}"}
        nh = {"Authorization": f"Bearer {notes}"}
        mh = {"Authorization": f"Bearer {master_token()}"}
        auth = "/api/projects/bitable/auth"

        # --- registration -------------------------------------------
        status, _, body = http("GET", f"{auth}/config", headers=bh)
        check(status == 200 and jbody(body)["require_auth"] is False,
              "require_auth defaults off")
        status, _, _ = http("POST", f"{auth}/register",
                            {"email": "alice@example.com", "password": "short"}, bh)
        check(status == 400, "weak password rejected 400")
        status, _, _ = http("POST", f"{auth}/register",
                            {"email": "not-an-email", "password": "alice-pass-123"}, bh)
        check(status == 400, "bad email rejected 400")
        status, _, _ = http("POST", f"{auth}/register",
                            {"email": "x@example.com", "password": "x-password-123"})
        check(status == 401, "register without app token rejected 401")
        status, headers, body = http(
            "POST", f"{auth}/register",
            {"email": "Alice@Example.com", "password": "alice-pass-123"}, bh)
        alice = jbody(body)
        check(status == 201 and alice["user"]["role"] == "admin"
              and alice["user"]["email"] == "alice@example.com",
              "first registered user becomes admin (email normalized)")
        cookie = next((v for k, v in headers.items() if k.lower() == "set-cookie"), "")
        check("jm_user_bitable=" in cookie and "HttpOnly" in cookie
              and "SameSite=Strict" in cookie,
              "register sets HttpOnly per-project session cookie")
        alice_cookie = cookie.split(";")[0]
        alice_sess = {"X-JM-User-Session": alice["session_token"]}
        status, _, body = http("POST", f"{auth}/register",
                               {"email": "alice@example.com", "password": "other-pass-123"}, bh)
        check(status == 409 and "可能已被使用" in jbody(body)["error"],
              "duplicate registration vague 409")
        status, _, body = http("POST", f"{auth}/register",
                               {"email": "bob@example.com", "password": "bob-pass-123"}, bh)
        bob = jbody(body)
        check(status == 201 and bob["user"]["role"] == "member",
              "second registered user is member")
        bob_sess = {"X-JM-User-Session": bob["session_token"]}

        # --- login / enumeration ------------------------------------
        s1, _, b1 = http("POST", f"{auth}/login",
                         {"email": "bob@example.com", "password": "wrong-pass-123"}, bh)
        s2, _, b2 = http("POST", f"{auth}/login",
                         {"email": "ghost@example.com", "password": "wrong-pass-123"}, bh)
        check(s1 == 401 and s2 == 401
              and jbody(b1)["error"] == jbody(b2)["error"] == "邮箱或密码不正确",
              "login error uniform for wrong password vs unknown email")
        status, _, body = http("GET", f"{auth}/me", headers={**bh, **alice_sess})
        check(status == 200 and jbody(body)["user"]["email"] == "alice@example.com",
              "me returns session user")
        status, _, body = http("GET", f"{auth}/me", headers=bh)
        check(status == 401 and jbody(body).get("code") == "auth_required",
              "me without session 401 auth_required")

        # --- require_auth off: local base undisturbed ----------------
        status, _, _ = http("PUT", "/api/projects/bitable/kv/auth-probe",
                            {"value": {"n": 1}}, bh)
        check(status == 200, "require_auth off: app token alone writes data")

        # --- turn require_auth on via Console ------------------------
        status, headers, body = http("POST", "/console/login", {"token": master_token()})
        console_cookie = next(v for k, v in headers.items() if k.lower() == "set-cookie").split(";")[0]
        csrf = jbody(body)["csrf"]
        ch = {"Cookie": console_cookie, "X-CSRF-Token": csrf}
        status, _, body = http("GET", "/api/console/projects/bitable/users",
                               headers={"Cookie": console_cookie})
        users = jbody(body)
        check(status == 200 and len(users["users"]) == 2
              and users["require_auth"] is False,
              "console lists project users")
        status, _, _ = http("PUT", "/api/console/projects/bitable/auth-settings",
                            {"require_auth": True}, ch)
        check(status == 200, "console enables require_auth")

        status, _, body = http("GET", "/api/projects/bitable/kv/auth-probe", headers=bh)
        check(status == 401 and jbody(body).get("code") == "auth_required",
              "require_auth on: app token alone 401 auth_required (data)")
        status, _, _ = http("GET", "/api/projects/bitable/kv/auth-probe",
                            headers={**bh, **alice_sess})
        check(status == 200, "session header passes data gate")
        status, _, _ = http("GET", "/api/projects/bitable/kv/auth-probe",
                            headers={**bh, "Cookie": alice_cookie})
        check(status == 200, "session cookie passes data gate")
        status, _, _ = http("GET", "/api/projects/bitable/kv/auth-probe", headers=mh)
        check(status == 200, "master token bypasses user gate")
        status, _, _ = http("GET", "/api/projects/bitable/fn/stats", headers=bh)
        check(status == 401, "require_auth on: fn gated too")
        status, _, body = http("GET", "/api/projects/bitable/fn/whoami",
                               headers={**bh, **bob_sess})
        who = jbody(body).get("user") or {}
        check(status == 200 and who.get("email") == "bob@example.com"
              and who.get("role") == "member",
              "base.user reaches JS functions")
        status, _, _ = http("GET", "/api/ai/status", headers=bh)
        check(status == 401, "require_auth on: ai gateway gated too")
        status, _, _ = http("GET", "/api/ai/status", headers={**bh, **alice_sess})
        check(status == 200, "session passes ai gate")

        # --- cross-project isolation ---------------------------------
        status, _, _ = http("GET", "/api/projects/notes/auth/me",
                            headers={**nh, **alice_sess})
        check(status == 401, "bitable session invalid in notes project")
        status, _, body = http("POST", "/api/projects/notes/auth/register",
                               {"email": "alice@example.com", "password": "notes-pass-123"}, nh)
        check(status == 201 and jbody(body)["user"]["role"] == "admin",
              "same email is a separate account (admin) in notes")

        # --- password change revokes sessions -------------------------
        status, _, _ = http("POST", f"{auth}/password",
                            {"current_password": "bob-pass-123",
                             "new_password": "bob-new-pass-456"},
                            {**bh, **bob_sess})
        check(status == 200, "bob changes password")
        status, _, _ = http("GET", f"{auth}/me", headers={**bh, **bob_sess})
        check(status == 401, "old session invalid after password change")
        status, _, _ = http("POST", f"{auth}/login",
                            {"email": "bob@example.com", "password": "bob-pass-123"}, bh)
        check(status == 401, "old password no longer logs in")
        status, _, body = http("POST", f"{auth}/login",
                               {"email": "bob@example.com", "password": "bob-new-pass-456"}, bh)
        bob = jbody(body)
        bob_sess = {"X-JM-User-Session": bob["session_token"]}
        check(status == 200, "new password logs in")

        # --- console disable / reset / last-admin guard ---------------
        bob_id = bob["user"]["id"]
        alice_id = alice["user"]["id"]
        status, _, body = http(
            "PATCH", f"/api/console/projects/bitable/users/{alice_id}",
            {"role": "member"}, ch)
        check(status == 409, "last admin cannot be demoted")
        status, _, _ = http(
            "PATCH", f"/api/console/projects/bitable/users/{bob_id}",
            {"disabled": True}, ch)
        check(status == 200, "console disables bob")
        status, _, _ = http("GET", f"{auth}/me", headers={**bh, **bob_sess})
        check(status == 401, "disable revokes sessions immediately")
        status, _, body = http("POST", f"{auth}/login",
                               {"email": "bob@example.com", "password": "bob-new-pass-456"}, bh)
        check(status == 401 and jbody(body)["error"] == "邮箱或密码不正确",
              "disabled login gets the uniform error")
        http("PATCH", f"/api/console/projects/bitable/users/{bob_id}",
             {"disabled": False}, ch)
        status, _, body = http("POST", f"{auth}/login",
                               {"email": "bob@example.com", "password": "bob-new-pass-456"}, bh)
        check(status == 200, "re-enabled user logs in again")
        bob_sess = {"X-JM-User-Session": jbody(body)["session_token"]}

        status, _, _ = http(
            "POST", f"/api/console/projects/bitable/users/{alice_id}/password",
            {"password": "alice-new-pass-456"}, ch)
        check(status == 200, "console resets alice password")
        status, _, _ = http("GET", f"{auth}/me", headers={**bh, **alice_sess})
        check(status == 401, "reset revokes alice sessions")
        status, _, body = http("POST", f"{auth}/login",
                               {"email": "alice@example.com", "password": "alice-new-pass-456"}, bh)
        check(status == 200 and jbody(body)["user"]["role"] == "admin",
              "alice logs in with reset password, still admin")
        alice_sess = {"X-JM-User-Session": jbody(body)["session_token"]}

        # --- logout + rate limit --------------------------------------
        status, _, _ = http("POST", f"{auth}/logout", {}, {**bh, **bob_sess})
        check(status == 200, "logout ok")
        status, _, _ = http("GET", f"{auth}/me", headers={**bh, **bob_sess})
        check(status == 401, "session invalid after logout")
        codes = []
        for _ in range(11):
            status, _, _ = http("POST", f"{auth}/login",
                                {"email": "carol@example.com", "password": "wrong-pass-123"}, bh)
            codes.append(status)
        check(codes[:10] == [401] * 10 and codes[10] == 429,
              f"login rate limited after 10 failures ({codes})")

        # --- plain Chromium: bitable login gate -----------------------
        chrome = subprocess.Popen(
            [
                find_chromium(), "--headless=new", "--no-sandbox",
                f"--remote-debugging-port={CDP_PORT}",
                "--window-size=1280,900",
                f"--user-data-dir={tempfile.mkdtemp(prefix='jm-chrome-auth-')}",
                "about:blank",
            ],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        targets = None
        for _ in range(50):
            try:
                with urllib.request.urlopen(
                    f"http://127.0.0.1:{CDP_PORT}/json/list", timeout=3
                ) as r:
                    targets = json.load(r)
                break
            except Exception:
                time.sleep(0.3)
        page = next(t for t in targets if t["type"] == "page")
        cdp = Cdp(page["webSocketDebuggerUrl"])
        cdp.call("Page.enable")
        cdp.call("Page.navigate", url=f"{ORIGIN}/apps/bitable/")
        cdp.wait_for("document.getElementById('jm-login-overlay')",
                     "login gate appears when require_auth on and logged out")
        time.sleep(0.6)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/32-bitable-login-gate.png"))
        # wrong password first: error shows, gate stays
        cdp.eval(
            "document.getElementById('jm-login-email').value='alice@example.com';"
            "document.getElementById('jm-login-password').value='wrong-pass-123';"
            "document.getElementById('jm-login-submit').click(); true"
        )
        cdp.wait_for(
            "document.getElementById('jm-login-error').style.display === 'block'",
            "wrong password shows inline error, gate stays",
        )
        cdp.eval(
            "document.getElementById('jm-login-password').value='alice-new-pass-456';"
            "document.getElementById('jm-login-submit').click(); true"
        )
        cdp.wait_for("!document.getElementById('jm-login-overlay')",
                     "login dismisses gate")
        cdp.wait_for("document.body.innerText.length > 50", "bitable UI rendered after login")
        read_back = cdp.eval(
            """(async () => {
              const t = window.__JM_APP__.token;
              const r = await fetch('/api/projects/bitable/kv/auth-probe',
                {headers: {'Authorization': 'Bearer ' + t}});
              return r.status;
            })()"""
        )
        check(read_back == 200, "data loads in browser via session cookie")
        time.sleep(1.2)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/33-bitable-logged-in.png"))
        cdp.call("Page.reload")
        cdp.wait_for("window.__JM_APP__ && window.__JM_APP__.token", "bitable reloaded")
        time.sleep(1.5)
        check(not cdp.eval("!!document.getElementById('jm-login-overlay')"),
              "reload stays logged in (cookie session)")

        # --- console users tab ----------------------------------------
        cdp.call("Page.navigate", url=f"{ORIGIN}/console")
        cdp.wait_for("document.getElementById('login-token')", "console login form shown")
        cdp.eval(
            f"document.getElementById('login-token').value = {json.dumps(master_token())};"
            "document.getElementById('login-btn').click(); true"
        )
        cdp.wait_for(
            "document.getElementById('app-view').style.display === 'block'",
            "console logged in",
        )
        cdp.eval("document.querySelector('#nav button[data-tab=\"users\"]').click(); true")
        cdp.wait_for(
            "document.getElementById('tab-users').innerText.includes('alice@example.com')",
            "console users tab lists alice",
        )
        # project select may default to first project; force bitable
        cdp.eval(
            "const s=document.getElementById('users-project');"
            "if(s.value!=='bitable'){s.value='bitable';s.dispatchEvent(new Event('change'));}"
            " true"
        )
        cdp.wait_for(
            "document.getElementById('tab-users').innerText.includes('bob@example.com') && "
            "document.getElementById('tab-users').innerText.includes('require_auth')",
            "console users tab shows bitable users + require_auth switch",
        )
        time.sleep(0.6)
        cdp.screenshot(os.path.join(ROOT, "docs/screenshots/34-console-users.png"))

        print("\nALL USER AUTH CHECKS PASSED")
    finally:
        if chrome:
            chrome.terminate()
        daemon.terminate()
        try:
            daemon.wait(timeout=5)
        except subprocess.TimeoutExpired:
            daemon.kill()


if __name__ == "__main__":
    main()
